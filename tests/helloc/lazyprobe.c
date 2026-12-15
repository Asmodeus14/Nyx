// K1: demand-paged anonymous memory.
//
// Found by deps1 on Nyx: mimalloc reserves arenas of 1 GiB / 384 MiB / 128 MiB with mmap and
// every one failed with ENOMEM, because Nyx's anonymous mmap allocated and zeroed every page up
// front and refused anything over 32 MiB. An allocator (mimalloc, LibGC) reserves far more address
// space than it ever touches, so mmap must RESERVE and the first touch must COMMIT.
//
// Also covers a bug found on the way: the mmap placement cursor was per THREAD, copied at thread
// creation, so two threads of one process handed out the same addresses.
//
// Linux-verified on the host first.

#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#ifndef MAP_FIXED_NOREPLACE
#define MAP_FIXED_NOREPLACE 0x100000
#endif

static int failures;
static void check(int ok, const char *what) {
    printf("  %s  %s\n", ok ? "ok  " : "FAIL", what);
    fflush(stdout);
    if (!ok) failures++;
}
static void section(const char *s) { printf("[%s]\n", s); fflush(stdout); }

#define GiB (1024UL * 1024 * 1024)
#define MiB (1024UL * 1024)

static void *anon(size_t len, int prot) {
    return mmap(NULL, len, prot, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
}

static int all_zero(const unsigned char *p, size_t n) {
    for (size_t i = 0; i < n; i++) if (p[i]) return 0;
    return 1;
}

// ---- threads: mmap from several threads at once; the ranges must never overlap ----
#define T_THREADS 4
#define T_MAPS 64
static uintptr_t t_addrs[T_THREADS][T_MAPS];
static void *mapper(void *arg) {
    long t = (long)arg;
    for (int i = 0; i < T_MAPS; i++) {
        unsigned char *p = anon(8192, PROT_READ | PROT_WRITE);
        t_addrs[t][i] = (uintptr_t)p;
        if (p != MAP_FAILED) { p[0] = (unsigned char)t; p[8191] = (unsigned char)i; }
    }
    return NULL;
}

// ---- threads: first touch of the same fresh pages from several threads at once ----
static unsigned char *race_buf;
static volatile int race_go;
static void *toucher(void *arg) {
    long t = (long)arg;
    while (!race_go) {}
    for (int pg = 0; pg < 256; pg++) {
        // Each thread owns one byte per page; all of them land on pages being populated.
        race_buf[pg * 4096 + t] = (unsigned char)(t + 1);
    }
    return NULL;
}

int main(void) {
    printf("lazyprobe: demand-paged anonymous mmap\n");
    fflush(stdout);

    section("reserve more than RAM, commit on touch");
    // 3 GiB in 3 calls: more than the 2 GiB QEMU machine has, so an eager mmap cannot pass this.
    unsigned char *big[3];
    int got = 0;
    for (int i = 0; i < 3; i++) { big[i] = anon(GiB, PROT_READ | PROT_WRITE); got += big[i] != MAP_FAILED; }
    check(got == 3, "three 1 GiB anonymous mmaps succeed (3 GiB reserved)");
    if (got == 3) {
        check(big[0][0] == 0 && big[0][GiB - 1] == 0 && big[2][GiB / 2] == 0, "untouched pages read as zero");
        big[0][0] = 0x11; big[0][GiB - 1] = 0x22; big[1][12345] = 0x33;
        check(big[0][0] == 0x11 && big[0][GiB - 1] == 0x22 && big[1][12345] == 0x33, "first and last page written and read back");
        check(big[0][1] == 0 && big[0][GiB - 2] == 0, "and the rest of those pages is zero");
    }
    for (int i = 0; i < 3; i++) if (big[i] != MAP_FAILED) munmap(big[i], GiB);

    section("syscalls into never-touched memory");
    unsigned char *buf = anon(64 * 1024, PROT_READ | PROT_WRITE);
    int pfd[2];
    pipe(pfd);
    write(pfd[1], "lazy-read", 9);
    check(read(pfd[0], buf + 40000, 9) == 9 && memcmp(buf + 40000, "lazy-read", 9) == 0,
          "read() into an untouched page of a fresh mapping (uaccess path)");
    check(write(pfd[1], buf + 50000, 16) == 16, "write() FROM an untouched page (reads zeros)");
    unsigned char back[16];
    check(read(pfd[0], back, 16) == 16 && all_zero(back, 16), "and the zeros arrive");
    close(pfd[0]); close(pfd[1]);
    int *status = (int *)(anon(4096, PROT_READ | PROT_WRITE));
    pid_t c = fork();
    if (c == 0) _exit(42);
    // wait4 writes the status through a raw kernel pointer, into a page nobody has touched.
    check(waitpid(c, status, 0) == c && WIFEXITED(*status) && WEXITSTATUS(*status) == 42,
          "waitpid writes its status into an untouched page");

    section("PROT_NONE reservations");
    unsigned char *res = anon(64 * MiB, PROT_NONE);
    check(res != MAP_FAILED, "64 MiB PROT_NONE reservation");
    check(mprotect(res + 4 * MiB, MiB, PROT_READ | PROT_WRITE) == 0, "mprotect 1 MiB of it read-write");
    res[4 * MiB] = 7; res[5 * MiB - 1] = 8;
    check(res[4 * MiB] == 7 && res[5 * MiB - 1] == 8 && res[4 * MiB + 1] == 0, "the committed part works and starts zeroed");
    c = fork();
    // 77 only if the child SURVIVES the touch. (A fault-killed process reports status 0 on Nyx and
    // a signal on Linux, so "not 77" is the test that means the same thing on both.)
    if (c == 0) { volatile unsigned char x = res[0]; (void)x; _exit(77); }
    int st = 0;
    waitpid(c, &st, 0);
    check(!(WIFEXITED(st) && WEXITSTATUS(st) == 77), "touching the PROT_NONE part kills the toucher");
    munmap(res, 64 * MiB);

    section("fork keeps reservations");
    unsigned char *f = anon(16 * MiB, PROT_READ | PROT_WRITE);
    f[0] = 0xAA;                        // committed before fork: CoW
    c = fork();
    if (c == 0) {
        int ok = f[0] == 0xAA && f[8 * MiB] == 0; // untouched in the parent: still a zero reservation
        f[8 * MiB] = 0x55; f[0] = 0xBB;           // the child's writes stay the child's
        _exit(ok && f[8 * MiB] == 0x55 ? 0 : 1);
    }
    waitpid(c, &st, 0);
    check(WIFEXITED(st) && WEXITSTATUS(st) == 0, "child sees the parent's committed page and zeros elsewhere");
    check(f[0] == 0xAA && f[8 * MiB] == 0, "and its writes do not reach the parent");
    munmap(f, 16 * MiB);

    section("madvise(DONTNEED) gives pages back");
    unsigned char *m = anon(4 * MiB, PROT_READ | PROT_WRITE);
    memset(m, 0x5A, 4 * MiB);
    check(madvise(m, 4 * MiB, MADV_DONTNEED) == 0, "madvise(DONTNEED) on 4 MiB of committed memory");
    check(all_zero(m, 4 * MiB), "every page reads zero afterwards");
    m[100] = 1;
    check(m[100] == 1, "and is writable again");
    munmap(m, 4 * MiB);

    section("placement: MAP_FIXED, MAP_FIXED_NOREPLACE, hints");
    unsigned char *a = anon(1 * MiB, PROT_READ | PROT_WRITE);
    a[0] = 0x42;
    errno = 0;
    void *nr = mmap(a, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
    check(nr == MAP_FAILED && errno == EEXIST, "MAP_FIXED_NOREPLACE over a live mapping is EEXIST");
    void *h = mmap(a, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    check(h != MAP_FAILED && h != (void *)a && a[0] == 0x42, "a hint at a live mapping is moved, not aliased");
    void *fx = mmap(a, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
    check(fx == (void *)a && a[0] == 0, "MAP_FIXED replaces it with a fresh zero page");
    munmap(a, MiB);
    void *again = mmap(a, 8192, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
    check(again == (void *)a, "after munmap the same range can be claimed with NOREPLACE");
    if (again != MAP_FAILED) munmap(again, 8192);
    if (h != MAP_FAILED) munmap(h, 4096);

    section("threads");
    pthread_t th[T_THREADS];
    for (long t = 0; t < T_THREADS; t++) pthread_create(&th[t], NULL, mapper, (void *)t);
    for (int t = 0; t < T_THREADS; t++) pthread_join(th[t], NULL);
    int overlap = 0, failed = 0, intact = 1;
    for (int t = 0; t < T_THREADS; t++)
        for (int i = 0; i < T_MAPS; i++) {
            uintptr_t p = t_addrs[t][i];
            if ((void *)p == MAP_FAILED) { failed++; continue; }
            unsigned char *q = (unsigned char *)p;
            if (q[0] != (unsigned char)t || q[8191] != (unsigned char)i) intact = 0;
            for (int u = 0; u < T_THREADS; u++)
                for (int j = 0; j < T_MAPS; j++) {
                    if (u == t && j == i) continue;
                    uintptr_t r = t_addrs[u][j];
                    if ((void *)r != MAP_FAILED && p < r + 8192 && r < p + 8192) overlap++;
                }
        }
    check(failed == 0 && overlap == 0, "4 threads x 64 mmaps at once: no two ranges overlap");
    check(intact, "each thread's data is where it left it");

    race_buf = anon(256 * 4096, PROT_READ | PROT_WRITE);
    for (long t = 0; t < T_THREADS; t++) pthread_create(&th[t], NULL, toucher, (void *)t);
    race_go = 1;
    for (int t = 0; t < T_THREADS; t++) pthread_join(th[t], NULL);
    int good = 1;
    for (int pg = 0; pg < 256; pg++)
        for (int t = 0; t < T_THREADS; t++)
            if (race_buf[pg * 4096 + t] != t + 1) good = 0;
    check(good, "4 threads first-touching the same 256 pages: no write lost");

    printf("lazyprobe: %s (%d failure%s)\n", failures ? "FAILED" : "ALL PASSED", failures, failures == 1 ? "" : "s");
    fflush(stdout);
    return failures ? 1 : 0;
}
