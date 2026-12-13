// B4: thread groups. A process is a GROUP of threads: one pid for all of them, its own tid for
// each, and an exit that ends the group as a whole.
//
// Ladybird's processes are all multithreaded from their first IPC connection (an "IPC IO" thread
// per connection, LibGC's decommit worker), so each of these is something it relies on:
//
//   - getpid is the same in every thread, gettid differs, getppid is the process's parent
//   - exit() from ANY thread ends the whole process, with that status (musl: exit_group)
//   - the main thread leaving with pthread_exit does NOT end the process; it ends when the last
//     thread does, and only then can the parent reap it. (Nyx used to make the process vanish,
//     which left the parent's wait4 hanging: the intermittent B14 selftest failure.)
//   - kill() on a multithreaded process takes the whole process down
//
// Linux-verified on the host first. Every wait is bounded; results are checked by effect.

#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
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

static long tid(void) { return syscall(SYS_gettid); }

// Wait up to `ms` for the child; returns its exit status, -2 on timeout, -3 if it was signalled
// (Linux reports a signal death that way; Nyx reports 128+signal as an exit status).
static int reap(pid_t c, int ms) {
    for (int i = 0; i < ms / 10; i++) {
        int st = 0;
        pid_t r = waitpid(c, &st, WNOHANG);
        if (r == c) {
            if (WIFEXITED(st)) return WEXITSTATUS(st);
            if (WIFSIGNALED(st)) return -3;
            return -4;
        }
        sleep_ms(10);
    }
    return -2;
}

struct ids { long pid, tid, ppid; };

static void *report_ids(void *arg) {
    struct ids *out = arg;
    out->pid = getpid();
    out->tid = tid();
    out->ppid = getppid();
    return NULL;
}

static void *exit_whole_process(void *arg) {
    (void)arg;
    sleep_ms(50);
    exit(42); // musl: exit_group. Must end the main thread too.
}

static void *outlive_main(void *arg) {
    (void)arg;
    sleep_ms(300);
    exit(7);
}

static void *idle_forever(void *arg) {
    (void)arg;
    for (int i = 0; i < 300; i++) sleep_ms(20); // 6 s, bounded
    return NULL;
}

// B4: workers stuck in ways that never return to the kernel on their own.
static volatile unsigned long spin_counter;
static void *spin_user(void *arg) {       // pure user-mode loop: no syscalls, ever
    (void)arg;
    for (;;) spin_counter++;
    return NULL;
}
static void *sleep_long(void *arg) {      // one 60-second sleep
    (void)arg;
    struct timespec ts = { 60, 0 };
    nanosleep(&ts, NULL);
    return NULL;
}
static pthread_mutex_t never_mu = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t never_cv = PTHREAD_COND_INITIALIZER;
static void *wait_forever(void *arg) {    // a futex wait nobody will ever signal
    (void)arg;
    pthread_mutex_lock(&never_mu);
    for (;;) pthread_cond_wait(&never_cv, &never_mu);
    return NULL;
}

// Fork a child whose worker runs `fn`, whose main thread then calls exit(code). The worker must die
// with it, promptly: the process is only reapable once every thread is gone.
static void exit_with_stuck_worker(void *(*fn)(void *), int code, const char *what) {
    pid_t c = fork();
    if (c == 0) {
        pthread_t th;
        pthread_create(&th, NULL, fn, NULL);
        sleep_ms(100);   // let the worker get stuck
        exit(code);      // musl: exit_group
    }
    int got = reap(c, 3000);
    check(got == code, what);
    if (got != code) printf("        got %d (-2 = the worker outlived exit_group)\n", got);
}

