// Ladybird prerequisites, batch 1: the small syscalls Ladybird's process model leans on.
//
// From the B5 audit (docs/roadmap/ladybird-B5-audit.md). Each check names ONE kernel behaviour, so
// a failure points at an arm, not at a 500k-line browser:
//
//   - SOCK_CLOEXEC on socket(): used to be mis-parsed so SOCK_STREAM|SOCK_CLOEXEC made a UDP socket
//   - close-on-exec bookkeeping: F_GETFD/F_SETFD, pipe2, socketpair, dup2, dup3, F_DUPFD_CLOEXEC
//   - getppid and prctl(PR_SET_PDEATHSIG): how LibCore::Process spawns every helper process
//   - PR_SET_PDEATHSIG actually DELIVERS when the parent exits (an effect, not a return code)
//   - identity, uname, rlimits, sysinfo, clock_getres, umask, fsync
//
// Runs on the WSL host first: every expectation here is Linux behaviour, so the host run proves
// the probe before it is used to judge Nyx. Discipline from smoke.c / eventloop.cpp: announce
// before running, flush every line, check effects, and nothing blocks without a bound.

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <sys/sysinfo.h>
#include <sys/utsname.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int failures;

static void check(int ok, const char *what) {
    printf("  %s  %s\n", ok ? "ok  " : "FAIL", what);
    fflush(stdout);
    if (!ok) failures++;
}

static void section(const char *name) {
    printf("[%s]\n", name);
    fflush(stdout);
}

static int cloexec(int fd) {
    int f = fcntl(fd, F_GETFD);
    return f >= 0 && (f & FD_CLOEXEC);
}

static void sleep_ms(long ms) {
    struct timespec ts = { ms / 1000, (ms % 1000) * 1000000L };
    nanosleep(&ts, NULL);
}

// The grandchild's SIGUSR1 handler: tell the top-level process the death signal arrived.
static int report_fd = -1;
static void on_usr1(int sig) {
    (void)sig;
    char k = 'K';
    if (write(report_fd, &k, 1) < 0) { /* nothing useful to do in a handler */ }
    _exit(0);
}

