// K4: AF_UNIX bind / listen / connect / accept — what Ladybird's Core::LocalServer and
// Process::create_ipc_socket do, plus the edges around it.
//
//   - socket(AF_UNIX, STREAM|NONBLOCK|CLOEXEC) + fchmod + bind(path) creates the path
//   - listen, getsockname (the path), SO_ACCEPTCONN
//   - non-blocking accept on an empty queue is EAGAIN; poll says "not readable"
//   - a connect (from a thread) makes the listener readable; accept4 gives a working stream, both
//     directions, flags honoured
//   - blocking accept waits for a later connect
//   - a forked child can connect (cross-process)
//   - a client that closes before accept leaves an accepted socket that reads EOF
//   - errors: second bind of the path is EADDRINUSE, a missing path ENOENT, a path with no
//     listener ECONNREFUSED, a full backlog (non-blocking) EAGAIN
//   - abstract names (sun_path[0] == 0)
//
// Linux-verified on the host first. Every wait is bounded; results are checked by effect.

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int failures;

static void check(int ok, const char *what) {
    printf("  %s  %s\n", ok ? "ok  " : "FAIL", what);
    fflush(stdout);
    if (!ok) failures++;
}

static void section(const char *s) { printf("[%s]\n", s); fflush(stdout); }

static void sleep_ms(long ms) {
    struct timespec ts = { ms / 1000, (ms % 1000) * 1000000L };
    nanosleep(&ts, NULL);
}

static const char *PATH = "/tmp/listenprobe.sock";

static socklen_t mkaddr(struct sockaddr_un *a, const char *path) {
    memset(a, 0, sizeof *a);
    a->sun_family = AF_UNIX;
    strncpy(a->sun_path, path, sizeof a->sun_path - 1);
    return sizeof *a;
}

// Abstract name: a leading NUL, then exactly `len` bytes; the length IS the name's extent.
static socklen_t mkabstract(struct sockaddr_un *a, const char *name) {
    memset(a, 0, sizeof *a);
    a->sun_family = AF_UNIX;
    size_t n = strlen(name);
    memcpy(a->sun_path + 1, name, n);
    return (socklen_t)(offsetof(struct sockaddr_un, sun_path) + 1 + n);
}

static int read_wait(int fd, char *buf, int n, int ms) {
    for (int i = 0; i < ms / 5; i++) {
        int r = (int)read(fd, buf, n);
        if (r >= 0) return r;
        if (errno != EAGAIN && errno != EINTR) return -1;
        sleep_ms(5);
    }
    return -2;
}

static int connect_to(const char *path) {
    int c = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (c < 0) return -1;
    struct sockaddr_un a;
    socklen_t l = mkaddr(&a, path);
    if (connect(c, (struct sockaddr *)&a, l) < 0) { int e = errno; close(c); errno = e; return -1; }
    return c;
}

// --- client thread: connect, send "hello", wait for "world" ---
static volatile int client_ok;
static void *client_main(void *arg) {
    long delay = (long)arg;
    if (delay) sleep_ms(delay);
    int c = connect_to(PATH);
    if (c < 0) { printf("    client connect: errno %d\n", errno); return NULL; }
    if (write(c, "hello", 5) != 5) { close(c); return NULL; }
    char buf[16] = {0};
    int r = read_wait(c, buf, sizeof buf, 3000);
    client_ok = (r == 5 && memcmp(buf, "world", 5) == 0);
    close(c);
    return NULL;
}

