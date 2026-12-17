//! POSIX record locks: `fcntl(F_GETLK / F_SETLK / F_SETLKW)`.
//!
//! ★ Why this exists: SQLite's unix VFS takes every database lock with `fcntl(F_SETLK)` and checks
//! for other writers with `F_GETLK`. Before this module the kernel answered both with EINVAL, which
//! SQLite maps to SQLITE_IOERR_LOCK — "disk I/O error" — on the very first statement. That is what
//! made Ladybird's cookie/history database (LibDatabase) unusable on Nyx.
//!
//! Semantics follow Linux "classic" POSIX locks:
//! - The owner is the PROCESS (thread-group id), not the descriptor and not the thread. A process
//!   never conflicts with itself; a new lock over its own range replaces (and splits) what was there.
//! - Closing ANY descriptor for a file drops ALL of the process's locks on that file (the famous
//!   POSIX wart; SQLite knows about it and defers closes accordingly). Exit drops everything.
//! - Locks are advisory: read/write never consult this table.
//!
//! Files are identified by their VFS path (`OpenFile::path`). Nyx has no inode objects shared
//! between descriptors, and the path is what every open of the same file has in common. A file
//! reached through two hard links (ext4 only) would therefore have two independent lock sets.
//!
//! Ranges are half-open `[start, end)` with `end == u64::MAX` meaning "to EOF and beyond"
//! (`l_len == 0`).

use alloc::string::String;
use alloc::vec::Vec;

pub const F_RDLCK: i16 = 0;
pub const F_WRLCK: i16 = 1;
pub const F_UNLCK: i16 = 2;

#[derive(Clone)]
struct Lock {
    path: String,
    owner: u64,
    start: u64,
    end: u64,
    write: bool,
}

static LOCKS: crate::irq_mutex::IrqMutex<Vec<Lock>> = crate::irq_mutex::IrqMutex::new(Vec::new());

fn overlaps(a_start: u64, a_end: u64, b_start: u64, b_end: u64) -> bool {
    a_start < b_end && b_start < a_end
}

/// The first lock held by ANOTHER owner that would block `write`/read access to `[start, end)`.
/// Returned as (type, start, end, owner) for F_GETLK.
pub fn conflict(path: &str, owner: u64, start: u64, end: u64, write: bool) -> Option<(i16, u64, u64, u64)> {
    let locks = LOCKS.lock();
    locks
        .iter()
        .find(|l| l.path == path && l.owner != owner && overlaps(l.start, l.end, start, end) && (write || l.write))
        .map(|l| (if l.write { F_WRLCK } else { F_RDLCK }, l.start, l.end, l.owner))
}

/// Remove `owner`'s coverage of `[start, end)` on `path`, splitting any lock that straddles it.
fn carve(locks: &mut Vec<Lock>, path: &str, owner: u64, start: u64, end: u64) {
    let mut keep = Vec::with_capacity(locks.len() + 1);
    for l in locks.drain(..) {
        if l.path != path || l.owner != owner || !overlaps(l.start, l.end, start, end) {
            keep.push(l);
            continue;
        }
        if l.start < start {
            keep.push(Lock { end: start, ..l.clone() });
        }
        if l.end > end {
            keep.push(Lock { start: end, ..l });
        }
    }
    *locks = keep;
}

/// Try to apply one F_SETLK request. `Err(())` = another owner holds a conflicting lock (EAGAIN
/// for F_SETLK; F_SETLKW waits and retries). Unlocking never conflicts.
///
/// The conflict check and the update happen under one guard, so two processes racing for the
/// same range cannot both succeed.
pub fn set(path: &str, owner: u64, start: u64, end: u64, kind: i16) -> Result<(), ()> {
    let mut locks = LOCKS.lock();
    if kind != F_UNLCK {
        let write = kind == F_WRLCK;
        if locks.iter().any(|l| {
            l.path == path && l.owner != owner && overlaps(l.start, l.end, start, end) && (write || l.write)
        }) {
            return Err(());
        }
    }
    carve(&mut locks, path, owner, start, end);
    if kind != F_UNLCK {
        locks.push(Lock { path: String::from(path), owner, start, end, write: kind == F_WRLCK });
        merge(&mut locks, path, owner);
    }
    Ok(())
}

/// Coalesce `owner`'s adjacent/overlapping same-type locks on `path`, so a lock/unlock pattern
/// that walks a range (SQLite's shared-lock byte range) does not grow the table without bound.
fn merge(locks: &mut Vec<Lock>, path: &str, owner: u64) {
    let (mut mine, rest): (Vec<Lock>, Vec<Lock>) =
        locks.drain(..).partition(|l| l.path == path && l.owner == owner);
    mine.sort_by_key(|l| (l.write, l.start));
    let mut out: Vec<Lock> = Vec::with_capacity(mine.len());
    for l in mine {
        match out.last_mut() {
            Some(p) if p.write == l.write && l.start <= p.end => p.end = p.end.max(l.end),
            _ => out.push(l),
        }
    }
    *locks = rest;
    locks.extend(out);
}

/// close(2) of any descriptor for `path`: the owner loses every lock it has on that file.
pub fn release_file(path: &str, owner: u64) {
    LOCKS.lock().retain(|l| !(l.owner == owner && l.path == path));
}

/// The process is gone (last thread released the descriptor table).
pub fn release_owner(owner: u64) {
    LOCKS.lock().retain(|l| l.owner != owner);
}

/// Number of locks held (all owners). For diagnostics.
pub fn count() -> usize {
    LOCKS.lock().len()
}
