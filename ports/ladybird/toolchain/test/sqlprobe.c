// sqlprobe -- why does SQLite say "disk I/O error" on Nyx?
//
// Ladybird keeps cookies/history in SQLite (LibDatabase, journal_mode=WAL, synchronous=NORMAL)
// and on Nyx every open failed with SQLITE_IOERR, so the front-end runs with
// --disable-sql-database. This probe replays Ladybird's open sequence on each filesystem and in
// each journal mode, and installs SQLITE_CONFIG_LOG so os_unix.c names the exact libc call and
// errno that failed ("os_unix.c:NNNN: (errno) fcntl(path) - ...").
//
// Also: raw file I/O as SQLite uses it ("rawio"), and fcntl record locks between two processes
// ("locks").
//
// ★ WAL is EXPECTED to be refused: its `-shm` index is a writable MAP_SHARED file mapping, which
// Nyx does not provide (no page cache to write it back through). That case reports "unsupported"
// and does not count as a failure; Ladybird on Nyx uses the rollback journal (ports/ladybird
// patch 0004).
//
// Output: one "sqlprobe: ... ok|FAIL|unsupported" line per case, then "ALL PASSED" or "FAILED".
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
#include <signal.h>
#include <time.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <sqlite3.h>

static int saw_shmmap; // SQLITE_IOERR_SHMMAP was logged: the -shm mapping was refused

static void log_cb(void *arg, int code, const char *msg)
{
    (void)arg;
    if (code == SQLITE_IOERR_SHMMAP) saw_shmmap = 1;
    printf("sqlprobe:   log code=%d (ext %d) %s\n", code & 0xff, code, msg);
}

static int step_sql(sqlite3 *db, const char *sql, const char *what)
{
    char *err = NULL;
    int rc = sqlite3_exec(db, sql, NULL, NULL, &err);
    if (rc != SQLITE_OK) {
        printf("sqlprobe:   %s -> rc=%d ext=%d sys_errno=%d (%s)\n", what, rc,
               sqlite3_extended_errcode(db), sqlite3_system_errno(db), err ? err : "?");
        sqlite3_free(err);
    }
    return rc;
}

