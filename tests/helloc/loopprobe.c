// K3: loopback networking (127.0.0.1) — TCP and UDP to ourselves, what Ladybird's
// TestLibCoreStream (TCPServer/UDPServer on 127.0.0.1:9090) and local test servers need.
//
//   - TCP: bind 127.0.0.1 + listen; a thread connects (blocking); accept; echo both ways;
//     getsockname/getpeername say 127.0.0.1; EOF after the peer closes
//   - TCP: non-blocking connect -> EINPROGRESS, then poll for POLLOUT and SO_ERROR == 0
//   - TCP: connect to a port nobody listens on -> ECONNREFUSED (blocking), SO_ERROR (non-blocking)
//   - UDP: server bound to 127.0.0.1, client connect()ed; send, recvfrom reports the client's
//     127.0.0.1 address, the reply via sendto comes back, FIONREAD = the datagram's size
//   - TCP: a listener bound to 0.0.0.0 (INADDR_ANY) accepts a connection to 127.0.0.1 (#8)
//
// Linux-verified on the host first. Every wait is bounded; results are checked by effect.

#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <poll.h>
#include <pthread.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/time.h>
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

static struct sockaddr_in lo(int port) {
    struct sockaddr_in a;
    memset(&a, 0, sizeof a);
    a.sin_family = AF_INET;
    a.sin_port = htons(port);
    a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    return a;
}

static int is_lo(struct sockaddr_in *a) { return a->sin_family == AF_INET && ntohl(a->sin_addr.s_addr) == INADDR_LOOPBACK; }

static int read_wait(int fd, char *buf, int n, int ms) {
    for (int i = 0; i < ms / 5; i++) {
        int r = (int)read(fd, buf, n);
        if (r >= 0) return r;
        if (errno != EAGAIN && errno != EINTR) return -1;
        sleep_ms(5);
    }
    return -2;
}

enum { TCP_PORT = 9191, UDP_PORT = 9192, DEAD_PORT = 9193, ANY_PORT = 9194 };

