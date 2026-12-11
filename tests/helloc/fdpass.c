// B1: passing file descriptors over a socketpair (sendmsg/recvmsg + SCM_RIGHTS), and the
// sockopt/sockname calls that come with real sockets.
//
// This is how Ladybird's processes give each other things: WebContent gets its RequestServer
// socket, its shared bitmaps and its ImageDecoder connection as descriptors in IPC messages
// (LibCore/Socket.cpp send_message / receive_message, up to 128 per message). Each check names one
// rule, and the cross-process one does exactly what Ladybird does: hand a descriptor to a FORKED
// process and have it use it.
//
// Linux-verified on the host first. Bounded waits only; every result is checked by its effect.

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/syscall.h>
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

static void sleep_ms(long ms) {
    struct timespec ts = { ms / 1000, (ms % 1000) * 1000000L };
    nanosleep(&ts, NULL);
}

// Send `len` bytes with `n` descriptors attached (n may be 0).
static ssize_t send_fds(int sock, const void *data, size_t len, const int *fds, int n) {
    char ctl[CMSG_SPACE(sizeof(int) * 128)];
    memset(ctl, 0, sizeof ctl);
    struct iovec iov = { (void *)data, len };
    struct msghdr m = { 0 };
    m.msg_iov = &iov;
    m.msg_iovlen = 1;
    if (n > 0) {
        m.msg_control = ctl;
        m.msg_controllen = CMSG_LEN(sizeof(int) * n);
        struct cmsghdr *c = CMSG_FIRSTHDR(&m);
        c->cmsg_level = SOL_SOCKET;
        c->cmsg_type = SCM_RIGHTS;
        c->cmsg_len = CMSG_LEN(sizeof(int) * n);
        memcpy(CMSG_DATA(c), fds, sizeof(int) * n);
    }
    return sendmsg(sock, &m, 0);
}

// Receive into buf with room for `room` descriptors; returns bytes, fills fds/nfds/flags.
static ssize_t recv_fds(int sock, void *buf, size_t len, int *fds, int room, int *nfds, int *flags, int rflags) {
    char ctl[CMSG_SPACE(sizeof(int) * 128)];
    memset(ctl, 0, sizeof ctl);
    struct iovec iov = { buf, len };
    struct msghdr m = { 0 };
    m.msg_iov = &iov;
    m.msg_iovlen = 1;
    m.msg_control = room > 0 ? ctl : NULL;
    m.msg_controllen = room > 0 ? CMSG_SPACE(sizeof(int) * room) : 0;
    ssize_t r = -1;
    for (int i = 0; i < 100; i++) { // bounded: up to 2 s for data to arrive
        r = recvmsg(sock, &m, rflags);
        if (r >= 0 || errno != EAGAIN) break;
        sleep_ms(20);
    }
    *nfds = 0;
    *flags = m.msg_flags;
    if (r < 0) return r;
    for (struct cmsghdr *c = CMSG_FIRSTHDR(&m); c; c = CMSG_NXTHDR(&m, c)) {
        if (c->cmsg_level == SOL_SOCKET && c->cmsg_type == SCM_RIGHTS) {
            int n = (int)((c->cmsg_len - CMSG_LEN(0)) / sizeof(int));
            memcpy(fds + *nfds, CMSG_DATA(c), sizeof(int) * n);
            *nfds += n;
        }
    }
    return r;
}

static int pair(int sv[2]) { return socketpair(AF_UNIX, SOCK_STREAM, 0, sv); }