static int run_case(const char *dir, const char *mode)
{
    char path[256], aux[300];
    snprintf(path, sizeof path, "%s/sqlprobe-%s.db", dir, mode);
    const char *sfx[] = { "", "-journal", "-wal", "-shm" };
    for (unsigned i = 0; i < 4; i++) {
        snprintf(aux, sizeof aux, "%s%s", path, sfx[i]);
        unlink(aux);
    }
    mkdir(dir, 0755);
    saw_shmmap = 0;

    printf("sqlprobe: --- %s mode=%s\n", path, mode);
    sqlite3 *db = NULL;
    int rc = sqlite3_open(path, &db);
    if (rc != SQLITE_OK) {
        printf("sqlprobe:   open -> rc=%d sys_errno=%d (%s)\n", rc, db ? sqlite3_system_errno(db) : 0,
               db ? sqlite3_errmsg(db) : "?");
        printf("sqlprobe: %s %s FAIL\n", dir, mode);
        sqlite3_close(db);
        return 1;
    }

    char pragma[64];
    snprintf(pragma, sizeof pragma, "PRAGMA journal_mode=%s;", mode);
    int bad = 0;
    bad |= step_sql(db, pragma, "journal_mode") != SQLITE_OK;
    bad |= step_sql(db, "PRAGMA synchronous=NORMAL;", "synchronous") != SQLITE_OK;
    bad |= step_sql(db, "PRAGMA foreign_keys=ON;", "foreign_keys") != SQLITE_OK;
    bad |= step_sql(db, "CREATE TABLE IF NOT EXISTS t(k INTEGER PRIMARY KEY, v TEXT);", "create") != SQLITE_OK;
    bad |= step_sql(db, "INSERT INTO t(v) VALUES('one'),('two'),('three');", "insert") != SQLITE_OK;
    bad |= step_sql(db, "BEGIN; UPDATE t SET v='uno' WHERE k=1; COMMIT;", "txn") != SQLITE_OK;

    int rows = -1;
    sqlite3_stmt *st = NULL;
    if (sqlite3_prepare_v2(db, "SELECT count(*) FROM t;", -1, &st, NULL) == SQLITE_OK
        && sqlite3_step(st) == SQLITE_ROW)
        rows = sqlite3_column_int(st, 0);
    sqlite3_finalize(st);
    if (rows != 3) {
        printf("sqlprobe:   select count -> %d (want 3)\n", rows);
        bad = 1;
    }
    rc = sqlite3_close(db);
    if (rc != SQLITE_OK) {
        printf("sqlprobe:   close -> rc=%d\n", rc);
        bad = 1;
    }

    // Reopen: the data must have reached the file, not just the page cache of one connection.
    if (!bad) {
        db = NULL;
        rows = -1;
        if (sqlite3_open(path, &db) == SQLITE_OK
            && sqlite3_prepare_v2(db, "SELECT v FROM t WHERE k=1;", -1, &st, NULL) == SQLITE_OK
            && sqlite3_step(st) == SQLITE_ROW) {
            const char *v = (const char *)sqlite3_column_text(st, 0);
            rows = v && strcmp(v, "uno") == 0;
        }
        sqlite3_finalize(st);
        sqlite3_close(db);
        if (rows != 1) {
            printf("sqlprobe:   reopen read-back failed\n");
            bad = 1;
        }
    }
    if (bad && saw_shmmap && strcmp(mode, "WAL") == 0) {
        printf("sqlprobe: %s %s unsupported (no writable MAP_SHARED file mappings)\n", dir, mode);
        return 0;
    }
    printf("sqlprobe: %s %s %s\n", dir, mode, bad ? "FAIL" : "ok");
    return bad;
}