int main(void) {
    printf("threadgrp: thread groups (getpid/gettid, exit_group, main-thread exit, kill)\n");
    fflush(stdout);

    printf("[ids]\n");
    {
        struct ids t = { 0 };
        pthread_t th;
        check(pthread_create(&th, NULL, report_ids, &t) == 0 && pthread_join(th, NULL) == 0, "pthread_create + join");
        check(tid() == getpid(), "the main thread's tid is the process id");
        check(t.pid == getpid(), "getpid is the same in another thread");
        check(t.tid != t.pid && t.tid > 0, "another thread has its own tid");
        check(t.ppid == getppid(), "getppid is the same in another thread");
    }

    printf("[exit() from a worker ends the whole process]\n");
    {
        pid_t c = fork();
        if (c == 0) {
            pthread_t th;
            pthread_create(&th, NULL, exit_whole_process, NULL);
            for (int i = 0; i < 300; i++) sleep_ms(20); // the main thread must be killed in here
            _exit(99);                                  // reached only if it was not
        }
        int code = reap(c, 4000);
        check(code == 42, "the parent sees the worker's exit(42); the sleeping main thread went with it");
        if (code != 42) printf("        got %d (99 = main thread survived, -2 = never exited)\n", code);
    }

    printf("[the main thread leaves first: the process lives until the last thread]\n");
    {
        pid_t c = fork();
        if (c == 0) {
            pthread_t th;
            pthread_create(&th, NULL, outlive_main, NULL);
            pthread_exit(NULL); // the worker keeps running, and will exit(7)
        }
        sleep_ms(120);
        int st = 0;
        pid_t early = waitpid(c, &st, WNOHANG);
        check(early == 0, "while the worker runs the process is not finished (not reapable)");
        if (early != 0) printf("        early waitpid returned %d errno %d status %#x\n", (int)early, errno, st);
        int code = reap(c, 4000);
        check(code == 7, "when the worker exits, the parent reaps the process with its status");
        if (code != 7) printf("        got %d (-2 = never reapable: the old B14 hang)\n", code);
    }

    printf("[kill() on a multithreaded process]\n");
    {
        pid_t c = fork();
        if (c == 0) {
            pthread_t a, b;
            pthread_create(&a, NULL, idle_forever, NULL);
            pthread_create(&b, NULL, idle_forever, NULL);
            for (int i = 0; i < 300; i++) sleep_ms(20);
            _exit(99);
        }
        sleep_ms(150);
        check(kill(c, SIGTERM) == 0, "kill(pid, SIGTERM) finds the process");
        int code = reap(c, 4000);
        check(code != -2 && code != 99, "and the whole process dies (all three threads)");
        if (code == -2 || code == 99) printf("        got %d\n", code);
        errno = 0;
        check(kill(c, 0) < 0 && errno == ESRCH, "once reaped, it is gone");
    }

    printf("[exit_group ends threads that are stuck, promptly]\n");
    fflush(stdout);
    exit_with_stuck_worker(spin_user, 21, "a worker spinning in user code (no syscalls) dies within 3 s");
    exit_with_stuck_worker(sleep_long, 22, "a worker in a 60 s nanosleep dies within 3 s");
    exit_with_stuck_worker(wait_forever, 23, "a worker in pthread_cond_wait (futex) dies within 3 s");

    printf("[kill(SIGKILL) reaches a thread spinning in user code]\n");
    fflush(stdout);
    {
        pid_t c = fork();
        if (c == 0) {
            pthread_t th;
            pthread_create(&th, NULL, spin_user, NULL);
            spin_user(NULL);   // the main thread spins too
        }
        sleep_ms(150);
        check(kill(c, SIGKILL) == 0, "kill(pid, SIGKILL)");
        int code = reap(c, 3000);
        check(code == -3 || code == 137, "both spinning threads die within 3 s (signalled / 128+9)");
        if (code != -3 && code != 137) printf("        got %d\n", code);
    }

    printf("threadgrp: %s (%d failure%s)\n", failures ? "FAILED" : "ALL PASSED", failures, failures == 1 ? "" : "s");
    fflush(stdout);
    return failures ? 1 : 0;
}
