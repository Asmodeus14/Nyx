// B4 step 2: one descriptor table per PROCESS, shared by all of its threads.
//
// Ladybird opens its IPC sockets on one thread and services them on another (the "IPC IO" thread
// per connection), passes descriptors received on one thread to code running on another, and
// relies on close() in one thread being seen by every other. Nyx used to give each thread its own
// COPY of the table, so all of these failed — and every copy also held an extra reference that
// kept a hung-up pipe or socketpair looking alive, so a reader in another thread never saw EOF.
//
//   - a descriptor opened in a thread after pthread_create is usable from every thread
//   - close() in one thread closes it for all (EBADF everywhere, and EOF for the peer)
//   - dup/fcntl/socketpair results in one thread are valid in the others
//   - concurrent allocation from several threads never hands out the same number twice
//   - a thread exiting does not close the process's descriptors
//   - fork() still gives the child its OWN table (a copy), even from a multithreaded parent
//
// Linux-verified on the host first. Every wait is bounded; results are checked by effect.

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <netinet/in.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int failures;

static void check(int ok, const char *what) {
    printf("  %s  %s\n", ok ? "ok  " : "FAIL", what);
    fflush(stdout);
    if (!ok) failures++;
}

static void sleep_ms(long ms) {
    struct timespec ts = { ms / 1000, (ms % 1000) * 1000000L };
    nanosleep(&ts, NULL);
}

static void section(const char *s) { printf("[%s]\n", s); fflush(stdout); }

static int is_open(int fd) { return fcntl(fd, F_GETFD) != -1; }

// Read up to `n` bytes, retrying EAGAIN/EINTR for up to `ms`. Returns bytes read, 0 at EOF,
// -2 on timeout, -1 on another error.
static int read_wait(int fd, char *buf, int n, int ms) {
    for (int i = 0; i < ms / 5; i++) {
        int r = (int)read(fd, buf, n);
        if (r >= 0) return r;
        if (errno != EAGAIN && errno != EINTR) return -1;
        sleep_ms(5);
    }
    return -2;
}

static void run(void *(*fn)(void *), void *arg) {
    pthread_t t;
    if (pthread_create(&t, NULL, fn, arg) != 0) { check(0, "pthread_create"); return; }
    pthread_join(t, NULL);
}

// ---------------------------------------------------------------- 1. opened in a thread
static int pipe_from_thread[2] = { -1, -1 };
static void *t_open_pipe(void *a) {
    (void)a;
    if (pipe(pipe_from_thread) == 0) (void)!write(pipe_from_thread[1], "hi", 2);
    return NULL;
}

// ---------------------------------------------------------------- 2. close in a thread
static void *t_close(void *a) { close(*(int *)a); return NULL; }

// ---------------------------------------------------------------- 3. EOF across threads
static void *t_write_close(void *a) {
    int fd = *(int *)a;
    sleep_ms(50);
    (void)!write(fd, "abc", 3);
    close(fd);
    return NULL;
}

// ---------------------------------------------------------------- 4. dup in a thread
static int dup_src = -1, dup_out = -1;
static void *t_dup(void *a) { (void)a; dup_out = dup(dup_src); return NULL; }

// ---------------------------------------------------------------- 5. concurrent allocation
#define NT 4
#define PER 25
static int fds_by_thread[NT][PER * 2];
static void *t_many(void *a) {
    int k = (int)(long)a;
    for (int i = 0; i < PER; i++) {
        int p[2] = { -1, -1 };
        if (pipe(p) != 0) p[0] = p[1] = -1;
        fds_by_thread[k][2 * i] = p[0];
        fds_by_thread[k][2 * i + 1] = p[1];
    }
    return NULL;
}

// ---------------------------------------------------------------- 6. close under a blocked reader
static int blocked_sock = -1;
static volatile int blocked_ret = 99, blocked_errno = 0, blocked_done = 0, blocked_started = 0;
static void *t_block_recv(void *a) {
    (void)a;
    char b[8];
    blocked_started = 1;
    blocked_ret = (int)recv(blocked_sock, b, sizeof b, 0);   // SO_RCVTIMEO bounds this
    blocked_errno = errno;
    blocked_done = 1;
    return NULL;
}