// SQLite's file I/O without SQLite: page-sized pwrites at increasing offsets, fstat for the size,
// pread back, then the same through a fresh descriptor. A failure names the primitive directly.
static int rawio(const char *dir)
{
    char path[256];
    snprintf(path, sizeof path, "%s/rawio.bin", dir);
    unlink(path);
    mkdir(dir, 0755);
    int bad = 0;
    unsigned char page[4096], back[4096];
    int fd = open(path, O_RDWR | O_CREAT | O_CLOEXEC, 0644);
    if (fd < 0) { printf("sqlprobe:   rawio open errno=%d\n", errno); return 1; }
    for (int p = 0; p < 3; p++) {
        memset(page, 'A' + p, sizeof page);
        ssize_t w = pwrite(fd, page, sizeof page, (off_t)p * 4096);
        if (w != 4096) { printf("sqlprobe:   rawio pwrite page %d -> %zd errno=%d\n", p, w, errno); bad = 1; }
        struct stat st;
        if (fstat(fd, &st) != 0 || st.st_size != (off_t)(p + 1) * 4096) {
            printf("sqlprobe:   rawio fstat after page %d -> size %lld (want %d)\n", p, (long long)st.st_size, (p + 1) * 4096);
            bad = 1;
        }
    }
    // Rewrite the middle of page 0 (SQLite updates the header in place).
    memset(page, 'Z', 100);
    if (pwrite(fd, page, 100, 24) != 100) { printf("sqlprobe:   rawio header pwrite errno=%d\n", errno); bad = 1; }
    if (fsync(fd) != 0) { printf("sqlprobe:   rawio fsync errno=%d\n", errno); bad = 1; }
    for (int pass = 0; pass < 2; pass++) {
        // O_CREAT on an existing file must not truncate it (SQLite reopens exactly this way).
        if (pass == 1) { close(fd); fd = open(path, O_RDWR | O_CREAT | O_CLOEXEC, 0644); }
        for (int p = 0; p < 3; p++) {
            ssize_t r = pread(fd, back, sizeof back, (off_t)p * 4096);
            int ok = r == 4096 && back[0] == (p ? 'A' + p : 'A') && back[4095] == 'A' + p && (p || back[24] == 'Z');
            if (!ok) {
                printf("sqlprobe:   rawio %s pread page %d -> %zd first=%02x b24=%02x last=%02x\n",
                       pass ? "reopened" : "same-fd", p, r, back[0], back[24], back[4095]);
                bad = 1;
            }
        }
    }
    // Past EOF: a read returns 0, and a write leaves a zero-filled gap and lands AT its offset
    // (SQLite's journal writes its first record at sector 512 after a 28-byte header). lwext4's
    // seek refuses past-EOF offsets, which once made this write clobber offset 0.
    ssize_t r = pread(fd, back, 16, 5 * 4096);
    if (r != 0) { printf("sqlprobe:   rawio pread past EOF -> %zd (want 0)\n", r); bad = 1; }
    memset(page, 'G', 512);
    if (pwrite(fd, page, 512, 5 * 4096) != 512) { printf("sqlprobe:   rawio gap pwrite errno=%d\n", errno); bad = 1; }
    if (pread(fd, back, 16, 0) != 16 || back[0] != 'A') {
        printf("sqlprobe:   rawio gap write clobbered offset 0 (first=%02x)\n", back[0]);
        bad = 1;
    }
    if (pread(fd, back, 4096, 4 * 4096) != 4096 || back[0] != 0 || back[4095] != 0) {
        printf("sqlprobe:   rawio gap not zero-filled\n");
        bad = 1;
    }
    if (pread(fd, back, 512, 5 * 4096) != 512 || back[0] != 'G' || back[511] != 'G') {
        printf("sqlprobe:   rawio gap write not at its offset\n");
        bad = 1;
    }
    struct stat st;
    stat(path, &st);
    if (st.st_size != 5 * 4096 + 512) { printf("sqlprobe:   rawio size %lld (want %d)\n", (long long)st.st_size, 5 * 4096 + 512); bad = 1; }
    printf("sqlprobe: rawio %s size=%lld %s\n", dir, (long long)st.st_size, bad ? "FAIL" : "ok");
    close(fd);
    return bad;
}

static int setlk(int fd, int cmd, short type, off_t start, off_t len, struct flock *out)
{
    struct flock fl = { .l_type = type, .l_whence = SEEK_SET, .l_start = start, .l_len = len };
    int r = fcntl(fd, cmd, &fl);
    if (out) *out = fl;
    return r;
}

