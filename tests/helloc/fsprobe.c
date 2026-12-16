// #9: the last syscall gaps Ladybird hit — link/linkat, mremap, inotify.
//
//   link     a hard link on ext4 (/mnt/nvme) reads the same bytes and survives unlinking the
//            original; EEXIST / ENOENT / EPERM-for-a-directory; tmpfs (/tmp) has no hard links
//            and must say EPERM (fontconfig's lock falls back to mkdir on exactly that)
//   mremap   shrink in place; grow in place; grow by MOVING (contents preserved, old range gone);
//            MREMAP_FIXED; no MAYMOVE + no room = ENOMEM; an unmapped source = EFAULT
//   inotify  init1(NONBLOCK|CLOEXEC); empty = EAGAIN; a directory watch reports CREATE, MODIFY,
//            MOVED_FROM/MOVED_TO (same cookie), DELETE with names; a file watch reports MODIFY,
//            DELETE_SELF then IGNORED; poll says readable; rm_watch queues IGNORED
//
// Linux-verified on the host first (paths overridable: FSPROBE_DISK, FSPROBE_TMP).

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/inotify.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

static int failures;
static void check(int ok, const char *what) {
    printf("  %s  %s\n", ok ? "ok  " : "FAIL", what);
    fflush(stdout);
    if (!ok) failures++;
}
static void section(const char *s) { printf("[%s]\n", s); fflush(stdout); }

static int write_file(const char *p, const char *s) {
    int fd = open(p, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd < 0) return -1;
    int n = (int)write(fd, s, strlen(s));
    close(fd);
    return n;
}
static int read_file(const char *p, char *buf, int cap) {
    int fd = open(p, O_RDONLY);
    if (fd < 0) return -1;
    int n = (int)read(fd, buf, cap - 1);
    close(fd);
    if (n >= 0) buf[n] = 0;
    return n;
}

