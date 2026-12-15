// UDP sockets that behave like UDP sockets (task #8).
//
// Ladybird resolves DNS itself, over UDP: socket(SOCK_DGRAM), sendto() a resolver, and a blocking or
// timed recvfrom() for the answer. Nyx's UDP recv used to return EAGAIN at once whenever no datagram
// was queued, whatever the socket's mode or SO_RCVTIMEO said; bind(2) did not exist (ENOSYS);
// sendto() ignored its address; recvfrom() never said who sent the datagram.
//
//   - bind to a chosen port (getsockname agrees); bind to port 0 keeps an ephemeral one
//   - MSG_DONTWAIT and SOCK_NONBLOCK: EAGAIN at once
//   - a blocking recv with SO_RCVTIMEO waits for the timeout, then EAGAIN
//   - a thread blocked in recv forever still dies with its process (exit_group)
//   - write() on an unconnected UDP socket is EDESTADDRREQ; sendto() with an address works
//   - a loopback round trip reports the sender (skipped where the stack has no loopback)
//
// Linux-verified on the host first. Under QEMU Nyx has no NIC driver (only RTL8168 and iwlwifi), so
// nothing here needs a datagram to cross a real wire.

#define _GNU_SOURCE
#include <arpa/inet.h>
#include <netdb.h>
#include <poll.h>
#include <sys/uio.h>
#include <errno.h>
#include <netinet/in.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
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

static void section(const char *s) { printf("[%s]\n", s); fflush(stdout); }

static void sleep_ms(long ms) {
    struct timespec ts = { ms / 1000, (ms % 1000) * 1000000L };
    nanosleep(&ts, NULL);
}

static long now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec * 1000L + ts.tv_nsec / 1000000L;
}

static int reap(pid_t c, int ms) {
    for (int i = 0; i < ms / 10; i++) {
        int st = 0;
        if (waitpid(c, &st, WNOHANG) == c) return WIFEXITED(st) ? WEXITSTATUS(st) : -3;
        sleep_ms(10);
    }
    return -2;
}

static struct sockaddr_in sin_of(const char *ip, int port) {
    struct sockaddr_in a;
    memset(&a, 0, sizeof a);
    a.sin_family = AF_INET;
    a.sin_port = htons((unsigned short)port);
    inet_pton(AF_INET, ip, &a.sin_addr);
    return a;
}

static int local_port(int fd) {
    struct sockaddr_in a;
    socklen_t l = sizeof a;
    if (getsockname(fd, (struct sockaddr *)&a, &l) != 0) return -1;
    return ntohs(a.sin_port);
}

static int blocker_fd = -1;
static void *recv_forever(void *arg) {
    (void)arg;
    char b[16];
    recv(blocker_fd, b, sizeof b, 0);   // no timeout: only the process ending gets it out
    return NULL;
}