// fcntl record locks between two processes: a lock held by one blocks the other (EAGAIN/EACCES),
// F_GETLK names the holder, disjoint ranges coexist, F_SETLKW waits for a release, and a holder's
// exit drops its locks.
static int locks(const char *dir)
{
    char path[256];
    snprintf(path, sizeof path, "%s/locks.bin", dir);
    mkdir(dir, 0755);
    int fd = open(path, O_RDWR | O_CREAT | O_CLOEXEC, 0644);
    if (fd < 0) { printf("sqlprobe:   locks open errno=%d\n", errno); return 1; }
    int up[2], down[2];
    if (pipe(up) || pipe(down)) { printf("sqlprobe:   locks pipe errno=%d\n", errno); return 1; }
    pid_t child = fork();
    if (child == 0) {
        char c;
        int cfd = open(path, O_RDWR | O_CLOEXEC);
        int ok = cfd >= 0 && setlk(cfd, F_SETLK, F_WRLCK, 0, 100, NULL) == 0
                 && setlk(cfd, F_SETLK, F_RDLCK, 1000, 10, NULL) == 0;
        c = ok ? 'L' : 'X';
        write(up[1], &c, 1);
        read(down[0], &c, 1);                          // parent checked the conflicts
        struct timespec ts = { 0, 300 * 1000 * 1000 };
        nanosleep(&ts, NULL);                          // parent is now waiting in F_SETLKW
        setlk(cfd, F_SETLK, F_UNLCK, 0, 100, NULL);
        read(down[0], &c, 1);                          // parent checked the read lock is still held
        _exit(0);                                      // exit must drop the read lock
    }
    int bad = 0;
    char c = 0;
    read(up[0], &c, 1);
    if (c != 'L') { printf("sqlprobe:   locks child could not lock\n"); bad = 1; }
    struct flock got;
    errno = 0;
    if (setlk(fd, F_SETLK, F_WRLCK, 50, 10, NULL) != -1 || (errno != EAGAIN && errno != EACCES)) {
        printf("sqlprobe:   locks conflicting F_SETLK not refused (errno=%d)\n", errno);
        bad = 1;
    }
    if (setlk(fd, F_GETLK, F_RDLCK, 0, 0, &got) != 0 || got.l_type != F_WRLCK || got.l_pid != child
        || got.l_start != 0 || got.l_len != 100) {
        printf("sqlprobe:   locks F_GETLK type=%d pid=%d start=%lld len=%lld (want %d %d 0 100)\n", got.l_type,
               got.l_pid, (long long)got.l_start, (long long)got.l_len, F_WRLCK, child);
        bad = 1;
    }
    if (setlk(fd, F_SETLK, F_WRLCK, 200, 50, NULL) != 0) { printf("sqlprobe:   locks disjoint range refused\n"); bad = 1; }
    if (setlk(fd, F_SETLK, F_RDLCK, 1000, 10, NULL) != 0) { printf("sqlprobe:   locks shared read refused\n"); bad = 1; }
    if (setlk(fd, F_SETLK, F_UNLCK, 1000, 10, NULL) != 0) { printf("sqlprobe:   locks unlock failed\n"); bad = 1; }
    write(down[1], "g", 1);
    if (setlk(fd, F_SETLKW, F_WRLCK, 0, 100, NULL) != 0) { printf("sqlprobe:   locks F_SETLKW errno=%d\n", errno); bad = 1; }
    if (setlk(fd, F_SETLK, F_WRLCK, 1000, 10, NULL) != -1) { printf("sqlprobe:   locks child's read lock missing\n"); bad = 1; }
    write(down[1], "x", 1);
    int st;
    waitpid(child, &st, 0);
    if (setlk(fd, F_SETLK, F_WRLCK, 1000, 10, NULL) != 0) { printf("sqlprobe:   locks not released at exit\n"); bad = 1; }
    setlk(fd, F_SETLK, F_UNLCK, 0, 0, NULL);
    close(fd);
    printf("sqlprobe: locks %s %s\n", dir, bad ? "FAIL" : "ok");
    return bad;
}

int main(int argc, char **argv)
{
    sqlite3_config(SQLITE_CONFIG_LOG, log_cb, NULL);
    printf("sqlprobe: sqlite %s\n", sqlite3_libversion());

    const char *dirs_default[] = { "/tmp/sqlprobe", "/mnt/nvme/sqlprobe" };
    const char **dirs = dirs_default;
    int ndirs = 2;
    if (argc > 1) {
        dirs = (const char **)&argv[1];
        ndirs = argc - 1;
    }
    const char *modes[] = { "DELETE", "WAL" };
    int fails = 0, total = 0;
    for (int d = 0; d < ndirs; d++) {
        fails += rawio(dirs[d]);
        fails += locks(dirs[d]);
        total += 2;
    }
    for (int d = 0; d < ndirs; d++)
        for (int m = 0; m < 2; m++) {
            fails += run_case(dirs[d], modes[m]);
            total++;
        }
    // The `probes` runner's convention (apps/terminal/src/probes.rs): "ALL PASSED" or ": FAILED".
    if (fails) printf("sqlprobe: FAILED (%d of %d cases)\n", fails, total);
    else printf("sqlprobe: ALL PASSED (0 failures, %d cases)\n", total);
    return fails ? 1 : 0;
}
