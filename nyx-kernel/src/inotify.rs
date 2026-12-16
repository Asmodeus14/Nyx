//! inotify(7): file-change notification for paths changed THROUGH THE VFS.
//!
//! Ladybird's `Core::FileWatcher` (the time-zone watcher, config and theme reloads) is built on
//! it, and logged a warning per process while syscall 294 was ENOSYS.
//!
//! An inotify instance is a pipe read end (`FileDescriptor::PipeRead`), so reads, O_NONBLOCK,
//! blocking, poll/select and close all reuse the pipe machinery unchanged. This module keeps a
//! second reference to the queue, which is what stops it ever reading as EOF; events are written
//! into it as `struct inotify_event` records by the VFS hooks (`notify`), which every mutation in
//! `vfs.rs` calls after it succeeds.
//!
//! When the program closes the fd, the registry's reference is the last one; the next `notify` (or
//! `add_watch`) sweep drops those instances, so a closed instance costs nothing for long.
//!
//! Known limits:
//! - Only changes made through the VFS are seen (there is no other writer on Nyx).
//! - A read() with a buffer smaller than the next event gets part of it (Linux says EINVAL);
//!   callers use a buffer of at least `sizeof(struct inotify_event) + NAME_MAX + 1`.
//! - No IN_ACCESS / IN_OPEN / IN_CLOSE_* (nothing in the tree wants them, and IN_ACCESS on every
//!   read would cost the hot path). IN_ONESHOT, IN_EXCL_UNLINK are accepted and ignored apart
//!   from ONESHOT removing the watch after its first event.

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use spin::Mutex;

pub const IN_MODIFY: u32 = 0x0000_0002;
pub const IN_ATTRIB: u32 = 0x0000_0004;
pub const IN_MOVED_FROM: u32 = 0x0000_0040;
pub const IN_MOVED_TO: u32 = 0x0000_0080;
pub const IN_CREATE: u32 = 0x0000_0100;
pub const IN_DELETE: u32 = 0x0000_0200;
pub const IN_DELETE_SELF: u32 = 0x0000_0400;
pub const IN_MOVE_SELF: u32 = 0x0000_0800;
pub const IN_IGNORED: u32 = 0x0000_8000;
pub const IN_ONLYDIR: u32 = 0x0100_0000;
pub const IN_MASK_CREATE: u32 = 0x1000_0000;
pub const IN_MASK_ADD: u32 = 0x2000_0000;
pub const IN_ISDIR: u32 = 0x4000_0000;
pub const IN_ONESHOT: u32 = 0x8000_0000;
/// Every event bit a watch may ask for (the IN_ALL_EVENTS set).
const IN_ALL_EVENTS: u32 = 0x0000_0fff;
const ACCEPTED_FLAGS: u32 = IN_ALL_EVENTS | IN_ONLYDIR | 0x0200_0000 /* IN_DONT_FOLLOW */
    | 0x0400_0000 /* IN_EXCL_UNLINK */ | IN_MASK_CREATE | IN_MASK_ADD | IN_ONESHOT;

/// Bound on queued bytes per instance (Linux: max_queued_events = 16384 events). Past it events
/// are dropped rather than growing the kernel heap without limit.
const QUEUE_MAX: usize = 64 * 1024;

pub type Queue = Arc<Mutex<VecDeque<u8>>>;

struct Watch {
    queue: Queue,
    wd: i32,
    path: String,
    mask: u32,
}

/// Every live inotify instance (its queue) and every watch. Masked lock: `notify` is reached from
/// syscalls (IF=0) and could be from kernel code with IF=1 — the IrqMutex rule.
struct Registry {
    instances: Vec<Queue>,
    watches: Vec<Watch>,
}

static REGISTRY: crate::irq_mutex::IrqMutex<Registry> =
    crate::irq_mutex::IrqMutex::new(Registry { instances: Vec::new(), watches: Vec::new() });

/// Number of watches, read without the lock: the VFS hooks run on every write, and with no
/// watches (the usual case) they must cost one atomic load.
static WATCHES: AtomicUsize = AtomicUsize::new(0);
static NEXT_WD: AtomicI32 = AtomicI32::new(1);

/// A fresh, empty instance queue, registered. The caller installs it as a `PipeRead`.
pub fn new_instance() -> Queue {
    let q: Queue = Arc::new(Mutex::new(VecDeque::new()));
    let mut r = REGISTRY.lock();
    sweep(&mut r);
    r.instances.push(q.clone());
    q
}

/// Drop instances whose fd is gone everywhere (the registry's reference is the last one).
/// References the registry itself holds on `q`: one for the instance, one per watch. Anything
/// above that is a descriptor (or an in-flight snapshot of one).
fn dead(r: &Registry, q: &Queue) -> bool {
    let ours = 1 + r.watches.iter().filter(|w| Arc::ptr_eq(&w.queue, q)).count();
    Arc::strong_count(q) <= ours
}

fn sweep(r: &mut Registry) {
    let dead_qs: Vec<Queue> = r.instances.iter().filter(|q| dead(r, q)).cloned().collect();
    if dead_qs.is_empty() { return; }
    r.watches.retain(|w| !dead_qs.iter().any(|d| Arc::ptr_eq(d, &w.queue)));
    r.instances.retain(|q| !dead_qs.iter().any(|d| Arc::ptr_eq(d, q)));
    WATCHES.store(r.watches.len(), Ordering::Relaxed);
}

/// Is `q` an inotify instance (and not some other pipe)?
pub fn is_instance(q: &Queue) -> bool {
    REGISTRY.lock().instances.iter().any(|i| Arc::ptr_eq(i, q))
}

