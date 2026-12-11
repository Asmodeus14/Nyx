// B2: shared memory the way Ladybird uses it. memfd_create, ftruncate, mmap(MAP_SHARED), the
// F_ADD_SEALS / F_GET_SEALS pair, and read-only file mappings.
//
// Ladybird's Core::AnonymousBuffer is a memfd: WebContent paints into one, hands the descriptor to
// the UI process over IPC (B1), and both map it MAP_SHARED. Before trusting a buffer's size it
// seals it against SHRINK|GROW and checks st_size (AnonymousBuffer::snapshot). Fonts and ICU's
// data are mapped read-only from regular files (LibCore::MappedFile). Each check names one rule,
// and the cross-process ones do what Ladybird does.
//
// Linux-verified on the host first. Bounded waits only; every result is checked by its effect.

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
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

static int wait_child(pid_t c) {
    int status = -1;
    for (int i = 0; i < 300; i++) {
        if (waitpid(c, &status, WNOHANG) == c) return WIFEXITED(status) ? WEXITSTATUS(status) : -1;
        sleep_ms(10);
    }
    return -2; // did not finish in 3 s
}

static int send_fd(int sock, int fd) {
    char ctl[CMSG_SPACE(sizeof(int))];
    memset(ctl, 0, sizeof ctl);
    struct iovec iov = { "m", 1 };
    struct msghdr m = { 0 };
    m.msg_iov = &iov;
    m.msg_iovlen = 1;
    m.msg_control = ctl;
    m.msg_controllen = CMSG_LEN(sizeof(int));
    struct cmsghdr *c = CMSG_FIRSTHDR(&m);
    c->cmsg_level = SOL_SOCKET;
    c->cmsg_type = SCM_RIGHTS;
    c->cmsg_len = CMSG_LEN(sizeof(int));
    memcpy(CMSG_DATA(c), &fd, sizeof(int));
    return sendmsg(sock, &m, 0) == 1 ? 0 : -1;
}

static int recv_fd(int sock) {
    char ctl[CMSG_SPACE(sizeof(int) * 4)];
    char b[4];
    for (int i = 0; i < 200; i++) {
        struct iovec iov = { b, sizeof b };
        struct msghdr m = { 0 };
        m.msg_iov = &iov;
        m.msg_iovlen = 1;
        m.msg_control = ctl;
        m.msg_controllen = sizeof ctl;
        ssize_t r = recvmsg(sock, &m, 0);
        if (r > 0) {
            struct cmsghdr *c = CMSG_FIRSTHDR(&m);
            if (c && c->cmsg_type == SCM_RIGHTS) { int fd; memcpy(&fd, CMSG_DATA(c), sizeof fd); return fd; }
            return -1;
        }
        if (r == 0 || errno != EAGAIN) return -1;
        sleep_ms(10);
    }
    return -1;
}