int main(void) {
    printf("fdshare: one descriptor table per process, shared by its threads\n");
    fflush(stdout);
    char buf[16];

    section("a descriptor opened in a thread");
    run(t_open_pipe, NULL);
    check(pipe_from_thread[0] >= 0 && is_open(pipe_from_thread[0]),
          "a pipe a worker created is open in the main thread");
    memset(buf, 0, sizeof buf);
    check(read_wait(pipe_from_thread[0], buf, sizeof buf, 1000) == 2 && memcmp(buf, "hi", 2) == 0,
          "the main thread reads what the worker wrote into it");

    section("close in one thread closes it for all");
    int victim = open("/tmp/fdshare.tmp", O_RDWR | O_CREAT, 0600);
    check(victim >= 0, "open a file in the main thread");
    run(t_close, &victim);
    check(!is_open(victim) && errno == EBADF, "a worker's close() is seen by the main thread (EBADF)");

    section("EOF across threads");
    int sv[2];
    check(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0, "socketpair");
    pthread_t w;
    pthread_create(&w, NULL, t_write_close, &sv[1]);
    memset(buf, 0, sizeof buf);
    int got = read_wait(sv[0], buf, sizeof buf, 2000);
    check(got == 3 && memcmp(buf, "abc", 3) == 0, "the main thread receives the worker's bytes");
    check(read_wait(sv[0], buf, sizeof buf, 2000) == 0,
          "and EOF once the worker closes its end (no copy keeps it alive)");
    pthread_join(w, NULL);
    close(sv[0]);

    int pp[2];
    check(pipe(pp) == 0, "pipe");
    pthread_create(&w, NULL, t_write_close, &pp[1]);
    got = read_wait(pp[0], buf, sizeof buf, 2000);
    check(got == 3, "a pipe written in a worker is read in the main thread");
    check(read_wait(pp[0], buf, sizeof buf, 2000) == 0,
          "and reads EOF once the worker closes the write end");
    pthread_join(w, NULL);
    close(pp[0]);

    section("dup and flags made in one thread are valid in another");
    int pq[2];
    check(pipe(pq) == 0, "pipe");
    dup_src = pq[1];
    run(t_dup, NULL);
    check(dup_out >= 0 && is_open(dup_out), "a worker's dup() result is open in the main thread");
    check(write(dup_out, "z", 1) == 1 && read_wait(pq[0], buf, 1, 1000) == 1 && buf[0] == 'z',
          "and refers to the same pipe");
    check(fcntl(pq[0], F_SETFD, FD_CLOEXEC) == 0, "set FD_CLOEXEC in the main thread");
    close(dup_out); close(pq[0]); close(pq[1]);

    section("concurrent allocation never repeats a number");
    pthread_t ts[NT];
    for (long k = 0; k < NT; k++) pthread_create(&ts[k], NULL, t_many, (void *)k);
    for (int k = 0; k < NT; k++) pthread_join(ts[k], NULL);
    int total = 0, bad = 0, dupes = 0;
    static unsigned char seen[1024];
    memset(seen, 0, sizeof seen);
    for (int k = 0; k < NT; k++)
        for (int i = 0; i < PER * 2; i++) {
            int fd = fds_by_thread[k][i];
            if (fd < 0 || fd >= 1024) { bad++; continue; }
            if (seen[fd]++) dupes++;
            total++;
        }
    check(bad == 0 && total == NT * PER * 2, "4 threads x 25 pipes: every pipe() succeeded");
    check(dupes == 0, "no descriptor number was handed out twice");
    for (int fd = 0; fd < 1024; fd++) if (seen[fd]) close(fd);

    section("a thread exiting does not close the process's descriptors");
    pipe_from_thread[0] = pipe_from_thread[1] = -1;
    run(t_open_pipe, NULL);   // the worker has exited by the time run() returns
    check(pipe_from_thread[1] >= 0 && write(pipe_from_thread[1], "ok", 2) == 2,
          "the pipe a finished worker opened is still writable");
    check(read_wait(pipe_from_thread[0], buf, sizeof buf, 1000) >= 2, "and readable");

    section("close() while another thread is blocked on the socket");
    // The blocked thread's reference is the LAST one once the main thread closes. Nyx used to leak
    // the socket's network-stack handle in exactly this case; the kernel now frees it when that
    // thread lets go (serial: "[SOCK] last reference dropped"). Here: nothing hangs or crashes.
    blocked_sock = socket(AF_INET, SOCK_DGRAM, 0);
    if (blocked_sock < 0) {
        printf("  skip  no network stack (socket: errno %d)\n", errno);
    } else {
        struct sockaddr_in sa = { .sin_family = AF_INET, .sin_port = htons(40123), .sin_addr = { htonl(INADDR_LOOPBACK) } };
        (void)bind(blocked_sock, (struct sockaddr *)&sa, sizeof sa);
        struct timeval tv = { 2, 0 };
        check(setsockopt(blocked_sock, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv) == 0, "SO_RCVTIMEO 2 s");
        pthread_create(&w, NULL, t_block_recv, NULL);
        for (int i = 0; i < 200 && !blocked_started; i++) sleep_ms(5);
        sleep_ms(300);                      // well inside recv by now, with 1.7 s of timeout left
        if (blocked_done) {
            // Nyx's UDP recv does not block yet (it returns EAGAIN at once; task #8), so the
            // situation under test cannot be built with UDP here. Not a failure of THIS change:
            // the same Drop backstop is exercised deterministically by the dup2 section below.
            printf("  skip  UDP recv returned at once (ret %d errno %d): UDP recv does not block on this kernel\n",
                   blocked_ret, blocked_errno);
            pthread_join(w, NULL);
            close(blocked_sock);
            goto after_blocked;
        }
        check(!blocked_done, "the worker is blocked in recv");
        check(close(blocked_sock) == 0, "the main thread closes it while the worker is blocked");
        for (int i = 0; i < 500 && !blocked_done; i++) sleep_ms(10);
        check(blocked_done, "the blocked recv still returns, nothing hangs");
        // A TIMEOUT proves the worker really was blocked on the open socket when close() ran (the
        // case under test); EBADF would mean close() won the race and the test proved nothing.
        check(blocked_ret == -1 && (blocked_errno == EAGAIN || blocked_errno == EWOULDBLOCK),
              "and it ends by timing out (EAGAIN), not EBADF");
        if (!(blocked_ret == -1 && blocked_errno == EAGAIN))
            printf("        recv returned %d errno %d\n", blocked_ret, blocked_errno);
        pthread_join(w, NULL);
        check(!is_open(blocked_sock), "and the descriptor is closed for everyone");
    }
after_blocked:

    section("a socket's last reference dropped without close()");
    // dup2 over a socket's slot drops the socket's last reference without any close(). Nyx used to
    // leak its network-stack handle here; KernelSocket's Drop now queues the free (serial:
    // "[SOCK] last reference dropped"). The same backstop covers the blocked-thread case above.
    {
        int so = socket(AF_INET, SOCK_DGRAM, 0);
        if (so < 0) {
            printf("  skip  no network stack (socket: errno %d)\n", errno);
        } else {
            int px[2];
            check(pipe(px) == 0, "pipe");
            check(dup2(px[0], so) == so, "dup2 a pipe over the socket's descriptor");
            char c = 'q';
            check(write(px[1], &c, 1) == 1 && read_wait(so, &c, 1, 1000) == 1 && c == 'q',
                  "the slot now holds the pipe");
            close(so); close(px[0]); close(px[1]);
        }
    }

    section("fork gives the child its own copy");
    int keep = pipe_from_thread[0];
    pid_t c = fork();
    if (c == 0) {
        close(keep);                                    // closes the CHILD's copy only
        int mine = open("/tmp/fdshare.tmp", O_RDONLY);  // opened in the child only
        _exit(mine >= 0 ? 10 : 1);
    }
    int st = 0, code = -1;
    for (int i = 0; i < 400; i++) {
        if (waitpid(c, &st, WNOHANG) == c) { code = WIFEXITED(st) ? WEXITSTATUS(st) : -3; break; }
        sleep_ms(10);
    }
    check(code >= 10, "the child ran and opened a file of its own");
    check(is_open(keep), "the child's close() did not close the parent's descriptor");
    {
        check(write(pipe_from_thread[1], "!", 1) == 1 && read_wait(keep, buf, 1, 1000) == 1 && buf[0] == '!',
              "and the parent's pipe still works end to end");
    }
    close(pipe_from_thread[0]); close(pipe_from_thread[1]);
    unlink("/tmp/fdshare.tmp");

    printf("fdshare: %s (%d failure%s)\n", failures ? "FAILED" : "ALL PASSED", failures, failures == 1 ? "" : "s");
    return failures ? 1 : 0;
}