/// inotify_add_watch on an existing `path` (the caller has checked it exists and resolved it).
/// Returns the watch descriptor or a negative errno.
pub fn add_watch(q: &Queue, path: &str, mask: u32, is_dir: bool) -> i32 {
    if mask & !ACCEPTED_FLAGS != 0 || mask & IN_ALL_EVENTS == 0 { return -22; } // EINVAL
    if mask & IN_MASK_ADD != 0 && mask & IN_MASK_CREATE != 0 { return -22; }
    if mask & IN_ONLYDIR != 0 && !is_dir { return -20; } // ENOTDIR
    let mut r = REGISTRY.lock();
    if !r.instances.iter().any(|i| Arc::ptr_eq(i, q)) { return -22; }
    if let Some(w) = r.watches.iter_mut().find(|w| Arc::ptr_eq(&w.queue, q) && w.path == path) {
        if mask & IN_MASK_CREATE != 0 { return -17; } // EEXIST
        w.mask = if mask & IN_MASK_ADD != 0 { w.mask | mask } else { mask };
        return w.wd;
    }
    let wd = NEXT_WD.fetch_add(1, Ordering::Relaxed);
    r.watches.push(Watch { queue: q.clone(), wd, path: String::from(path), mask });
    WATCHES.store(r.watches.len(), Ordering::Relaxed);
    wd
}

/// inotify_rm_watch. 0, or -EINVAL for an unknown wd.
pub fn rm_watch(q: &Queue, wd: i32) -> i32 {
    let mut r = REGISTRY.lock();
    let Some(i) = r.watches.iter().position(|w| Arc::ptr_eq(&w.queue, q) && w.wd == wd) else { return -22 };
    let w = r.watches.remove(i);
    WATCHES.store(r.watches.len(), Ordering::Relaxed);
    push_event(&w.queue, wd, IN_IGNORED, 0, "");
    0
}

/// Append one `struct inotify_event { int wd; u32 mask, cookie, len; char name[len]; }`. `len`
/// includes the NUL and pads to 16 bytes, as Linux does.
fn push_event(q: &Queue, wd: i32, mask: u32, cookie: u32, name: &str) {
    let len = if name.is_empty() { 0 } else { (name.len() + 1 + 15) & !15 };
    let mut g = q.lock();
    if g.len() + 16 + len > QUEUE_MAX { return; }
    g.extend(wd.to_ne_bytes());
    g.extend(mask.to_ne_bytes());
    g.extend(cookie.to_ne_bytes());
    g.extend((len as u32).to_ne_bytes());
    g.extend(name.bytes());
    for _ in name.len()..len { g.push_back(0); }
}

/// What happened to a path, as the VFS reports it.
#[derive(Clone, Copy)]
pub enum Change {
    Modify,
    Attrib,
    Create,
    Delete,
    MovedFrom(u32),
    MovedTo(u32),
}

static NEXT_COOKIE: AtomicI32 = AtomicI32::new(1);

/// A cookie pairing the IN_MOVED_FROM and IN_MOVED_TO of one rename.
pub fn rename_cookie() -> u32 {
    NEXT_COOKIE.fetch_add(1, Ordering::Relaxed) as u32
}

fn split(path: &str) -> (&str, &str) {
    let p = path.trim_end_matches('/');
    match p.rfind('/') {
        Some(0) => ("/", &p[1..]),
        Some(i) => (&p[..i], &p[i + 1..]),
        None => ("", p),
    }
}

/// Deliver `change` on `path` to every watch on the path itself or on its parent directory.
/// Called by the VFS after a successful mutation. Cheap when nothing is watched.
pub fn notify(path: &str, change: Change, is_dir: bool) {
    if WATCHES.load(Ordering::Relaxed) == 0 { return; }
    let path = path.trim_end_matches('/');
    let (parent, name) = split(path);
    let dirbit = if is_dir { IN_ISDIR } else { 0 };
    let (child_mask, self_mask, cookie) = match change {
        Change::Modify => (IN_MODIFY, IN_MODIFY, 0),
        Change::Attrib => (IN_ATTRIB, IN_ATTRIB, 0),
        Change::Create => (IN_CREATE, 0, 0),
        Change::Delete => (IN_DELETE, IN_DELETE_SELF, 0),
        Change::MovedFrom(c) => (IN_MOVED_FROM, IN_MOVE_SELF, c),
        Change::MovedTo(c) => (IN_MOVED_TO, 0, c),
    };
    let mut r = REGISTRY.lock();
    sweep(&mut r);
    let mut gone: Vec<usize> = Vec::new();
    for (i, w) in r.watches.iter().enumerate() {
        let mut fired = false;
        if w.path == parent && w.mask & child_mask != 0 {
            push_event(&w.queue, w.wd, child_mask | dirbit, cookie, name);
            fired = true;
        }
        if w.path == path && self_mask != 0 && w.mask & self_mask != 0 {
            // Linux reports IN_ISDIR only on events about a directory's children, not "self" ones.
            push_event(&w.queue, w.wd, self_mask, 0, "");
            fired = true;
        }
        // The watched object itself is gone: the watch ends with IN_IGNORED (Linux does this
        // whether or not IN_DELETE_SELF was in the mask).
        let self_gone = w.path == path && matches!(change, Change::Delete);
        if self_gone || (fired && w.mask & IN_ONESHOT != 0) {
            push_event(&w.queue, w.wd, IN_IGNORED, 0, "");
            gone.push(i);
        }
    }
    for i in gone.into_iter().rev() {
        r.watches.remove(i);
    }
    WATCHES.store(r.watches.len(), Ordering::Relaxed);
}