/* Collected inotify events, for checking by content rather than by exact sequence. */
struct ev { int wd; uint32_t mask, cookie; char name[64]; };
static struct ev evs[64];
static int nev;
static void drain(int ifd) {
    char buf[4096] __attribute__((aligned(8)));
    for (;;) {
        int n = (int)read(ifd, buf, sizeof buf);
        if (n <= 0) return;
        for (int off = 0; off + (int)sizeof(struct inotify_event) <= n && nev < 64;) {
            struct inotify_event *e = (struct inotify_event *)(buf + off);
            evs[nev].wd = e->wd; evs[nev].mask = e->mask; evs[nev].cookie = e->cookie;
            snprintf(evs[nev].name, sizeof evs[nev].name, "%s", e->len ? e->name : "");
            nev++;
            off += sizeof(struct inotify_event) + e->len;
        }
    }
}
static int find(int wd, uint32_t bit, const char *name) {
    for (int i = 0; i < nev; i++)
        if (evs[i].wd == wd && (evs[i].mask & bit) && (!name || strcmp(evs[i].name, name) == 0)) return i;
    return -1;
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    const char *disk = getenv("FSPROBE_DISK"); if (!disk) disk = "/mnt/nvme";
    const char *tmp = getenv("FSPROBE_TMP"); if (!tmp) tmp = "/tmp";
    printf("fsprobe: link, mremap, inotify (#9)\n");
    char a[256], b[256], d[256], buf[256];

    section("link on ext4");
    snprintf(a, sizeof a, "%s/fsprobe-a", disk);
    snprintf(b, sizeof b, "%s/fsprobe-b", disk);
    unlink(a); unlink(b);
    check(write_file(a, "hard link body") == 14, "write original");
    check(link(a, b) == 0, "link(a, b)");
    check(read_file(b, buf, sizeof buf) == 14 && strcmp(buf, "hard link body") == 0, "b reads the same bytes");
    errno = 0;
    check(link(a, b) == -1 && errno == EEXIST, "link onto an existing name: EEXIST");
    snprintf(d, sizeof d, "%s/fsprobe-missing", disk);
    errno = 0;
    check(link(d, b) == -1 && errno == ENOENT, "link from a missing file: ENOENT");
    errno = 0;
    check(link(disk, d) == -1 && errno == EPERM, "link of a directory: EPERM");
    check(unlink(a) == 0, "unlink the original");
    check(read_file(b, buf, sizeof buf) == 14 && strcmp(buf, "hard link body") == 0, "b still has the data");
    check(linkat(AT_FDCWD, b, AT_FDCWD, a, 0) == 0 && read_file(a, buf, sizeof buf) == 14, "linkat back");
    unlink(a); unlink(b);

    section("link on tmpfs");
    snprintf(a, sizeof a, "%s/fsprobe-a", tmp);
    snprintf(b, sizeof b, "%s/fsprobe-b", tmp);
    unlink(a); unlink(b);
    write_file(a, "x");
    int r = link(a, b);
    // Linux tmpfs HAS hard links; Nyx's does not and must say EPERM (never ENOSYS).
    check(r == 0 || errno == EPERM, "tmpfs: link works or EPERM");
    unlink(a); unlink(b);

    section("mremap");
    long pg = 4096;
    // Reserve 16 pages and keep the first 4: every address this section touches is then ours
    // (unmapping "whatever follows" a fresh mapping could hit libc's own pages).
    char *m = mmap(NULL, 16 * pg, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    check(m != MAP_FAILED && munmap(m + 4 * pg, 12 * pg) == 0, "mmap 4 pages (with 12 free after them)");
    for (int i = 0; i < 4; i++) memset(m + i * pg, 'a' + i, pg);
    char *s2 = mremap(m, 4 * pg, 2 * pg, 0);
    check(s2 == m && m[pg] == 'b', "shrink to 2 pages: same address, data kept");
    char *g = mremap(m, 2 * pg, 8 * pg, 0);
    check(g == m, "grow to 8 pages in place (no MAYMOVE)");
    if (g == m) { m[7 * pg] = 'z'; check(m[7 * pg] == 'z' && m[pg] == 'b', "new tail is usable, old data kept"); }
    // Block growth in place with a neighbour, then grow with MAYMOVE.
    char *wall = mmap(m + 8 * pg, pg, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
    check(wall == m + 8 * pg, "a neighbour right after it");
    errno = 0;
    check(mremap(m, 8 * pg, 16 * pg, 0) == MAP_FAILED && errno == ENOMEM, "grow without MAYMOVE, no room: ENOMEM");
    char *mv = mremap(m, 8 * pg, 16 * pg, MREMAP_MAYMOVE);
    check(mv != MAP_FAILED && mv != m, "grow with MAYMOVE moves it");
    if (mv != MAP_FAILED) {
        check(mv[0] == 'a' && mv[pg] == 'b' && mv[7 * pg] == 'z', "contents moved with it");
        mv[15 * pg] = 'q';
        check(mv[15 * pg] == 'q', "extension writable");
        // MAP_FIXED_NOREPLACE succeeds only on a free range (mincore would be the obvious test,
        // but Nyx has no mincore, and an ENOSYS -1 would pass it for the wrong reason).
        char *probe = mmap(m, 8 * pg, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
        check(probe == m, "old range is unmapped (MAP_FIXED_NOREPLACE gets it)");
        if (probe == m) munmap(m, 8 * pg);
    }
    char *fx = mmap(NULL, 2 * pg, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    char *to = mremap(mv, 16 * pg, 2 * pg, MREMAP_MAYMOVE | MREMAP_FIXED, fx);
    check(to == fx && fx[0] == 'a' && fx[pg] == 'b', "MREMAP_FIXED onto another mapping");
    errno = 0;
    check(mremap(mv, pg, 2 * pg, MREMAP_MAYMOVE) == MAP_FAILED && errno == EFAULT, "unmapped source: EFAULT");
    munmap(fx, 2 * pg); munmap(wall, pg);

    section("inotify");
    snprintf(d, sizeof d, "%s/fsprobe-dir", tmp);
    char f[300], f2[300];
    snprintf(f, sizeof f, "%s/one", d);
    snprintf(f2, sizeof f2, "%s/two", d);
    unlink(f); unlink(f2); rmdir(d);
    check(mkdir(d, 0755) == 0, "mkdir watched dir");
    int ifd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    check(ifd >= 0, "inotify_init1(NONBLOCK|CLOEXEC)");
    check(ifd >= 0 && (fcntl(ifd, F_GETFD) & FD_CLOEXEC), "FD_CLOEXEC set");
    errno = 0;
    check(read(ifd, buf, sizeof buf) == -1 && errno == EAGAIN, "empty: EAGAIN");
    errno = 0;
    check(inotify_add_watch(ifd, "/no/such/path", IN_MODIFY) == -1 && errno == ENOENT, "watch a missing path: ENOENT");
    int wd = inotify_add_watch(ifd, d, IN_CREATE | IN_MODIFY | IN_DELETE | IN_MOVED_FROM | IN_MOVED_TO);
    check(wd > 0, "watch the directory");
    check(inotify_add_watch(ifd, d, IN_CREATE | IN_MODIFY | IN_DELETE | IN_MOVED_FROM | IN_MOVED_TO) == wd, "same path again: same wd");
    write_file(f, "hello");
    struct pollfd p = { ifd, POLLIN, 0 };
    check(poll(&p, 1, 1000) == 1 && (p.revents & POLLIN), "poll: readable after a change");
    rename(f, f2);
    unlink(f2);
    nev = 0; drain(ifd);
    check(find(wd, IN_CREATE, "one") >= 0, "IN_CREATE one");
    check(find(wd, IN_MODIFY, "one") >= 0, "IN_MODIFY one");
    int mf = find(wd, IN_MOVED_FROM, "one"), mt = find(wd, IN_MOVED_TO, "two");
    check(mf >= 0 && mt >= 0 && evs[mf].cookie == evs[mt].cookie && evs[mf].cookie != 0, "MOVED_FROM one / MOVED_TO two, same cookie");
    check(find(wd, IN_DELETE, "two") >= 0, "IN_DELETE two");

    write_file(f, "x");
    int wf = inotify_add_watch(ifd, f, IN_MODIFY | IN_DELETE_SELF);
    check(wf > 0 && wf != wd, "watch a file");
    nev = 0; drain(ifd);
    int fd = open(f, O_WRONLY | O_APPEND);
    check(fd >= 0 && write(fd, "more", 4) == 4, "append to it");
    close(fd);
    unlink(f);
    nev = 0; drain(ifd);
    check(find(wf, IN_MODIFY, "") >= 0, "file watch: IN_MODIFY (no name)");
    int ds = find(wf, IN_DELETE_SELF, ""), ig = find(wf, IN_IGNORED, "");
    check(ds >= 0 && ig > ds, "file watch: IN_DELETE_SELF then IN_IGNORED");
    check(inotify_rm_watch(ifd, wd) == 0, "rm_watch the directory");
    nev = 0; drain(ifd);
    check(find(wd, IN_IGNORED, "") >= 0, "rm_watch queues IN_IGNORED");
    errno = 0;
    check(inotify_rm_watch(ifd, wd) == -1 && errno == EINVAL, "rm_watch again: EINVAL");
    close(ifd);
    rmdir(d);

    printf("fsprobe: %s (%d failure%s)\n", failures ? "FAILED" : "ALL PASSED", failures, failures == 1 ? "" : "s");
    return failures ? 1 : 0;
}
