// The Ladybird kernel prerequisites left after B1/B2/B4 (task #7).
//
// Each section is something Ladybird or its libc actually reaches:
//   - madvise(MADV_DONTNEED) zeroes private pages (LibGC aborts if madvise fails), but must not
//     touch a fork sibling's copy-on-write copy, and must keep a MAP_SHARED page's contents
//   - readlink("/proc/self/exe") (LibCore::current_executable_path finds helper processes with it),
//     plus real symlinks, EINVAL for a non-link, ENOENT for nothing
//   - sched_getaffinity: musl's sysconf(_SC_NPROCESSORS_ONLN) counts its bits, and falls back to ONE
//   - getcpu, set_robust_list, membarrier(QUERY), getrusage
//   - ppoll / pselect6 time out and see readiness; gettimeofday agrees with time()
//   - the *at family (mkdirat, renameat, renameat2 NOREPLACE, faccessat), statfs/fstatfs,
//     fchmod/utimensat/flock accepted, sendfile with and without an offset
//
// Linux-verified on the host first.

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>
#include <sys/eventfd.h>
#include <sys/file.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/select.h>
#include <sys/sendfile.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#ifndef SYS_membarrier
#define SYS_membarrier 324
#endif
#ifndef SYS_renameat2
#define SYS_renameat2 316
#endif
#ifndef MFD_CLOEXEC
#define MFD_CLOEXEC 1
#endif

static int failures;
#define PG 4096

static void check(int ok, const char *what) {
    printf("  %s  %s\n", ok ? "ok  " : "FAIL", what);
    fflush(stdout);
    if (!ok) failures++;
}

static void section(const char *s) { printf("[%s]\n", s); fflush(stdout); }

static long now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec * 1000L + ts.tv_nsec / 1000000L;
}

static int all_bytes(const unsigned char *p, size_t n, unsigned char v) {
    for (size_t i = 0; i < n; i++) if (p[i] != v) return 0;
    return 1;
}