// Serve exactly one connection on `l`: read "hello", answer "world".
static int serve_one(int fd) {
    char buf[16] = {0};
    int r = read_wait(fd, buf, sizeof buf, 3000);
    if (r != 5 || memcmp(buf, "hello", 5) != 0) return 0;
    return write(fd, "world", 5) == 5;
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    printf("listenprobe: AF_UNIX bind/listen/connect/accept (K4)\n");
    unlink(PATH);

    section("bind + listen (LocalServer::listen)");
    int l = socket(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
    check(l >= 0, "socket(AF_UNIX, STREAM|NONBLOCK|CLOEXEC)");
    check(fchmod(l, 0600) == 0, "fchmod(socket, 0600)");
    struct sockaddr_un a;
    socklen_t alen = mkaddr(&a, PATH);
    int rc = bind(l, (struct sockaddr *)&a, alen);
    check(rc == 0, "bind(/tmp/listenprobe.sock)");
    if (rc != 0) printf("    errno %d\n", errno);
    struct stat st;
    check(stat(PATH, &st) == 0, "bind created the path (stat succeeds)");
    check(listen(l, 5) == 0, "listen(5)");
    int acc = 0; socklen_t ol = sizeof acc;
    check(getsockopt(l, SOL_SOCKET, SO_ACCEPTCONN, &acc, &ol) == 0 && acc == 1, "SO_ACCEPTCONN == 1");
    struct sockaddr_un got; socklen_t gl = sizeof got;
    memset(&got, 0, sizeof got);
    check(getsockname(l, (struct sockaddr *)&got, &gl) == 0 && got.sun_family == AF_UNIX
          && strcmp(got.sun_path, PATH) == 0, "getsockname returns the path");

    int l2 = socket(AF_UNIX, SOCK_STREAM, 0);
    errno = 0;
    check(bind(l2, (struct sockaddr *)&a, alen) == -1 && errno == EADDRINUSE, "second bind of the path: EADDRINUSE");
    close(l2);

    section("empty queue");
    errno = 0;
    check(accept4(l, NULL, NULL, SOCK_CLOEXEC) == -1 && errno == EAGAIN, "non-blocking accept: EAGAIN");
    struct pollfd p = { l, POLLIN, 0 };
    check(poll(&p, 1, 0) == 0, "poll: listener not readable");

    section("connect from a thread, accept from the poll loop");
    client_ok = 0;
    pthread_t th;
    pthread_create(&th, NULL, client_main, (void *)0);
    p.revents = 0;
    rc = poll(&p, 1, 3000);
    check(rc == 1 && (p.revents & POLLIN), "poll: listener readable after connect");
    struct sockaddr_un peer; socklen_t pl = sizeof peer;
    int s = accept4(l, (struct sockaddr *)&peer, &pl, SOCK_NONBLOCK | SOCK_CLOEXEC);
    check(s >= 0, "accept4(NONBLOCK|CLOEXEC)");
    check(s >= 0 && pl >= sizeof(sa_family_t) && peer.sun_family == AF_UNIX, "peer address is AF_UNIX");
    check(s >= 0 && (fcntl(s, F_GETFL) & O_NONBLOCK), "accepted fd is O_NONBLOCK");
    check(s >= 0 && (fcntl(s, F_GETFD) & FD_CLOEXEC), "accepted fd is FD_CLOEXEC");
    check(s >= 0 && fstat(s, &st) == 0 && S_ISSOCK(st.st_mode), "accepted fd is S_ISSOCK");
    check(s >= 0 && serve_one(s), "server reads hello, writes world");
    pthread_join(th, NULL);
    check(client_ok, "client reads world");
    if (s >= 0) close(s);

    section("blocking accept waits for a later connect");
    int fl = fcntl(l, F_GETFL);
    fcntl(l, F_SETFL, fl & ~O_NONBLOCK);
    client_ok = 0;
    pthread_create(&th, NULL, client_main, (void *)150L);
    s = accept(l, NULL, NULL);
    check(s >= 0, "accept blocked, then returned");
    check(s >= 0 && serve_one(s), "served the late client");
    pthread_join(th, NULL);
    check(client_ok, "late client reads world");
    if (s >= 0) close(s);
    fcntl(l, F_SETFL, fl);

    section("a forked child connects");
    pid_t pid = fork();
    if (pid == 0) {
        int c = connect_to(PATH);
        if (c < 0) _exit(2);
        if (write(c, "hello", 5) != 5) _exit(3);
        char buf[8] = {0};
        _exit(read_wait(c, buf, sizeof buf, 3000) == 5 && memcmp(buf, "world", 5) == 0 ? 0 : 4);
    }
    p.revents = 0;
    rc = poll(&p, 1, 3000);
    s = rc == 1 ? accept4(l, NULL, NULL, SOCK_CLOEXEC) : -1;
    check(s >= 0, "accepted the child's connection");
    check(s >= 0 && serve_one(s), "served the child");
    int status = -1;
    waitpid(pid, &status, 0);
    check(WIFEXITED(status) && WEXITSTATUS(status) == 0, "child read world and exited 0");
    if (s >= 0) close(s);

    section("client closes before accept");
    int c = connect_to(PATH);
    check(c >= 0, "connect");
    if (c >= 0) { write(c, "x", 1); close(c); }
    s = accept4(l, NULL, NULL, SOCK_CLOEXEC);
    check(s >= 0, "accept the abandoned connection");
    char buf[8];
    check(s >= 0 && read_wait(s, buf, sizeof buf, 1000) == 1, "its queued byte is still readable");
    check(s >= 0 && read_wait(s, buf, sizeof buf, 1000) == 0, "then EOF");
    if (s >= 0) close(s);

    section("backlog");
    int lb = socket(AF_UNIX, SOCK_STREAM, 0);
    struct sockaddr_un ab;
    socklen_t abl = mkabstract(&ab, "listenprobe-backlog");
    check(bind(lb, (struct sockaddr *)&ab, abl) == 0, "bind an abstract name");
    check(listen(lb, 1) == 0, "listen(1)");
    int cs[3];
    int n_ok = 0, eagain = 0;
    for (int i = 0; i < 3; i++) {
        cs[i] = socket(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK, 0);
        if (connect(cs[i], (struct sockaddr *)&ab, abl) == 0) n_ok++;
        else if (errno == EAGAIN) eagain++;
    }
    // Linux holds backlog + 1 pending connections.
    check(n_ok == 2 && eagain == 1, "listen(1): two connects queue, the third is EAGAIN");
    if (!(n_ok == 2 && eagain == 1)) printf("    ok=%d eagain=%d\n", n_ok, eagain);
    s = accept(lb, NULL, NULL);
    check(s >= 0, "accept from the abstract listener");
    if (s >= 0) close(s);
    for (int i = 0; i < 3; i++) close(cs[i]);
    close(lb);

    section("errors");
    errno = 0;
    check(connect_to("/tmp/listenprobe.nonexistent") == -1 && errno == ENOENT, "connect to a missing path: ENOENT");
    close(l);
    errno = 0;
    check(connect_to(PATH) == -1 && errno == ECONNREFUSED, "listener closed, file remains: ECONNREFUSED");
    check(unlink(PATH) == 0, "unlink the socket path");
    errno = 0;
    check(connect_to(PATH) == -1 && errno == ENOENT, "after unlink: ENOENT");
    int u = socket(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK, 0);
    errno = 0;
    check(read(u, buf, 1) == -1 && errno == EINVAL, "read on an unconnected socket: EINVAL");
    errno = 0;
    check(write(u, "x", 1) == -1 && errno == ENOTCONN, "write on an unconnected socket: ENOTCONN");
    close(u);

    printf("listenprobe: %s (%d failure%s)\n", failures ? "FAILED" : "ALL PASSED", failures, failures == 1 ? "" : "s");
    return failures ? 1 : 0;
}