int main(void) {
    printf("ladyprep: Ladybird prerequisites, batch 1\n");
    fflush(stdout);

    section("sockets");
    {
        int s = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0);
        check(s >= 0, "socket(AF_INET, SOCK_STREAM|SOCK_CLOEXEC) succeeds");
        check(s >= 0 && cloexec(s), "...and carries FD_CLOEXEC");
        if (s >= 0) close(s);

        int u = socket(AF_INET, SOCK_DGRAM, 0);
        check(u >= 0 && !cloexec(u), "socket(AF_INET, SOCK_DGRAM) succeeds without FD_CLOEXEC");
        if (u >= 0) close(u);

        errno = 0;
        int r = socket(AF_INET, SOCK_RAW, 0);
        check(r < 0, "socket(AF_INET, SOCK_RAW) is refused (no raw sockets), not guessed");
        if (r >= 0) close(r);
    }

    section("close-on-exec");
    {
        int p[2];
        check(pipe2(p, O_CLOEXEC) == 0 && cloexec(p[0]) && cloexec(p[1]), "pipe2(O_CLOEXEC) marks both ends");
        close(p[0]); close(p[1]);
        check(pipe(p) == 0 && !cloexec(p[0]) && !cloexec(p[1]), "pipe() marks neither end");

        check(fcntl(p[0], F_SETFD, FD_CLOEXEC) == 0 && cloexec(p[0]), "F_SETFD sets it");
        check(fcntl(p[0], F_SETFD, 0) == 0 && !cloexec(p[0]), "F_SETFD clears it");

        int d = fcntl(p[0], F_DUPFD_CLOEXEC, 50);
        check(d >= 50 && cloexec(d), "F_DUPFD_CLOEXEC returns a flagged fd at or above the floor");

        fcntl(p[1], F_SETFD, FD_CLOEXEC);
        check(dup2(p[1], d) == d && !cloexec(d), "dup2 onto a flagged slot leaves the new fd unflagged");
        check(dup2(p[1], p[1]) == p[1] && cloexec(p[1]), "dup2(fd, fd) is a no-op and keeps the flag");

        check(dup3(p[0], d, O_CLOEXEC) == d && cloexec(d), "dup3(O_CLOEXEC) flags the target");
        errno = 0;
        check(dup3(p[0], p[0], 0) < 0 && errno == EINVAL, "dup3(fd, fd) is EINVAL");
        close(d);

        // Flag a descriptor, close it, and let the next allocation take the same slot. No fd 0
        // assumption: a program exec'd from Nyx's Terminal has no stdin.
        fcntl(p[0], F_SETFD, FD_CLOEXEC);
        int slot = p[0];
        close(p[0]); close(p[1]);
        int q[2];
        int got = pipe(q) == 0;
        check(got && q[0] == slot && !cloexec(q[0]), "a slot reused after close() starts unflagged");
        if (got) { close(q[0]); close(q[1]); }

        int sv[2];
        check(socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, sv) == 0 && cloexec(sv[0]) && cloexec(sv[1]),
              "socketpair(SOCK_STREAM|SOCK_CLOEXEC) marks both ends");
        close(sv[0]); close(sv[1]);
        check(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0 && !cloexec(sv[0]), "socketpair without it marks neither");
        close(sv[0]); close(sv[1]);
    }

    section("process: getppid / prctl");
    {
        pid_t me = getpid();
        int st[2];
        if (pipe(st) != 0) { check(0, "pipe for the child's report"); }
        pid_t c = fork();
        if (c == 0) {
            // Exactly LibCore::Process's sequence: prctl, then confirm the parent is the one we expect.
            char ok = (prctl(PR_SET_PDEATHSIG, SIGKILL) == 0 && getppid() == me) ? 'Y' : 'N';
            if (write(st[1], &ok, 1) < 0) _exit(2);
            _exit(0);
        }
        char got = 0;
        for (int i = 0; i < 50 && got == 0; i++) {
            struct timespec ts = { 0, 20000000 };
            if (read(st[0], &got, 1) != 1) { got = 0; nanosleep(&ts, NULL); }
        }
        int status = 0;
        for (int i = 0; i < 100 && waitpid(c, &status, WNOHANG) == 0; i++) sleep_ms(10);
        check(got == 'Y', "child: prctl(PR_SET_PDEATHSIG) ok and getppid() == parent's getpid()");
        close(st[0]); close(st[1]);

        int sig = -1;
        check(prctl(PR_SET_PDEATHSIG, SIGTERM) == 0 && prctl(PR_GET_PDEATHSIG, &sig) == 0 && sig == SIGTERM,
              "PR_GET_PDEATHSIG reads back what PR_SET_PDEATHSIG stored");
        prctl(PR_SET_PDEATHSIG, 0);

        char name[16] = { 0 };
        check(prctl(PR_SET_NAME, "WebContent") == 0 && prctl(PR_GET_NAME, name) == 0 && strcmp(name, "WebContent") == 0,
              "PR_SET_NAME / PR_GET_NAME round-trip");
        errno = 0;
        check(prctl(9999, 0, 0, 0, 0) < 0 && errno == EINVAL, "an unknown prctl option is EINVAL, not faked");
    }

    section("process: PR_SET_PDEATHSIG delivers");
    {
        // top -> A -> B. B asks for SIGUSR1 on parent death, A exits, B's handler reports to top.
        int rep[2];
        if (pipe(rep) != 0) { check(0, "report pipe"); }
        pid_t a = fork();
        if (a == 0) {
            int ready[2];
            if (pipe(ready) != 0) _exit(3);
            pid_t b = fork();
            if (b == 0) {
                report_fd = rep[1];
                signal(SIGUSR1, on_usr1);
                pid_t parent = getppid();
                if (prctl(PR_SET_PDEATHSIG, SIGUSR1) != 0) _exit(4);
                char r = 'R';
                if (write(ready[1], &r, 1) < 0) _exit(5);
                (void)parent;
                // Bounded: three seconds of short sleeps. The signal is delivered on a syscall
                // return, so short sleeps keep the delay small.
                for (int i = 0; i < 150; i++) sleep_ms(20);
                _exit(6); // the signal never came
            }
            char r = 0;
            for (int i = 0; i < 100 && r == 0; i++) { if (read(ready[0], &r, 1) != 1) { r = 0; sleep_ms(10); } }
            _exit(0); // A dies; B should now get SIGUSR1
        }
        int status = 0;
        for (int i = 0; i < 200 && waitpid(a, &status, WNOHANG) == 0; i++) sleep_ms(10);
        close(rep[1]);
        fcntl(rep[0], F_SETFL, O_NONBLOCK);
        char k = 0;
        for (int i = 0; i < 200 && k == 0; i++) { if (read(rep[0], &k, 1) != 1) { k = 0; sleep_ms(20); } }
        check(k == 'K', "the grandchild received its parent-death signal after the parent exited");
        close(rep[0]);
    }

    section("identity / system");
    {
        uid_t r, e, s;
        check(getuid() == geteuid() && getgid() == getegid(), "getuid/geteuid and getgid/getegid agree");
        check(getresuid(&r, &e, &s) == 0 && r == getuid() && e == geteuid(), "getresuid matches getuid/geteuid");

        struct utsname u;
        check(uname(&u) == 0 && u.sysname[0] && u.machine[0], "uname() fills sysname and machine");
        printf("        sysname=%s release=%s machine=%s\n", u.sysname, u.release, u.machine);

        struct rlimit rl;
        check(getrlimit(RLIMIT_NOFILE, &rl) == 0 && rl.rlim_cur > 0 && rl.rlim_cur <= rl.rlim_max,
              "getrlimit(RLIMIT_NOFILE) reports a sane soft <= hard pair");
        printf("        RLIMIT_NOFILE=%llu/%llu\n", (unsigned long long)rl.rlim_cur, (unsigned long long)rl.rlim_max);
        struct rlimit same = rl;
        check(setrlimit(RLIMIT_NOFILE, &same) == 0, "setrlimit to the current values succeeds");
        if (rl.rlim_max != RLIM_INFINITY) {
            struct rlimit more = { rl.rlim_max + 1, rl.rlim_max + 1 };
            errno = 0;
            check(setrlimit(RLIMIT_NOFILE, &more) < 0 && errno == EPERM, "raising past the hard limit is EPERM");
        }

        struct sysinfo si;
        check(sysinfo(&si) == 0 && si.totalram > 0 && si.freeram <= si.totalram && si.procs > 0,
              "sysinfo() reports real memory (free <= total) and a process count");
        printf("        totalram=%llu MiB freeram=%llu MiB procs=%u\n",
               (unsigned long long)si.totalram * si.mem_unit / 1048576,
               (unsigned long long)si.freeram * si.mem_unit / 1048576, si.procs);

        struct timespec res;
        check(clock_getres(CLOCK_MONOTONIC, &res) == 0 && (res.tv_sec > 0 || res.tv_nsec > 0),
              "clock_getres(CLOCK_MONOTONIC) is non-zero");

        mode_t old = umask(077);
        check(umask(old) == 077, "umask returns the previous mask");

        int fd = open("/tmp", O_RDONLY | O_DIRECTORY);
        check(fd < 0 || fsync(fd) == 0 || errno == EINVAL, "fsync on an open fd does not fail with EBADF");
        if (fd >= 0) close(fd);
        errno = 0;
        check(fsync(200) < 0 && errno == EBADF, "fsync on a closed fd is EBADF");
    }

    printf("ladyprep: %s (%d failure%s)\n", failures ? "FAILED" : "ALL PASSED", failures, failures == 1 ? "" : "s");
    fflush(stdout);
    return failures ? 1 : 0;
}