int main(void) {
    printf("udpprobe: UDP sockets (bind, blocking recv, timeouts, sendto/recvfrom)\n");
    fflush(stdout);

    int s = socket(AF_INET, SOCK_DGRAM, 0);
    if (s < 0) {
        printf("  skip  no network stack (socket: errno %d)\n", errno);
        printf("udpprobe: ALL PASSED (0 failures)\n");
        return 0;
    }

    section("bind");
    struct sockaddr_in any = sin_of("0.0.0.0", 40500);
    check(bind(s, (struct sockaddr *)&any, sizeof any) == 0, "bind(0.0.0.0:40500)");
    check(local_port(s) == 40500, "getsockname reports port 40500");
    int s2 = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in eph = sin_of("0.0.0.0", 0);
    check(bind(s2, (struct sockaddr *)&eph, sizeof eph) == 0, "bind(port 0) succeeds");
    check(local_port(s2) > 0, "and leaves a real (ephemeral) port");
    struct sockaddr_in bad = any;
    bad.sin_family = 10; // AF_INET6
    int s3 = socket(AF_INET, SOCK_DGRAM, 0);   // fresh: Linux checks "already bound" first
    errno = 0;
    // Linux says EINVAL for this, Nyx EAFNOSUPPORT; both refuse it, which is what matters.
    check(bind(s3, (struct sockaddr *)&bad, sizeof bad) < 0 && (errno == EAFNOSUPPORT || errno == EINVAL),
          "a non-AF_INET address is refused");
    close(s3);

    section("non-blocking receives return at once");
    char buf[64];
    long t0 = now_ms();
    errno = 0;
    check(recv(s, buf, sizeof buf, MSG_DONTWAIT) < 0 && (errno == EAGAIN || errno == EWOULDBLOCK),
          "recv(MSG_DONTWAIT) with nothing queued is EAGAIN");
    int nb = socket(AF_INET, SOCK_DGRAM | SOCK_NONBLOCK, 0);
    errno = 0;
    check(recv(nb, buf, sizeof buf, 0) < 0 && (errno == EAGAIN || errno == EWOULDBLOCK),
          "a SOCK_NONBLOCK socket's recv is EAGAIN");
    check(now_ms() - t0 < 1000, "both without waiting");
    close(nb);

    section("a blocking recv waits for SO_RCVTIMEO");
    struct timeval tv = { 0, 600000 };
    check(setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv) == 0, "SO_RCVTIMEO 600 ms");
    t0 = now_ms();
    errno = 0;
    int r = (int)recv(s, buf, sizeof buf, 0);
    long waited = now_ms() - t0;
    check(r < 0 && (errno == EAGAIN || errno == EWOULDBLOCK), "nothing arrives: EAGAIN");
    check(waited >= 400 && waited < 5000, "after actually waiting (~600 ms, not at once)");
    if (!(waited >= 400 && waited < 5000)) printf("        waited %ld ms\n", waited);

    section("a thread blocked in recv dies with its process");
    pid_t c = fork();
    if (c == 0) {
        blocker_fd = socket(AF_INET, SOCK_DGRAM, 0);
        pthread_t th;
        pthread_create(&th, NULL, recv_forever, NULL);
        sleep_ms(200);
        exit(31);
    }
    int code = reap(c, 4000);
    check(code == 31, "exit() from main ends the process, blocked recv and all, within 4 s");
    if (code != 31) printf("        got %d (-2 = the blocked thread kept it alive)\n", code);

    section("sending");
    int u = socket(AF_INET, SOCK_DGRAM, 0);
    errno = 0;
    check(write(u, "x", 1) < 0 && errno == EDESTADDRREQ, "write() on an unconnected UDP socket is EDESTADDRREQ");
    struct sockaddr_in dst = sin_of("192.0.2.1", 9); // TEST-NET-1 (RFC 5737): routable, never answered
    check(sendto(u, "hello", 5, 0, (struct sockaddr *)&dst, sizeof dst) == 5, "sendto() an address works without connect()");
    check(connect(u, (struct sockaddr *)&dst, sizeof dst) == 0, "connect() a UDP socket");
    check(send(u, "again", 5, 0) == 5, "then send() goes to the connected peer");
    close(u);

    section("loopback round trip reports the sender");
    int a = socket(AF_INET, SOCK_DGRAM, 0), b = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in la = sin_of("127.0.0.1", 40501), lb = sin_of("127.0.0.1", 40502);
    bind(a, (struct sockaddr *)&la, sizeof la);
    bind(b, (struct sockaddr *)&lb, sizeof lb);
    struct timeval one = { 1, 0 };
    setsockopt(b, SOL_SOCKET, SO_RCVTIMEO, &one, sizeof one);
    sendto(a, "ping", 4, 0, (struct sockaddr *)&lb, sizeof lb);
    struct sockaddr_in from;
    socklen_t fl = sizeof from;
    memset(&from, 0, sizeof from);
    r = (int)recvfrom(b, buf, sizeof buf, 0, (struct sockaddr *)&from, &fl);
    if (r < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
        printf("  skip  nothing came back over 127.0.0.1 (no loopback interface on this stack)\n");
    } else {
        check(r == 4 && memcmp(buf, "ping", 4) == 0, "recvfrom gets the datagram");
        check(fl == sizeof from && from.sin_family == AF_INET && ntohs(from.sin_port) == 40501,
              "and the sender's address (port 40501)");
    }
    close(a); close(b); close(s); close(s2);

    // The one case that needs a real network: what Ladybird's resolver does. A DNS query for
    // example.com (type A) to a public resolver, a timed blocking recvfrom, and the answer checked
    // for the right transaction ID, the response bit, and the resolver as sender. With no link
    // (QEMU), nothing comes back within the timeout and this is a skip, not a failure.
    section("a real DNS query over UDP (needs a network)");
    static const unsigned char q[] = {
        0x4e, 0x59, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // id 0x4e59, RD, 1 question
        7, 'e', 'x', 'a', 'm', 'p', 'l', 'e', 3, 'c', 'o', 'm', 0, 0x00, 0x01, 0x00, 0x01,
    };
    // The network's own resolver first (Nyx synthesises /etc/resolv.conf from the DHCP lease),
    // then the public ones. Each is tried and reported separately, so a run tells "user UDP is
    // broken" apart from "this network blocks outside DNS".
    static char lease_ns[64] = "";
    FILE *rc = fopen("/etc/resolv.conf", "r");
    if (rc) {
        char line[128];
        while (fgets(line, sizeof line, rc))
            if (sscanf(line, "nameserver %63s", lease_ns) == 1) break;
        fclose(rc);
    }
    printf("        /etc/resolv.conf: %s\n", rc ? (lease_ns[0] ? lease_ns : "(no nameserver line)") : "(cannot open)");
    const char *resolvers[3] = { lease_ns, "1.1.1.1", "8.8.8.8" };
    int answered = 0;
    for (int i = 0; i < 3 && !answered; i++) {
        if (!resolvers[i][0]) continue;
        int d = socket(AF_INET, SOCK_DGRAM, 0);
        struct timeval three = { 3, 0 };
        setsockopt(d, SOL_SOCKET, SO_RCVTIMEO, &three, sizeof three);
        struct sockaddr_in rs = sin_of(resolvers[i], 53);
        long s0 = now_ms();
        ssize_t sent = sendto(d, q, sizeof q, 0, (struct sockaddr *)&rs, sizeof rs);
        if (sent != (ssize_t)sizeof q) {
            printf("        %s: sendto returned %zd (errno %d)\n", resolvers[i], sent, errno);
            close(d);
            continue;
        }
        unsigned char ans[512];
        memset(&from, 0, sizeof from);
        fl = sizeof from;
        r = (int)recvfrom(d, ans, sizeof ans, 0, (struct sockaddr *)&from, &fl);
        if (r <= 0)
            printf("        %s: sent %zd bytes, no reply (recvfrom %d, errno %d, after %ld ms)\n", resolvers[i], sent, r, errno, now_ms() - s0);
        if (r > 0) {
            answered = 1;
            printf("        %s answered %d bytes\n", resolvers[i], r);
            check(r >= 12 && ans[0] == 0x4e && ans[1] == 0x59, "the reply carries our transaction ID");
            check(r >= 12 && (ans[2] & 0x80) && (ans[3] & 0x0f) == 0, "it is a response with no error (RCODE 0)");
            check(r >= 12 && ((ans[6] << 8) | ans[7]) >= 1, "with at least one answer record");
            check(from.sin_addr.s_addr == rs.sin_addr.s_addr && ntohs(from.sin_port) == 53,
                  "recvfrom names the resolver as the sender");
        }
        close(d);
    }
    if (!answered) printf("  skip  no DNS reply from any resolver within 3 s (no network?)\n");

    // The path musl's resolver (getaddrinfo — curl's, Ladybird's) actually takes: sendmsg, then
    // recvmsg, then a memcmp of ALL 16 bytes of msg_name against the server it asked. Nyx's recvmsg
    // once left msg_name unfilled on UDP, every reply was discarded, and getaddrinfo timed out while
    // recvfrom to the same server worked. Only meaningful once a resolver has answered.
    if (answered) {
        section("the resolver's own path: sendmsg/recvmsg, then getaddrinfo");
        const char *ns = NULL;
        for (int i = 0; i < 3; i++) if (resolvers[i][0]) { ns = resolvers[i]; break; }
        int d = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
        struct sockaddr_in any0 = sin_of("0.0.0.0", 0), rs = sin_of(ns, 53);
        bind(d, (struct sockaddr *)&any0, sizeof any0);
        struct iovec siov = { (void *)q, sizeof q };
        struct msghdr sm = { .msg_name = &rs, .msg_namelen = sizeof rs, .msg_iov = &siov, .msg_iovlen = 1 };
        check(sendmsg(d, &sm, MSG_NOSIGNAL) == (ssize_t)sizeof q, "sendmsg to the resolver (msg_name, MSG_NOSIGNAL)");
        unsigned char ans[512];
        struct sockaddr_in got;
        memset(&got, 0xAA, sizeof got); // so an unwritten sin_zero shows up
        struct iovec riov = { ans, sizeof ans };
        struct msghdr rm = { .msg_name = &got, .msg_namelen = sizeof got, .msg_iov = &riov, .msg_iovlen = 1 };
        struct pollfd pf = { d, POLLIN, 0 };
        ssize_t rn = -1;
        if (poll(&pf, 1, 3000) == 1) rn = recvmsg(d, &rm, 0);
        check(rn > 12 && ans[0] == 0x4e && ans[1] == 0x59, "poll + recvmsg get the reply");
        check(rm.msg_namelen == sizeof got && memcmp(&got, &rs, sizeof rs) == 0,
              "msg_name is byte-for-byte the resolver's address (musl's memcmp)");
        close(d);

        struct addrinfo hints = { .ai_family = AF_INET, .ai_socktype = SOCK_STREAM }, *res = NULL;
        long g0 = now_ms();
        int gai = getaddrinfo("example.com", "443", &hints, &res);
        long gms = now_ms() - g0;
        check(gai == 0 && res, "getaddrinfo(\"example.com\") resolves");
        printf("        getaddrinfo: %s in %ld ms\n", gai == 0 ? "ok" : gai_strerror(gai), gms);
        if (res) freeaddrinfo(res);
    }

    printf("udpprobe: %s (%d failure%s)\n", failures ? "FAILED" : "ALL PASSED", failures, failures == 1 ? "" : "s");
    fflush(stdout);
    return failures ? 1 : 0;
}
