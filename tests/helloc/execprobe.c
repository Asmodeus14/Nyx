// POSIX execve(path, argv, envp): the thing Ladybird starts every helper process with.
//
// Exactly LibCore::Process's handoff, in miniature: the parent makes descriptors, forks, and the
// child execs THIS SAME BINARY with a full argv and its own environment, the way Ladybird passes
// SOCKET_TAKEOVER=<name>:<fd> through the environment. The exec'd copy then checks:
//
//   - argc/argv arrived intact (more than the native exec's [path, one-arg] could ever carry)
//   - the environment is EXACTLY the one passed, not the kernel's default
//   - a plain descriptor survived exec, and a close-on-exec one did not
//
// and writes its verdict into the surviving descriptor, which the parent reads. Effects, not
// return codes. Bounded waits only, as in smoke.c / ladyprep.c.
//
// Runs on the Linux host first (identical expectations), then on Nyx.

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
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

// The exec'd side. argv: <self> --child <keep_fd> <cloexec_fd> "two words" ""
static int child_main(int argc, char **argv) {
    int keep = atoi(argv[2]);
    int gone = atoi(argv[3]);
    char verdict[256];
    int n = 0;
#define NOTE(cond, tag) do { if (!(cond)) n += snprintf(verdict + n, sizeof verdict - n, "%s ", tag); } while (0)
    NOTE(argc == 6, "argc");
    NOTE(argc > 4 && strcmp(argv[4], "two words") == 0, "argv-space");
    NOTE(argc > 5 && argv[5][0] == 0, "argv-empty");
    NOTE(argv[argc] == NULL, "argv-null");
    const char *take = getenv("SOCKET_TAKEOVER");
    NOTE(take && strcmp(take, "WebContent:7") == 0, "env-takeover");
    const char *lady = getenv("LADY");
    NOTE(lady && strcmp(lady, "1") == 0, "env-lady");
    NOTE(getenv("HOME") == NULL, "env-replaced"); // the kernel default must NOT leak in
    NOTE(fcntl(keep, F_GETFD) >= 0, "keep-fd-survived");
    errno = 0;
    NOTE(fcntl(gone, F_GETFD) < 0 && errno == EBADF, "cloexec-fd-closed");
#undef NOTE
    const char *msg = n == 0 ? "PASS" : verdict;
    if (write(keep, msg, strlen(msg)) < 0) return 3;
    return 0;
}

int main(int argc, char **argv) {
    if (argc >= 4 && strcmp(argv[1], "--child") == 0) return child_main(argc, argv);

    printf("execprobe: POSIX execve(path, argv, envp)\n");
    fflush(stdout);

    printf("[errors]\n");
    {
        char *av[] = { "x", NULL };
        char *ev[] = { NULL };
        errno = 0;
        check(execve("/no/such/program", av, ev) < 0 && errno == ENOENT, "a missing program is ENOENT");
        errno = 0;
        check(execve(argv[0], (char **)1, ev) < 0 && errno == EFAULT, "a bad argv pointer is EFAULT, not a crash");
    }

    printf("[handoff: fork + execve self with argv and envp]\n");
    fflush(stdout);
    {
        int report[2], doomed[2];
        if (pipe(report) != 0 || pipe2(doomed, O_CLOEXEC) != 0) {
            check(0, "pipes");
            return 1;
        }
        char keep_s[16], gone_s[16];
        snprintf(keep_s, sizeof keep_s, "%d", report[1]);
        snprintf(gone_s, sizeof gone_s, "%d", doomed[1]);

        pid_t c = fork();
        if (c == 0) {
            close(report[0]);
            char *av[] = { argv[0], "--child", keep_s, gone_s, "two words", "", NULL };
            char *ev[] = { "LADY=1", "SOCKET_TAKEOVER=WebContent:7", NULL };
            execve(argv[0], av, ev);
            _exit(127); // exec itself failed
        }
        close(report[1]);
        close(doomed[1]);
        fcntl(report[0], F_SETFL, O_NONBLOCK);

        char buf[256] = { 0 };
        int got = 0;
        for (int i = 0; i < 300 && got <= 0; i++) {
            got = (int)read(report[0], buf, sizeof buf - 1);
            if (got <= 0) sleep_ms(20);
        }
        int status = 0;
        for (int i = 0; i < 200 && waitpid(c, &status, WNOHANG) == 0; i++) sleep_ms(10);

        if (got <= 0) {
            check(0, "the exec'd child reported back (no report: exec failed or it crashed)");
        } else {
            buf[got] = 0;
            int pass = strcmp(buf, "PASS") == 0;
            check(pass, "the exec'd child saw its argv, its own environment, and the right descriptors");
            if (!pass) printf("        child's failing checks: %s\n", buf);
        }
        close(report[0]);
        close(doomed[0]);
    }

    printf("execprobe: %s (%d failure%s)\n", failures ? "FAILED" : "ALL PASSED", failures, failures == 1 ? "" : "s");
    fflush(stdout);
    return failures ? 1 : 0;
}