int main(void) {
    printf("fdpass: SCM_RIGHTS over socketpair + sockopts\n");
    fflush(stdout);

    printf("[pass a descriptor, same process]\n");
    {
        int sv[2], p[2], got[4], n, fl;
        char b[8] = { 0 };
        pair(sv);
        if (pipe(p) != 0) { check(0, "pipe"); return 1; }
        check(send_fds(sv[0], "M", 1, &p[1], 1) == 1, "sendmsg with one fd sends its byte");
        check(recv_fds(sv[1], b, sizeof b, got, 4, &n, &fl, 0) == 1 && b[0] == 'M' && n == 1, "recvmsg returns the byte and one fd");
        if (n == 1) {
            check(got[0] != p[1] && write(got[0], "xyz", 3) == 3, "the received fd is a new number that writes");
            char r[4] = { 0 };
            check(read(p[0], r, 3) == 3 && memcmp(r, "xyz", 3) == 0, "...into the SAME pipe the sender passed");
            close(got[0]);
        }
        close(p[0]); close(p[1]); close(sv[0]); close(sv[1]);
    }

    printf("[pass a descriptor to a forked process]\n");
    {
        int sv[2], p[2];
        pair(sv);
        pid_t c = fork();
        if (c == 0) {
            // The child: receive one descriptor and write through it. Like a helper process
            // receiving the socket its parent set up after spawning it.
            close(sv[0]);
            int got[4], n, fl;
            char b[4];
            ssize_t r = recv_fds(sv[1], b, sizeof b, got, 4, &n, &fl, 0);
            // The exit status says WHICH step failed, so a failure names its cause:
            //   10+errno recvmsg failed · 5 recvmsg saw EOF · 6 no fd arrived · 7+ wrong count
            //   80+errno the write through the received fd failed
            if (r < 0) _exit(10 + (errno & 0x3f));
            if (r == 0) _exit(5);
            if (n == 0) _exit(6);
            if (n != 1) _exit(7);
            if (write(got[0], "child", 5) != 5) _exit(80 + (errno & 0x3f));
            _exit(0);
        }
        close(sv[1]);
        // The pipe is made AFTER the fork, so the only way the child can hold it is by being sent it.
        if (pipe(p) != 0) { check(0, "pipe"); return 1; }
        send_fds(sv[0], "F", 1, &p[1], 1);
        close(p[1]);
        fcntl(p[0], F_SETFL, O_NONBLOCK);
        char r[8] = { 0 };
        int got = 0;
        for (int i = 0; i < 100 && got <= 0; i++) { got = (int)read(p[0], r, 5); if (got <= 0) sleep_ms(20); }
        int status = 0;
        for (int i = 0; i < 100 && waitpid(c, &status, WNOHANG) == 0; i++) sleep_ms(10);
        check(got == 5 && memcmp(r, "child", 5) == 0, "a pipe created after fork reached the child and it wrote through it");
        if (got != 5) printf("        child exit status %d (see the codes in the child)\n", WIFEXITED(status) ? WEXITSTATUS(status) : -1);
        close(p[0]); close(sv[0]);
    }

    printf("[stream boundaries and truncation]\n");
    {
        int sv[2], p[2], got[8], n, fl;
        char b[16] = { 0 };
        pair(sv);
        if (pipe(p) != 0) { check(0, "pipe"); return 1; }
        send_fds(sv[0], "AB", 2, &p[0], 1);
        send_fds(sv[0], "CD", 2, &p[1], 1);
        ssize_t r1 = recv_fds(sv[1], b, sizeof b, got, 8, &n, &fl, 0);
        check(r1 == 2 && memcmp(b, "AB", 2) == 0 && n == 1, "one recvmsg stops before the next message's descriptors");
        if (n == 1) close(got[0]);
        ssize_t r2 = recv_fds(sv[1], b, sizeof b, got, 8, &n, &fl, 0);
        check(r2 == 2 && memcmp(b, "CD", 2) == 0 && n == 1, "the next recvmsg gets the second message and its fd");
        if (n == 1) close(got[0]);

        int three[3] = { p[0], p[1], p[0] };
        send_fds(sv[0], "T", 1, three, 3);
        ssize_t r3 = recv_fds(sv[1], b, sizeof b, got, 1, &n, &fl, 0);
        // CMSG_SPACE(sizeof(int)) is 24 bytes after alignment, which holds TWO ints: Linux fills
        // (controllen - 16) / 4 of them, delivers 2 of the 3, and flags the third as truncated.
        check(r3 == 1 && n == 2 && (fl & MSG_CTRUNC), "a 24-byte control buffer: 2 of 3 fds delivered, MSG_CTRUNC set");
        for (int i = 0; i < n; i++) close(got[i]);

        send_fds(sv[0], "C", 1, &p[0], 1);
        ssize_t r4 = recv_fds(sv[1], b, sizeof b, got, 4, &n, &fl, MSG_CMSG_CLOEXEC);
        check(r4 == 1 && n == 1 && (fcntl(got[0], F_GETFD) & FD_CLOEXEC), "MSG_CMSG_CLOEXEC marks the received fd");
        if (n == 1) close(got[0]);

        send_fds(sv[0], "R", 1, &p[0], 1);
        char rb[4] = { 0 };
        check(read(sv[1], rb, 4) == 1 && rb[0] == 'R', "a plain read() still gets the bytes (their fds are discarded)");

        int bad = 200;
        errno = 0;
        check(send_fds(sv[0], "X", 1, &bad, 1) < 0 && errno == EBADF, "sending a closed descriptor is EBADF and sends nothing");
        close(p[0]); close(p[1]); close(sv[0]); close(sv[1]);
    }

    printf("[128 descriptors in one message, as Ladybird may send]\n");
    {
        int sv[2], p[2];
        pair(sv);
        if (pipe(p) != 0) { check(0, "pipe"); return 1; }
        int many[128];
        for (int i = 0; i < 128; i++) many[i] = p[1];
        check(send_fds(sv[0], "N", 1, many, 128) == 1, "sendmsg with 128 fds");
        int got[128], n, fl;
        char b[2];
        ssize_t r = recv_fds(sv[1], b, sizeof b, got, 128, &n, &fl, 0);
        check(r == 1 && n == 128 && !(fl & MSG_CTRUNC), "recvmsg delivers all 128");
        for (int i = 0; i < n; i++) close(got[i]);
        close(p[0]); close(p[1]); close(sv[0]); close(sv[1]);
    }

    printf("[a failed recvmsg leaves the header alone]\n");
    {
        // Deterministic form of a race found on Nyx: a recvmsg that found nothing (EAGAIN) wrote
        // msg_controllen = 0 back, musl copies the header back even on error, and the caller's
        // retry then had no room for the descriptors when they arrived.
        int sv[2];
        pair(sv);
        char ctl[CMSG_SPACE(sizeof(int) * 4)];
        char b[4];
        struct iovec iov = { b, sizeof b };
        struct msghdr m = { 0 };
        m.msg_iov = &iov;
        m.msg_iovlen = 1;
        m.msg_control = ctl;
        m.msg_controllen = sizeof ctl;
        errno = 0;
        ssize_t r = recvmsg(sv[1], &m, MSG_DONTWAIT);
        check(r < 0 && errno == EAGAIN, "recvmsg on an empty socket is EAGAIN");
        check(m.msg_controllen == sizeof ctl, "...and msg_controllen is unchanged, so a retry can still receive fds");
        close(sv[0]); close(sv[1]);
    }

    printf("[EOF]\n");
    {
        int sv[2], got[2], n, fl;
        char b[4];
        pair(sv);
        close(sv[0]);
        check(recv_fds(sv[1], b, sizeof b, got, 2, &n, &fl, 0) == 0, "recvmsg after the peer closed returns 0");
        close(sv[1]);
    }

    printf("[sockopts and names]\n");
    {
        int sv[2];
        pair(sv);
        int v = -1;
        socklen_t l = sizeof v;
        check(getsockopt(sv[0], SOL_SOCKET, SO_TYPE, &v, &l) == 0 && v == SOCK_STREAM, "socketpair SO_TYPE is SOCK_STREAM");
        l = sizeof v;
        check(getsockopt(sv[0], SOL_SOCKET, SO_DOMAIN, &v, &l) == 0 && v == AF_UNIX, "socketpair SO_DOMAIN is AF_UNIX");
        int big = 1 << 20;
        check(setsockopt(sv[0], SOL_SOCKET, SO_SNDBUF, &big, sizeof big) == 0, "setsockopt SO_SNDBUF is accepted");
        struct sockaddr_un su;
        l = sizeof su;
        check(getsockname(sv[0], (struct sockaddr *)&su, &l) == 0 && su.sun_family == AF_UNIX && l == sizeof(sa_family_t),
              "getsockname on a socketpair: AF_UNIX, unnamed");
        l = sizeof su;
        check(getpeername(sv[0], (struct sockaddr *)&su, &l) == 0 && su.sun_family == AF_UNIX, "getpeername on a connected pair");
        close(sv[0]); close(sv[1]);

        int t = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0);
        l = sizeof v;
        check(t >= 0 && getsockopt(t, SOL_SOCKET, SO_TYPE, &v, &l) == 0 && v == SOCK_STREAM, "TCP socket SO_TYPE is SOCK_STREAM");
        l = sizeof v;
        check(getsockopt(t, SOL_SOCKET, SO_ERROR, &v, &l) == 0 && v == 0, "SO_ERROR is 0 on a fresh TCP socket");
        int one = 1;
        l = sizeof v;
        check(setsockopt(t, IPPROTO_TCP, TCP_NODELAY, &one, sizeof one) == 0
              && getsockopt(t, IPPROTO_TCP, TCP_NODELAY, &v, &l) == 0 && v != 0, "TCP_NODELAY sets and reads back");
        struct sockaddr_in sin;
        l = sizeof sin;
        errno = 0;
        check(getpeername(t, (struct sockaddr *)&sin, &l) < 0 && errno == ENOTCONN, "getpeername on an unconnected TCP socket is ENOTCONN");
        int p[2];
        if (pipe(p) == 0) {
            errno = 0;
            l = sizeof v;
            check(getsockopt(p[0], SOL_SOCKET, SO_TYPE, &v, &l) < 0 && errno == ENOTSOCK, "getsockopt on a pipe is ENOTSOCK");
            close(p[0]); close(p[1]);
        }
        if (t >= 0) close(t);
    }

    printf("[kernel addresses are refused]\n");
    {
        // 0x200000 is where Nyx's kernel image lives (and is unmapped user space on Linux). A range
        // check alone accepts it, since this kernel is in the lower half: the M1-T3 hole.
        void *kernel = (void *)0x200000;
        int sv[2];
        pair(sv);
        // Raw syscalls: musl's recvmsg/sendmsg wrappers copy the msghdr in USER space first (to
        // clear its padding), so through them the probe itself would fault before the kernel saw
        // the pointer.
        errno = 0;
        check(syscall(SYS_recvmsg, sv[0], kernel, MSG_DONTWAIT) < 0 && errno == EFAULT, "recvmsg with a msghdr in kernel memory is EFAULT");
        errno = 0;
        check(syscall(SYS_sendmsg, sv[0], kernel, 0) < 0 && errno == EFAULT, "sendmsg with a msghdr in kernel memory is EFAULT");
        socklen_t l = 4;
        errno = 0;
        check(getsockopt(sv[0], SOL_SOCKET, SO_TYPE, kernel, &l) < 0 && errno == EFAULT, "getsockopt writing into kernel memory is EFAULT");
        close(sv[0]); close(sv[1]);
    }

    printf("fdpass: %s (%d failure%s)\n", failures ? "FAILED" : "ALL PASSED", failures, failures == 1 ? "" : "s");
    fflush(stdout);
    return failures ? 1 : 0;
}
