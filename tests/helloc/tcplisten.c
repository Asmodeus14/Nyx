// K4c: TCP listen/accept. There is no loopback on Nyx yet (K3), so the client is OUTSIDE: under
// QEMU, `-nic user,hostfwd=tcp::15555-:9090` and a host loop that sends "ping" to 127.0.0.1:15555
// and expects "pong". Run by name (`probes tcplisten`); NOT in the default list, because without a
// client it can only time out.
//
//   - bind 0.0.0.0:9090, listen, SO_ACCEPTCONN
//   - non-blocking accept with nothing pending: EAGAIN; poll: not readable
//   - poll says readable once a client connects; accept4 gives a working connection with the
//     peer's address, flags honoured
//   - three connections in a row (the pool refills after each accept)
//   - a fourth "bulk" connection: write 256 KiB and close() IMMEDIATELY. The host must receive
//     every byte and then EOF. Closing used to abort the socket, losing whatever was still queued
//     (up to the 32 KiB send buffer) and sending no FIN — #7, graceful close on the real link.
//
// Linux-verified on the host first (with a local client).

#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <poll.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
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

#define BULK (256 * 1024)

/* Write all of buf to a non-blocking socket, waiting on POLLOUT when the send buffer is full. */
static int write_all(int fd, const unsigned char *buf, int n) {
    int done = 0;
    for (int spins = 0; done < n && spins < 20000; spins++) {
        int w = (int)write(fd, buf + done, n - done);
        if (w > 0) { done += w; continue; }
        if (w < 0 && errno != EAGAIN && errno != EINTR) return -1;
        struct pollfd q = { fd, POLLOUT, 0 };
        poll(&q, 1, 50);
    }
    return done;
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

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    printf("tcplisten: TCP bind/listen/accept on :9090 (K4c)\n");
    int l = socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
    check(l >= 0, "socket(AF_INET, STREAM|NONBLOCK|CLOEXEC)");
    int one = 1;
    setsockopt(l, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    struct sockaddr_in a = { 0 };
    a.sin_family = AF_INET;
    a.sin_port = htons(9090);
    a.sin_addr.s_addr = htonl(INADDR_ANY);
    check(bind(l, (struct sockaddr *)&a, sizeof a) == 0, "bind(0.0.0.0:9090)");
    check(listen(l, 4) == 0, "listen(4)");
    int acc = 0; socklen_t ol = sizeof acc;
    check(getsockopt(l, SOL_SOCKET, SO_ACCEPTCONN, &acc, &ol) == 0 && acc == 1, "SO_ACCEPTCONN == 1");
    errno = 0;
    check(accept4(l, NULL, NULL, 0) == -1 && errno == EAGAIN, "non-blocking accept: EAGAIN");
    struct pollfd p = { l, POLLIN, 0 };
    check(poll(&p, 1, 0) == 0, "poll: not readable before a client");
    printf("tcplisten: READY (waiting up to 120 s per client)\n");

    for (int i = 0; i < 3; i++) {
        p.revents = 0;
        int rc = poll(&p, 1, 120000);
        check(rc == 1 && (p.revents & POLLIN), "poll: readable once a client connected");
        struct sockaddr_in peer; socklen_t pl = sizeof peer;
        memset(&peer, 0, sizeof peer);
        int s = accept4(l, (struct sockaddr *)&peer, &pl, SOCK_NONBLOCK | SOCK_CLOEXEC);
        check(s >= 0, "accept4(NONBLOCK|CLOEXEC)");
        if (s < 0) { printf("    errno %d\n", errno); break; }
        char ip[32];
        inet_ntop(AF_INET, &peer.sin_addr, ip, sizeof ip);
        printf("    peer %s:%u\n", ip, ntohs(peer.sin_port));
        check(pl == sizeof peer && peer.sin_family == AF_INET && peer.sin_port != 0, "peer address filled in");
        check((fcntl(s, F_GETFL) & O_NONBLOCK) && (fcntl(s, F_GETFD) & FD_CLOEXEC), "accepted fd: O_NONBLOCK + FD_CLOEXEC");
        char buf[16] = { 0 };
        int r = read_wait(s, buf, 4, 10000);
        check(r == 4 && memcmp(buf, "ping", 4) == 0, "read ping");
        check(write(s, "pong", 4) == 4, "write pong");
        sleep_ms(200);
        close(s);
    }

    // Bulk: the host connects a 4th time and sends "bulk"; we answer with BULK patterned bytes and
    // close with no pause, so the tail is still in the send buffer at close().
    p.revents = 0;
    if (poll(&p, 1, 120000) == 1) {
        int s = accept4(l, NULL, NULL, SOCK_NONBLOCK | SOCK_CLOEXEC);
        check(s >= 0, "bulk: accept4");
        if (s >= 0) {
            char buf[8] = { 0 };
            check(read_wait(s, buf, 4, 10000) == 4 && memcmp(buf, "bulk", 4) == 0, "bulk: read request");
            static unsigned char big[BULK];
            for (int i = 0; i < BULK; i++) big[i] = (unsigned char)(i * 7 + (i >> 9));
            check(write_all(s, big, BULK) == BULK, "bulk: wrote 256 KiB");
            close(s); // immediately — the host verifies it got all of it, then EOF
            printf("    bulk: closed right after the last write (host checks the byte count)\n");
        }
    } else {
        check(0, "bulk: client connected");
    }
    close(l);
    printf("tcplisten: %s (%d failure%s)\n", failures ? "FAILED" : "ALL PASSED", failures, failures == 1 ? "" : "s");
    return failures ? 1 : 0;
}