static volatile int client_ok;
static void *tcp_client(void *arg) {
    (void)arg;
    int c = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0);
    struct sockaddr_in a = lo(TCP_PORT);
    if (connect(c, (struct sockaddr *)&a, sizeof a) != 0) { printf("    client connect errno %d\n", errno); close(c); return NULL; }
    struct sockaddr_in me, peer; socklen_t ml = sizeof me, pl = sizeof peer;
    getsockname(c, (struct sockaddr *)&me, &ml);
    getpeername(c, (struct sockaddr *)&peer, &pl);
    int names = is_lo(&me) && ntohs(me.sin_port) != 0 && is_lo(&peer) && ntohs(peer.sin_port) == TCP_PORT;
    if (!names) printf("    client names wrong\n");
    if (write(c, "ping", 4) != 4) { close(c); return NULL; }
    char buf[8] = { 0 };
    int r = read_wait(c, buf, sizeof buf, 3000);
    client_ok = names && r == 4 && memcmp(buf, "pong", 4) == 0;
    close(c);
    return NULL;
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    printf("loopprobe: TCP + UDP over 127.0.0.1 (K3)\n");

    section("TCP listen/connect/accept on 127.0.0.1");
    int l = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0);
    int one = 1;
    setsockopt(l, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    struct sockaddr_in la = lo(TCP_PORT);
    check(bind(l, (struct sockaddr *)&la, sizeof la) == 0, "bind(127.0.0.1:9191)");
    check(listen(l, 4) == 0, "listen");
    pthread_t th;
    client_ok = 0;
    pthread_create(&th, NULL, tcp_client, NULL);
    struct pollfd p = { l, POLLIN, 0 };
    check(poll(&p, 1, 3000) == 1 && (p.revents & POLLIN), "poll: listener readable");
    struct sockaddr_in peer; socklen_t pl = sizeof peer;
    int s = accept4(l, (struct sockaddr *)&peer, &pl, SOCK_CLOEXEC);
    check(s >= 0, "accept");
    check(s >= 0 && is_lo(&peer) && ntohs(peer.sin_port) != 0, "accepted peer is 127.0.0.1:<port>");
    char buf[64] = { 0 };
    check(s >= 0 && read_wait(s, buf, 4, 3000) == 4 && memcmp(buf, "ping", 4) == 0, "server reads ping");
    check(s >= 0 && write(s, "pong", 4) == 4, "server writes pong");
    pthread_join(th, NULL);
    check(client_ok, "client: names are 127.0.0.1, reads pong");
    check(s >= 0 && read_wait(s, buf, sizeof buf, 3000) == 0, "server sees EOF after the client closes");
    if (s >= 0) close(s);

    section("non-blocking connect");
    int c = socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
    int rc = connect(c, (struct sockaddr *)&la, sizeof la);
    check(rc == 0 || errno == EINPROGRESS, "connect: 0 or EINPROGRESS");
    p = (struct pollfd){ c, POLLOUT, 0 };
    check(poll(&p, 1, 3000) == 1 && (p.revents & POLLOUT), "poll: writable once connected");
    int err = -1; socklen_t el = sizeof err;
    check(getsockopt(c, SOL_SOCKET, SO_ERROR, &err, &el) == 0 && err == 0, "SO_ERROR == 0");
    s = accept4(l, NULL, NULL, SOCK_CLOEXEC);
    check(s >= 0, "accepted it");
    if (s >= 0) close(s);
    close(c);
    close(l);

    section("write then close at once (Ladybird tcp_socket_write)");
    {
        int l2 = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0);
        setsockopt(l2, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
        check(bind(l2, (struct sockaddr *)&la, sizeof la) == 0 && listen(l2, 4) == 0, "listen again on the same port");
        int cc = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0);
        check(connect(cc, (struct sockaddr *)&la, sizeof la) == 0, "blocking connect");
        int ss = accept4(l2, NULL, NULL, SOCK_CLOEXEC);
        check(ss >= 0, "blocking accept");
        check(write(cc, "last words", 10) == 10, "client writes");
        close(cc); // immediately: nothing has polled the stack since the write
        memset(buf, 0, sizeof buf);
        check(ss >= 0 && read_wait(ss, buf, sizeof buf, 3000) == 10 && memcmp(buf, "last words", 10) == 0, "server still reads every byte");
        check(ss >= 0 && read_wait(ss, buf, sizeof buf, 3000) == 0, "then EOF");
        if (ss >= 0) close(ss);
        close(l2);
    }

    section("refused");
    c = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0);
    struct sockaddr_in dead = lo(DEAD_PORT);
    errno = 0;
    check(connect(c, (struct sockaddr *)&dead, sizeof dead) == -1 && errno == ECONNREFUSED, "blocking connect to a closed port: ECONNREFUSED");
    close(c);
    c = socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
    rc = connect(c, (struct sockaddr *)&dead, sizeof dead);
    if (rc == -1 && errno == EINPROGRESS) {
        p = (struct pollfd){ c, POLLOUT, 0 };
        poll(&p, 1, 3000);
        err = 0; el = sizeof err;
        getsockopt(c, SOL_SOCKET, SO_ERROR, &err, &el);
        check(err == ECONNREFUSED, "non-blocking connect to a closed port: SO_ERROR ECONNREFUSED");
    } else {
        check(rc == -1 && errno == ECONNREFUSED, "non-blocking connect to a closed port: ECONNREFUSED");
    }
    close(c);

    section("INADDR_ANY listener reached via 127.0.0.1");
    {
        int la2 = socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
        setsockopt(la2, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
        struct sockaddr_in any = { 0 };
        any.sin_family = AF_INET;
        any.sin_port = htons(ANY_PORT);
        any.sin_addr.s_addr = htonl(INADDR_ANY);
        check(bind(la2, (struct sockaddr *)&any, sizeof any) == 0 && listen(la2, 4) == 0, "bind(0.0.0.0:9194) + listen");
        int acc = 0; socklen_t ol = sizeof acc;
        check(getsockopt(la2, SOL_SOCKET, SO_ACCEPTCONN, &acc, &ol) == 0 && acc == 1, "SO_ACCEPTCONN == 1");
        int cc = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0);
        struct sockaddr_in to = lo(ANY_PORT);
        check(connect(cc, (struct sockaddr *)&to, sizeof to) == 0, "connect(127.0.0.1:9194)");
        p = (struct pollfd){ la2, POLLIN, 0 };
        check(poll(&p, 1, 3000) == 1 && (p.revents & POLLIN), "poll: listener readable");
        struct sockaddr_in pa; socklen_t pal = sizeof pa;
        int ss = accept4(la2, (struct sockaddr *)&pa, &pal, SOCK_CLOEXEC);
        check(ss >= 0 && is_lo(&pa), "accept: peer is 127.0.0.1");
        check(write(cc, "any!", 4) == 4, "client writes");
        memset(buf, 0, sizeof buf);
        check(ss >= 0 && read_wait(ss, buf, sizeof buf, 3000) == 4 && memcmp(buf, "any!", 4) == 0, "server reads it");
        errno = 0;
        check(accept4(la2, NULL, NULL, 0) == -1 && errno == EAGAIN, "nothing else pending: EAGAIN");
        if (ss >= 0) close(ss);
        close(cc);
        close(la2);
    }

    section("UDP on 127.0.0.1");
    int us = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0);
    struct sockaddr_in ua = lo(UDP_PORT);
    check(bind(us, (struct sockaddr *)&ua, sizeof ua) == 0, "server bind(127.0.0.1:9192)");
    int uc = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0);
    check(connect(uc, (struct sockaddr *)&ua, sizeof ua) == 0, "client connect");
    check(write(uc, "hello udp", 9) == 9, "client write");
    struct timeval tv = { 3, 0 };
    setsockopt(us, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    setsockopt(uc, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    struct sockaddr_in from; socklen_t fl = sizeof from;
    memset(buf, 0, sizeof buf);
    int n = (int)recvfrom(us, buf, sizeof buf, 0, (struct sockaddr *)&from, &fl);
    check(n == 9 && memcmp(buf, "hello udp", 9) == 0, "server recvfrom gets the datagram");
    check(n == 9 && is_lo(&from) && ntohs(from.sin_port) != 0, "from 127.0.0.1:<client port>");
    check(sendto(us, "reply!", 6, 0, (struct sockaddr *)&from, fl) == 6, "server sendto the client");
    p = (struct pollfd){ uc, POLLIN, 0 };
    check(poll(&p, 1, 3000) == 1, "client readable");
    int pending = -1;
    check(ioctl(uc, FIONREAD, &pending) == 0 && pending == 6, "FIONREAD == 6");
    memset(buf, 0, sizeof buf);
    check(read(uc, buf, sizeof buf) == 6 && memcmp(buf, "reply!", 6) == 0, "client reads the reply");
    close(uc);
    close(us);

    printf("loopprobe: %s (%d failure%s)\n", failures ? "FAILED" : "ALL PASSED", failures, failures == 1 ? "" : "s");
    return failures ? 1 : 0;
}