int main(int argc, char **argv) {
    (void)argc;
    printf("sysprobe: Ladybird kernel prerequisites (madvise, readlink, affinity, ppoll, *at, sendfile)\n");
    const char *dir = access("/mnt/nvme", F_OK) == 0 ? "/mnt/nvme" : "/tmp";
    char path[256], path2[256];

    section("madvise(MADV_DONTNEED) on private memory");
    unsigned char *m = mmap(NULL, 4 * PG, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    check(m != MAP_FAILED, "mmap 4 private pages");
    memset(m, 0xAB, 4 * PG);
    check(madvise(m + PG, 2 * PG, MADV_DONTNEED) == 0, "madvise(DONTNEED) on the middle two pages");
    check(all_bytes(m + PG, 2 * PG, 0), "...they read back as zeros");
    check(all_bytes(m, PG, 0xAB) && all_bytes(m + 3 * PG, PG, 0xAB), "...and the pages either side are untouched");
    m[PG] = 7;
    check(m[PG] == 7, "a discarded page is still writable");
    errno = 0;
    check(madvise(m + 1, PG, MADV_DONTNEED) < 0 && errno == EINVAL, "a misaligned address is EINVAL");
    check(madvise(m, 4 * PG, MADV_WILLNEED) == 0 && m[0] == 0xAB, "a pure hint (WILLNEED) succeeds and changes nothing");

    section("madvise after fork: the sibling's copy-on-write copy survives");
    memset(m, 0xCD, 4 * PG);
    pid_t c = fork();
    if (c == 0) {
        if (madvise(m, 4 * PG, MADV_DONTNEED) != 0) _exit(1);
        if (!all_bytes(m, 4 * PG, 0)) _exit(2);
        m[0] = 1; // and the replacement is writable
        _exit(m[0] == 1 ? 0 : 3);
    }
    int st = 0;
    waitpid(c, &st, 0);
    check(WIFEXITED(st) && WEXITSTATUS(st) == 0, "the child's discard zeroes ITS pages");
    check(all_bytes(m, 4 * PG, 0xCD), "...while the parent still sees its own bytes");
    munmap(m, 4 * PG);

    section("madvise on MAP_SHARED keeps the contents");
    int mfd = (int)syscall(SYS_memfd_create, "sysprobe", MFD_CLOEXEC);
    check(mfd >= 0 && ftruncate(mfd, PG) == 0, "memfd of one page");
    unsigned char *sm = mmap(NULL, PG, PROT_READ | PROT_WRITE, MAP_SHARED, mfd, 0);
    check(sm != MAP_FAILED, "mmap it MAP_SHARED");
    if (sm != MAP_FAILED) {
        memset(sm, 0x5A, PG);
        check(madvise(sm, PG, MADV_DONTNEED) == 0, "madvise(DONTNEED) on it");
        check(all_bytes(sm, PG, 0x5A), "...still reads the memfd's bytes, as on Linux");
        munmap(sm, PG);
    }
    close(mfd);

    section("readlink");
    char buf[512];
    ssize_t n = readlink("/proc/self/exe", buf, sizeof buf - 1);
    if (n > 0) buf[n] = 0;
    check(n > 0 && buf[0] == '/', "readlink(/proc/self/exe) is an absolute path");
    const char *leaf = strrchr(argv[0], '/');
    leaf = leaf ? leaf + 1 : argv[0];
    check(n > 0 && strlen(buf) >= strlen(leaf) && strcmp(buf + strlen(buf) - strlen(leaf), leaf) == 0,
          "...naming this program");
    if (n > 0) printf("        exe = %s\n", buf);
    check(readlink("/proc/self/exe", buf, 3) == 3, "a short buffer truncates silently (no NUL, no error)");
    snprintf(path, sizeof path, "%s/sysprobe.target", dir);
    snprintf(path2, sizeof path2, "%s/sysprobe.link", dir);
    unlink(path); unlink(path2);
    int f = open(path, O_RDWR | O_CREAT | O_TRUNC, 0600);
    check(f >= 0, "create a target file");
    if (f >= 0) close(f);
    errno = 0;
    check(readlink(path, buf, sizeof buf) < 0 && errno == EINVAL, "readlink of a regular file is EINVAL");
    errno = 0;
    check(readlink("/no/such/path", buf, sizeof buf) < 0 && errno == ENOENT, "readlink of nothing is ENOENT");
    if (symlink("sysprobe.target", path2) == 0) {
        n = readlink(path2, buf, sizeof buf - 1);
        if (n > 0) buf[n] = 0;
        // A relative target must be stored as written, not resolved against the cwd (Nyx stored
        // "/sysprobe.target" here until this probe caught it).
        check(n == 15 && strcmp(buf, "sysprobe.target") == 0, "readlink of a symlink returns its target verbatim");
        if (n != 15) printf("        got %zd bytes: \"%s\"\n", n, n > 0 ? buf : "");
        int dfd = open(dir, O_RDONLY | O_DIRECTORY);
        n = readlinkat(dfd, "sysprobe.link", buf, sizeof buf - 1);
        check(n == 15, "readlinkat relative to a directory fd");
        close(dfd);
        unlink(path2);
    } else {
        printf("  skip  symlink() unsupported in %s (errno %d)\n", dir, errno);
    }

    section("CPUs and threads");
    cpu_set_t set;
    CPU_ZERO(&set);
    check(sched_getaffinity(0, sizeof set, &set) == 0, "sched_getaffinity");
    int ncpu = CPU_COUNT(&set);
    long onln = sysconf(_SC_NPROCESSORS_ONLN);
    printf("        affinity has %d CPUs, sysconf says %ld\n", ncpu, onln);
    check(ncpu >= 1 && onln == ncpu, "sysconf(_SC_NPROCESSORS_ONLN) matches the affinity mask");
    check(sched_setaffinity(0, sizeof set, &set) == 0, "sched_setaffinity with that mask is accepted");
    int cpu = sched_getcpu();
    check(cpu >= 0 && CPU_ISSET(cpu, &set), "sched_getcpu names a CPU in the mask");
    long robust[3] = { 0, 0, 0 };
    robust[0] = (long)robust;
    check(syscall(SYS_set_robust_list, robust, 24) == 0, "set_robust_list(24 bytes)");
    errno = 0;
    check(syscall(SYS_set_robust_list, robust, 23) < 0 && errno == EINVAL, "set_robust_list(23) is EINVAL");
    check(syscall(SYS_membarrier, 0, 0, 0) >= 0, "membarrier(QUERY) answers");
    struct rusage ru;
    check(getrusage(RUSAGE_SELF, &ru) == 0, "getrusage(RUSAGE_SELF)");

    section("ppoll, pselect, gettimeofday");
    int p[2];
    check(pipe(p) == 0, "pipe");
    struct pollfd pf = { p[0], POLLIN, 0 };
    struct timespec ts = { 0, 300 * 1000000L };
    long t0 = now_ms();
    int r = ppoll(&pf, 1, &ts, NULL);
    long waited = now_ms() - t0;
    check(r == 0 && waited >= 200 && waited < 5000, "ppoll on an empty pipe times out after ~300 ms");
    if (!(waited >= 200 && waited < 5000)) printf("        waited %ld ms\n", waited);
    sigset_t mask;
    sigemptyset(&mask);
    write(p[1], "x", 1);
    check(ppoll(&pf, 1, &ts, &mask) == 1 && (pf.revents & POLLIN), "ppoll with a sigmask sees a readable pipe");
    char x;
    read(p[0], &x, 1);
    fd_set rs;
    FD_ZERO(&rs); FD_SET(p[0], &rs);
    t0 = now_ms();
    r = pselect(p[0] + 1, &rs, NULL, NULL, &ts, &mask);
    waited = now_ms() - t0;
    check(r == 0 && waited >= 200 && waited < 5000, "pselect on an empty pipe times out after ~300 ms");
    write(p[1], "y", 1);
    FD_ZERO(&rs); FD_SET(p[0], &rs);
    check(pselect(p[0] + 1, &rs, NULL, NULL, &ts, NULL) == 1 && FD_ISSET(p[0], &rs), "pselect sees a readable pipe");
    read(p[0], &x, 1);
    struct timeval tv;
    check(gettimeofday(&tv, NULL) == 0, "gettimeofday");
    long dt = (long)tv.tv_sec - (long)time(NULL);
    check(dt >= -2 && dt <= 2, "...agrees with time() to within 2 s");

    section("the *at family and small file calls");
    int dfd = open(dir, O_RDONLY | O_DIRECTORY);
    check(dfd >= 0, "open the scratch directory");
    unlinkat(dfd, "sysprobe.d", AT_REMOVEDIR);
    check(mkdirat(dfd, "sysprobe.d", 0755) == 0, "mkdirat");
    errno = 0;
    check(mkdirat(dfd, "sysprobe.d", 0755) < 0 && errno == EEXIST, "mkdirat again is EEXIST");
    check(faccessat(dfd, "sysprobe.d", F_OK, 0) == 0, "faccessat finds it");
    errno = 0;
    check(faccessat(dfd, "sysprobe.nothing", F_OK, 0) < 0 && errno == ENOENT, "faccessat of nothing is ENOENT");
    unlinkat(dfd, "sysprobe.d", AT_REMOVEDIR);
    unlinkat(dfd, "sysprobe.moved", 0);
    check(renameat(dfd, "sysprobe.target", dfd, "sysprobe.moved") == 0, "renameat");
    check(faccessat(dfd, "sysprobe.moved", F_OK, 0) == 0 && faccessat(dfd, "sysprobe.target", F_OK, 0) < 0,
          "...the file moved");
    f = openat(dfd, "sysprobe.target", O_RDWR | O_CREAT | O_TRUNC, 0600);
    if (f >= 0) close(f);
    errno = 0;
    check(syscall(SYS_renameat2, dfd, "sysprobe.target", dfd, "sysprobe.moved", 1 /* NOREPLACE */) < 0 && errno == EEXIST,
          "renameat2(RENAME_NOREPLACE) onto an existing name is EEXIST");
    struct statfs sfs;
    check(statfs(dir, &sfs) == 0 && sfs.f_bsize > 0, "statfs");
    printf("        f_type=%#lx bsize=%ld blocks=%ld free=%ld\n", (long)sfs.f_type, (long)sfs.f_bsize,
           (long)sfs.f_blocks, (long)sfs.f_bfree);
    f = openat(dfd, "sysprobe.moved", O_RDWR | O_TRUNC);
    check(f >= 0, "open a file to work on");
    check(fstatfs(f, &sfs) == 0 && sfs.f_bsize > 0, "fstatfs");
    check(fchmod(f, 0644) == 0, "fchmod");
    check(utimensat(dfd, "sysprobe.moved", NULL, 0) == 0, "utimensat");
    check(futimens(f, NULL) == 0, "futimens");
    check(flock(f, LOCK_EX) == 0 && flock(f, LOCK_UN) == 0, "flock(LOCK_EX), flock(LOCK_UN)");

    section("sendfile");
    check(write(f, "hello world", 11) == 11, "write 11 bytes");
    off_t off = 6;
    check(sendfile(p[1], f, &off, 5) == 5, "sendfile 5 bytes from offset 6 into a pipe");
    char got[16] = {0};
    check(read(p[0], got, sizeof got) == 5 && memcmp(got, "world", 5) == 0, "...the pipe holds \"world\"");
    check(off == 11, "...and the offset advanced to 11");
    check(lseek(f, 0, SEEK_CUR) == 11, "...while the fd's own offset is untouched (still at the end of the write)");
    lseek(f, 0, SEEK_SET);
    check(sendfile(p[1], f, NULL, 100) == 11, "sendfile without an offset sends to EOF (11 of 100)");
    memset(got, 0, sizeof got);
    check(read(p[0], got, sizeof got) == 11 && memcmp(got, "hello world", 11) == 0, "...the pipe holds all of it");
    check(lseek(f, 0, SEEK_CUR) == 11, "...and the fd's offset advanced");
    errno = 0;
    check(sendfile(f, p[0], NULL, 1) < 0 && errno == EINVAL, "a pipe as the SOURCE is EINVAL");
    close(f);
    unlinkat(dfd, "sysprobe.moved", 0);
    unlinkat(dfd, "sysprobe.target", 0);
    close(dfd);
    close(p[0]); close(p[1]);

    // K2: found by Ladybird's TestLibCoreStream (EINVAL on a regular file). SQLite's journal and
    // Ladybird's disk cache shrink files this way.
    section("truncate / ftruncate on a regular file");
    char tpath[256];
    snprintf(tpath, sizeof tpath, "%s/sysprobe.trunc", dir);
    unlink(tpath);
    int tf = open(tpath, O_RDWR | O_CREAT | O_TRUNC, 0644);
    check(tf >= 0 && write(tf, "hello world", 11) == 11, "a file with 11 bytes");
    struct stat tst;
    check(ftruncate(tf, 5) == 0 && fstat(tf, &tst) == 0 && tst.st_size == 5, "ftruncate shrinks it to 5");
    char tb[16] = {0};
    check(pread(tf, tb, sizeof tb, 0) == 5 && memcmp(tb, "hello", 5) == 0, "...and the first 5 bytes are intact");
    check(ftruncate(tf, 4096) == 0 && fstat(tf, &tst) == 0 && tst.st_size == 4096, "ftruncate grows it to 4096");
    char zb[64];
    memset(zb, 0x7f, sizeof zb);
    int zero = pread(tf, zb, sizeof zb, 5) == sizeof zb;
    for (size_t i = 0; i < sizeof zb; i++) if (zb[i]) zero = 0;
    check(zero, "...and the grown part reads as zeros");
    close(tf);
    check(truncate(tpath, 0) == 0 && stat(tpath, &tst) == 0 && tst.st_size == 0, "truncate(path, 0) empties it");
    errno = 0;
    check(truncate("/nonexistent-sysprobe-file", 0) < 0 && errno == ENOENT, "truncate on a missing path is ENOENT");
    unlink(tpath);

    // curl's multi handle and Ladybird's event loop wake themselves through one. Missing, every
    // curl transfer on Nyx failed with CURLE_OUT_OF_MEMORY.
    section("eventfd");
    int ev = eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC);
    check(ev >= 0, "eventfd(0, EFD_NONBLOCK|EFD_CLOEXEC)");
    uint64_t v = 0;
    errno = 0;
    check(read(ev, &v, 8) < 0 && errno == EAGAIN, "reading a zero count is EAGAIN");
    struct pollfd epf = { ev, POLLIN, 0 };
    check(poll(&epf, 1, 0) == 0, "poll: not readable at zero");
    v = 3; check(write(ev, &v, 8) == 8, "write 3");
    v = 4; check(write(ev, &v, 8) == 8, "write 4");
    epf.revents = 0;
    check(poll(&epf, 1, 0) == 1 && (epf.revents & POLLIN), "poll: readable now");
    v = 0;
    check(read(ev, &v, 8) == 8 && v == 7, "one read takes the whole count (7)");
    errno = 0;
    check(read(ev, &v, 4) < 0 && errno == EINVAL, "a read shorter than 8 bytes is EINVAL");
    close(ev);
    int sem = eventfd(2, EFD_SEMAPHORE | EFD_NONBLOCK);
    uint64_t a1 = 0, a2 = 0, a3 = 0;
    read(sem, &a1, 8); read(sem, &a2, 8);
    errno = 0;
    int r3 = (int)read(sem, &a3, 8);
    check(a1 == 1 && a2 == 1 && r3 < 0 && errno == EAGAIN, "EFD_SEMAPHORE: initval 2 reads as 1, 1, then EAGAIN");
    close(sem);

    if (failures) printf("sysprobe: %d FAILURE(S)\n", failures);
    else printf("sysprobe: ALL PASSED (0 failures)\n");
    return failures ? 1 : 0;
}