int main(void) {
    printf("shmprobe: memfd + MAP_SHARED + seals + file mappings\n");
    fflush(stdout);
    const size_t PG = 4096;

    printf("[memfd basics]\n");
    int fd = memfd_create("nyx-probe", MFD_CLOEXEC | MFD_ALLOW_SEALING);
    check(fd >= 0, "memfd_create(MFD_CLOEXEC | MFD_ALLOW_SEALING)");
    if (fd < 0) { printf("shmprobe: FAILED (cannot continue)\n"); return 1; }
    check(fcntl(fd, F_GETFD) & FD_CLOEXEC, "MFD_CLOEXEC marks the fd close-on-exec");
    struct stat st;
    check(fstat(fd, &st) == 0 && st.st_size == 0 && S_ISREG(st.st_mode), "a new memfd is an empty regular file");
    size_t len = 3 * PG + 100;
    check(ftruncate(fd, (off_t)len) == 0, "ftruncate grows it");
    check(fstat(fd, &st) == 0 && st.st_size == (off_t)len, "fstat reports the new size");
    char z[8] = { 1, 1, 1, 1, 1, 1, 1, 1 };
    check(pread(fd, z, 8, 2 * PG) == 8 && memcmp(z, "\0\0\0\0\0\0\0\0", 8) == 0, "grown memory reads as zeros");

    printf("[MAP_SHARED in one process]\n");
    size_t maplen = 4 * PG;
    unsigned char *a = mmap(NULL, maplen, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    check(a != MAP_FAILED, "mmap(MAP_SHARED, PROT_READ|PROT_WRITE) of the memfd");
    if (a == MAP_FAILED) { printf("shmprobe: FAILED (cannot continue)\n"); return 1; }
    memcpy(a + PG + 7, "through-the-map", 15);
    char r[16] = { 0 };
    check(pread(fd, r, 15, PG + 7) == 15 && memcmp(r, "through-the-map", 15) == 0, "a write through the mapping is seen by pread");
    check(pwrite(fd, "via-pwrite", 10, 3 * PG) == 10 && memcmp(a + 3 * PG, "via-pwrite", 10) == 0, "a pwrite is seen through the mapping");
    unsigned char *b2 = mmap(NULL, maplen, PROT_READ, MAP_SHARED, fd, 0);
    check(b2 != MAP_FAILED && b2 != a && memcmp(b2 + PG + 7, "through-the-map", 15) == 0, "a second mapping sees the same memory");
    if (b2 != MAP_FAILED) munmap(b2, maplen);

    printf("[MAP_SHARED across fork: the mapping is inherited, not copied]\n");
    {
        pid_t c = fork();
        if (c == 0) {
            memcpy(a + 2 * PG, "child-was-here", 14);
            _exit(0);
        }
        int code = wait_child(c);
        check(code == 0 && memcmp(a + 2 * PG, "child-was-here", 14) == 0, "the child's write is visible to the parent");
        memcpy(a, "parent-after", 12);
        check(pread(fd, r, 12, 0) == 12 && memcmp(r, "parent-after", 12) == 0, "and the parent's mapping is still writable in place");
    }

    printf("[a memfd sent to another process over a socket, as Ladybird does]\n");
    {
        int sv[2];
        socketpair(AF_UNIX, SOCK_STREAM, 0, sv);
        pid_t c = fork();
        if (c == 0) {
            close(sv[0]);
            int got = recv_fd(sv[1]);
            if (got < 0) _exit(10);
            struct stat cs;
            if (fstat(got, &cs) != 0 || cs.st_size != (off_t)(2 * PG)) _exit(11);
            unsigned char *m = mmap(NULL, 2 * PG, PROT_READ | PROT_WRITE, MAP_SHARED, got, 0);
            if (m == MAP_FAILED) _exit(12);
            if (memcmp(m, "bitmap:", 7) != 0) _exit(13);
            memcpy(m + PG, "painted-by-child", 16);
            _exit(0);
        }
        close(sv[1]);
        // Made AFTER the fork, so the only way the child can reach it is by being sent it.
        int buf = memfd_create("bitmap", MFD_CLOEXEC);
        ftruncate(buf, (off_t)(2 * PG));
        unsigned char *m = mmap(NULL, 2 * PG, PROT_READ | PROT_WRITE, MAP_SHARED, buf, 0);
        memcpy(m, "bitmap:", 7);
        send_fd(sv[0], buf);
        int code = wait_child(c);
        check(code == 0, "the child received the memfd, saw its size and contents, and mapped it");
        if (code != 0) printf("        child exit %d (10 no fd, 11 size, 12 mmap, 13 contents)\n", code);
        check(memcmp(m + PG, "painted-by-child", 16) == 0, "what the child drew is in the parent's mapping");
        munmap(m, 2 * PG);
        close(buf);
        close(sv[0]);
    }

    printf("[seals]\n");
    {
        check(fcntl(fd, F_GET_SEALS) == 0, "a MFD_ALLOW_SEALING memfd starts with no seals");
        check(fcntl(fd, F_ADD_SEALS, F_SEAL_SHRINK | F_SEAL_GROW) == 0, "F_ADD_SEALS(SHRINK|GROW), as AnonymousBuffer::snapshot does");
        check(fcntl(fd, F_GET_SEALS) == (F_SEAL_SHRINK | F_SEAL_GROW), "F_GET_SEALS reads them back");
        errno = 0;
        check(ftruncate(fd, (off_t)(len + PG)) < 0 && errno == EPERM, "growing a GROW-sealed memfd is EPERM");
        errno = 0;
        check(ftruncate(fd, 10) < 0 && errno == EPERM, "shrinking a SHRINK-sealed memfd is EPERM");
        check(fcntl(fd, F_ADD_SEALS, F_SEAL_SEAL) == 0, "F_SEAL_SEAL");
        errno = 0;
        check(fcntl(fd, F_ADD_SEALS, F_SEAL_WRITE) < 0 && errno == EPERM, "no more seals after F_SEAL_SEAL");
        int ns = memfd_create("nosealing", 0);
        check(ns >= 0 && (fcntl(ns, F_GET_SEALS) & F_SEAL_SEAL), "without MFD_ALLOW_SEALING the memfd is pre-sealed against sealing");
        errno = 0;
        check(fcntl(ns, F_ADD_SEALS, F_SEAL_GROW) < 0 && errno == EPERM, "...so F_ADD_SEALS is EPERM");
        if (ns >= 0) close(ns);
    }

    printf("[lifetime: close while mapped, then MAP_PRIVATE]\n");
    {
        close(fd);
        memcpy(a + 5, "still-mapped", 12);
        check(memcmp(a + 5, "still-mapped", 12) == 0, "the mapping outlives the descriptor");
        munmap(a, maplen);

        int p = memfd_create("private", 0);
        ftruncate(p, (off_t)PG);
        pwrite(p, "original", 8, 0);
        unsigned char *pm = mmap(NULL, PG, PROT_READ | PROT_WRITE, MAP_PRIVATE, p, 0);
        check(pm != MAP_FAILED && memcmp(pm, "original", 8) == 0, "MAP_PRIVATE sees the memfd's contents");
        if (pm != MAP_FAILED) {
            memcpy(pm, "CHANGED!", 8);
            check(pread(p, r, 8, 0) == 8 && memcmp(r, "original", 8) == 0, "...and its writes stay private");
            munmap(pm, PG);
        }
        close(p);
    }

    printf("[read-only mapping of a regular file, as fonts and ICU data are mapped]\n");
    {
        const char *path = "/tmp/shmprobe.dat";
        int f = open(path, O_RDWR | O_CREAT | O_TRUNC, 0600);
        char block[5000];
        for (int i = 0; i < (int)sizeof block; i++) block[i] = (char)('a' + i % 26);
        check(f >= 0 && write(f, block, sizeof block) == (ssize_t)sizeof block, "write a 5000-byte file");
        if (f >= 0) close(f);
        f = open(path, O_RDONLY);
        unsigned char *fm = mmap(NULL, sizeof block, PROT_READ, MAP_PRIVATE, f, 0);
        check(fm != MAP_FAILED && memcmp(fm, block, sizeof block) == 0, "mmap(PROT_READ, MAP_PRIVATE) shows the file's bytes, across the page boundary");
        if (fm != MAP_FAILED) {
            check(fm[sizeof block] == 0 && fm[PG * 2 - 1] == 0, "the rest of the last page reads as zeros");
            munmap(fm, sizeof block);
        }
        unsigned char *fs = mmap(NULL, sizeof block, PROT_READ, MAP_SHARED, f, PG);
        check(fs != MAP_FAILED && memcmp(fs, block + PG, sizeof block - PG) == 0, "mmap(PROT_READ, MAP_SHARED) at a page offset");
        if (fs != MAP_FAILED) munmap(fs, sizeof block - PG);
        if (f >= 0) close(f);
        unlink(path);
    }

    printf("shmprobe: %s (%d failure%s)\n", failures ? "FAILED" : "ALL PASSED", failures, failures == 1 ? "" : "s");
    fflush(stdout);
    return failures ? 1 : 0;
}
