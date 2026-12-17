//! `probes` — run the musl test binaries from inside the terminal and show what they said.
//!
//! The probes in `apps/HelloC.nyx` print to stdout, and on this laptop stdout of an `exec`'d binary
//! goes to a serial port nobody can read (and to the kernel's RAM log, which has to be dug out of
//! System Monitor one screen at a time). Running ten of them by typing `exec /mnt/nvme/apps/...`
//! and then hunting for a `FAIL` line in the kernel log is exactly as slow as it sounds.
//!
//! So this does it the way a shell would: a pipe, `fork`, `dup2` the write end over the child's
//! stdout and stderr, `execve` the probe. The terminal keeps the read end and drains it from its
//! frame hook, so the window never blocks — a pipe read with nothing queued is EAGAIN on Nyx, and
//! `wait4(WNOHANG)` says when the probe has finished. One probe at a time, so their output can
//! never interleave and one that hangs is identifiable by name.
//!
//! What lands on screen is the verdict per probe plus every `FAIL` line with the `[section]` it was
//! under, and every `skip` (a skipped network test is not a pass and should not look like one).
//! The full output of every probe goes to [`LOG_PATH`] too, for when the summary is not enough.

use nyx_api::*;
use std::time::{Duration, Instant};

/// Where the probe binaries are installed (Build.sh's HelloC.nyx bundle).
pub const DIR: &str = "/mnt/nvme/apps/HelloC.nyx/";

/// Every probe, in the order they are run by a bare `probes`. Cheap and fundamental first, so a
/// broken basic primitive is reported before the probes built on top of it.
pub const ALL: &[&str] = &[
    "smoke", "sysprobe", "lazyprobe", "threadgrp", "fdshare", "fdpass", "shmprobe", "ladyprep", "execprobe",
    "eventloop", "udpprobe", "listenprobe", "loopprobe", "fsprobe", "sqlprobe", "nyxtc", "rustffi", "deps1", "deps2", "deps3",
    // Ladybird's OWN tests (Tests/AK, Tests/LibCore), cross-built for Nyx by ports/ladybird.
    "TestString", "TestHashMap", "TestFormat", "TestJSON", "TestLibCoreEventLoop", "TestLibCoreDeferredInvoke",
    "TestLibCorePromise", "TestLibCoreAnonymousBuffer", "TestLibCoreSharedSingleProducerCircularQueue",
    "TestLibCoreStream",
];

/// Probes only some images carry. Absent from a run of `probes` is a SKIP, not a failure: these
/// are absent from images built with NYX_LADYBIRD_DEPS=0 (the small image, without the Ladybird payload).
pub const OPTIONAL: &[&str] = &[
    "deps2", "deps3", "TestString", "TestHashMap", "TestFormat", "TestJSON", "TestLibCoreEventLoop",
    "TestLibCoreDeferredInvoke", "TestLibCorePromise", "TestLibCoreAnonymousBuffer",
    "TestLibCoreSharedSingleProducerCircularQueue", "TestLibCoreStream",
];

/// The full output of the last run.
pub const LOG_PATH: &str = "/mnt/nvme/probes.log";

/// How long one probe may run before it is declared hung and killed.
///
/// ⚠️ Generous on purpose: `Instant` here is derived from the kernel's uptime, which has been
/// measured running several times fast on this laptop, and udpprobe legitimately spends ~12 s
/// waiting on timeouts (SO_RCVTIMEO, a fork reap, two DNS resolvers at 3 s each).
const BUDGET: Duration = Duration::from_secs(180);

const SYS_WAIT4: u64 = 61;
const SYS_KILL: u64 = 62;
const WNOHANG: u64 = 1;
const SIGKILL: u64 = 9;

#[derive(Clone, Copy, PartialEq)]
enum Verdict {
    Pass,
    Fail,
    Hung,
    Missing,
}

struct Running {
    name: String,
    pid: i64,
    fd: i64,
    out: Vec<u8>,
    started: Instant,
}

pub struct ProbeRun {
    queue: Vec<String>,
    total: usize,
    cur: Option<Running>,
    /// Print every line of output, not just the summary (a single named probe).
    verbose: bool,
    results: Vec<(String, Verdict)>,
    log: String,
    started: Instant,
}

impl ProbeRun {
    /// `names` empty = all of them.
    pub fn new(names: Vec<String>) -> ProbeRun {
        let verbose = names.len() == 1;
        let queue: Vec<String> = if names.is_empty() {
            ALL.iter().map(|s| s.to_string()).collect()
        } else {
            names
        };
        let mut stamp = [0u8; 48];
        let n = sys_sched_build_stamp(&mut stamp);
        let stamp = core::str::from_utf8(&stamp[..n]).unwrap_or("?").to_string();
        ProbeRun {
            total: queue.len(),
            queue: queue.into_iter().rev().collect(), // popped from the back
            cur: None,
            verbose,
            results: Vec::new(),
            log: format!("probes: kernel build stamp {stamp}\n"),
            started: Instant::now(),
        }
    }

    /// The header printed when the run starts.
    pub fn banner(&self) -> String {
        let mut stamp = [0u8; 48];
        let n = sys_sched_build_stamp(&mut stamp);
        format!(
            "Running {} probe{} from {DIR} (kernel build stamp {}).\n\
             The window stays usable; `probes stop` abandons the run.\n",
            self.total,
            if self.total == 1 { "" } else { "s" },
            core::str::from_utf8(&stamp[..n]).unwrap_or("?"),
        )
    }

    /// A one-line progress report for the status line.
    pub fn status(&self) -> String {
        match &self.cur {
            Some(r) => format!(
                "  probe {}/{}: {} … {} s",
                self.results.len() + 1,
                self.total,
                r.name,
                r.started.elapsed().as_secs()
            ),
            None => "  probes: starting…".to_string(),
        }
    }

    /// Kill whatever is running. Returns the text to print.
    pub fn stop(&mut self) -> String {
        let mut s = String::new();
        if let Some(r) = self.cur.take() {
            syscall(SYS_KILL, r.pid as u64, SIGKILL, 0, 0, 0, 0);
            sys_close(r.fd);
            s.push_str(&format!("  STOPPED  {} (killed)\n", r.name));
        }
        s.push_str(&format!(
            "probes: stopped after {} of {}.\n",
            self.results.len(),
            self.total
        ));
        s
    }

    /// One frame of work. Appends anything worth printing to `out`; returns true when the whole run
    /// has finished.
    pub fn pump(&mut self, out: &mut String) -> bool {
        if self.cur.is_none() {
            let Some(name) = self.queue.pop() else {
                self.finish(out);
                return true;
            };
            match spawn(&name) {
                Ok(r) => self.cur = Some(r),
                Err(_) if OPTIONAL.contains(&name.as_str()) && self.total > 1 => {
                    out.push_str(&format!("  skip     {name}  (not in this image)\n"));
                    self.log.push_str(&format!("\n===== {name}: skipped, not in this image\n"));
                    self.total -= 1;
                }
                Err(why) => {
                    out.push_str(&format!("  MISSING  {name}  ({why})\n"));
                    self.log.push_str(&format!("\n===== {name}: {why}\n"));
                    self.results.push((name, Verdict::Missing));
                }
            }
            return false;
        }

        let r = self.cur.as_mut().unwrap();
        drain(r);

        let mut st: i32 = 0;
        let w = syscall(SYS_WAIT4, r.pid as u64, &mut st as *mut i32 as u64, WNOHANG, 0, 0, 0) as i64;
        let exited = if w == r.pid {
            Some(((st >> 8) & 0xff) as i64)
        } else if w < 0 {
            Some(-1) // ECHILD: something else reaped it; judge by the output alone
        } else {
            None
        };

        let hung = exited.is_none() && r.started.elapsed() > BUDGET;
        if exited.is_none() && !hung {
            return false;
        }

        let mut r = self.cur.take().unwrap();
        if hung {
            syscall(SYS_KILL, r.pid as u64, SIGKILL, 0, 0, 0, 0);
        }
        drain(&mut r);
        sys_close(r.fd);
        let secs = r.started.elapsed().as_millis() as f64 / 1000.0;
        let text = String::from_utf8_lossy(&r.out).into_owned();

        self.log.push_str(&format!("\n===== {} ({:.1} s, {}) =====\n", r.name, secs, match exited {
            Some(c) => format!("exit {c}"),
            None => "HUNG, killed".to_string(),
        }));
        self.log.push_str(&text);
        if !text.ends_with('\n') {
            self.log.push('\n');
        }

        let verdict = judge(&text, exited);
        out.push_str(&report(&r.name, verdict, exited, secs, &text, self.verbose));
        self.results.push((r.name, verdict));
        false
    }

    fn finish(&mut self, out: &mut String) {
        let passed = self.results.iter().filter(|(_, v)| *v == Verdict::Pass).count();
        let bad: Vec<&str> = self
            .results
            .iter()
            .filter(|(_, v)| *v != Verdict::Pass)
            .map(|(n, _)| n.as_str())
            .collect();
        let secs = self.started.elapsed().as_secs();
        let line = if bad.is_empty() {
            format!("probes: ALL {passed} PASSED ({secs} s)\n")
        } else {
            format!(
                "probes: {passed}/{} passed — NOT passing: {} ({secs} s)\n",
                self.results.len(),
                bad.join(", ")
            )
        };
        out.push_str(&line);
        self.log.push_str("\n");
        self.log.push_str(&line);

        if write_file(LOG_PATH, self.log.as_bytes()) {
            out.push_str(&format!(
                "Full output saved to {LOG_PATH} (open it in Notepad, or `probes <name>` for one).\n"
            ));
        } else {
            out.push_str(&format!("(could not write {LOG_PATH})\n"));
        }
    }
}

fn spawn(name: &str) -> Result<Running, String> {
    if name.contains('/') || name.is_empty() {
        return Err("not a probe name".into());
    }
    let path = format!("{DIR}{name}");
    let probe = sys_open(&path);
    if probe < 0 {
        return Err(format!("{path} not found — is this image built with musl?"));
    }
    sys_close(probe);

    let mut fds = [0i32; 2];
    if sys_pipe(&mut fds) < 0 {
        return Err("pipe() failed".into());
    }
    let (rd, wr) = (fds[0] as i64, fds[1] as i64);
    // The terminal drains this from its frame loop, so the read end must never block. Pipe reads
    // block by default since K5 (as POSIX says); ask for O_NONBLOCK explicitly.
    syscall(72, rd as u64, 4 /* F_SETFL */, 0x800 /* O_NONBLOCK */, 0, 0, 0);
    let pid = sys_fork();
    if pid == 0 {
        // The child: nothing here may allocate or touch the terminal's state — raw syscalls only.
        sys_dup2(wr, 1);
        sys_dup2(wr, 2);
        sys_close(rd);
        sys_close(wr);
        // Run from the probe directory: Ladybird's TestLibCoreStream opens "./long_lines.txt".
        static PROBE_DIR_C: &[u8] = b"/mnt/nvme/apps/HelloC.nyx\0";
        syscall(80, PROBE_DIR_C.as_ptr() as u64, 0, 0, 0, 0, 0); // chdir
        sys_execve(&path);
        sys_write(1, b"probes: execve failed\n");
        sys_exit(127);
    }
    sys_close(wr);
    if pid < 0 {
        sys_close(rd);
        return Err(format!("fork() failed ({pid})"));
    }
    Ok(Running { name: name.to_string(), pid, fd: rd, out: Vec::new(), started: Instant::now() })
}

/// Read whatever is queued. Nyx pipe reads never block: EAGAIN with nothing queued, 0 at EOF.
fn drain(r: &mut Running) {
    let mut buf = [0u8; 4096];
    for _ in 0..64 {
        let n = sys_read(r.fd, &mut buf);
        if n <= 0 {
            break;
        }
        r.out.extend_from_slice(&buf[..n as usize]);
        if r.out.len() > 1 << 20 {
            break; // a runaway probe; the rest is not going to be read by anyone
        }
    }
}

fn is_fail_line(l: &str) -> bool {
    // `  FAIL  what` (the check() probes) and `... FAIL (why)` (smoke, eventloop). Not the summary.
    (l.contains("FAIL ") || l.trim_end().ends_with("FAIL")) && !l.contains("ALL PASSED") && !l.contains("SUMMARY")
}

fn summary_line(text: &str) -> Option<&str> {
    text.lines()
        .rev()
        .find(|l| {
            l.contains("ALL PASSED") || l.contains(": FAILED") || l.contains("SUMMARY")
                // Ladybird's LibTest: "All 7 tests passed." / "Out of 7 tests, 5 passed and 2 failed."
                || (l.starts_with("All ") && l.contains(" tests passed"))
                || (l.starts_with("Out of ") && l.contains(" failed"))
                // Ladybird's test-web: "Pass: 1, Fail: 0, Skipped: 0, Timeout: 0, Crashed: 0"
                || (l.starts_with("Pass: ") && l.contains(", Fail: "))
        })
}

/// test-web's summary passes when at least one test passed and nothing failed, timed out or
/// crashed. (Pass: 0 is not a pass: it means the filter matched nothing.)
fn test_web_ok(s: &str) -> bool {
    if !s.starts_with("Pass: ") { return false; }
    let field = |name: &str| -> Option<u64> {
        let i = s.find(name)? + name.len();
        s[i..].split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
    };
    matches!(field("Pass: "), Some(n) if n > 0)
        && field("Fail: ") == Some(0) && field("Timeout: ") == Some(0) && field("Crashed: ") == Some(0)
}

fn judge(text: &str, exited: Option<i64>) -> Verdict {
    let Some(code) = exited else { return Verdict::Hung };
    let fails = text.lines().any(is_fail_line);
    let summary_ok = summary_line(text)
        .map(|s| s.contains("ALL PASSED") || s.contains("fail=0 ") || (s.starts_with("All ") && s.contains(" tests passed"))
            || test_web_ok(s))
        .unwrap_or(false);
    // A probe that died before printing its summary has not passed, whatever its exit code says.
    if (code == 0 || code == -1) && !fails && summary_ok {
        Verdict::Pass
    } else {
        Verdict::Fail
    }
}

fn report(name: &str, v: Verdict, exited: Option<i64>, secs: f64, text: &str, verbose: bool) -> String {
    let tag = match v {
        Verdict::Pass => "  PASS   ",
        Verdict::Fail => "  FAIL   ",
        Verdict::Hung => "  HUNG   ",
        Verdict::Missing => "  MISSING",
    };
    let code = match exited {
        Some(0) | Some(-1) => String::new(),
        Some(c) => format!(", exit {c}"),
        None => ", killed".to_string(),
    };
    let summary = summary_line(text).map(|s| s.trim()).unwrap_or("(no summary line — it died early?)");
    let mut s = format!("{tag} {name:<10} ({secs:.1} s{code})  {summary}\n");

    if verbose {
        for l in text.lines() {
            s.push_str("      ");
            s.push_str(l);
            s.push('\n');
        }
        return s;
    }

    // The interesting lines only: each failure with the section it was in and the detail lines
    // printed under it, every skip, and the DNS answer (the one line proving a real UDP round trip).
    let mut section: Option<&str> = None;
    let mut shown_section: Option<&str> = None;
    let mut after_fail = false;
    for l in text.lines() {
        if l.starts_with('[') {
            section = Some(l);
            after_fail = false;
            continue;
        }
        let detail = l.starts_with("        ");
        let show = is_fail_line(l)
            || l.contains("skip ")
            || l.contains(" answered ")
            || (after_fail && detail);
        if is_fail_line(l) {
            after_fail = true;
        } else if !detail {
            after_fail = false;
        }
        if !show {
            continue;
        }
        if let Some(sec) = section {
            if shown_section != Some(sec) {
                s.push_str(&format!("            {sec}\n"));
                shown_section = Some(sec);
            }
        }
        s.push_str(&format!("            {}\n", l.trim()));
    }
    if v == Verdict::Fail && !text.lines().any(is_fail_line) {
        // Failed without a FAIL line: show the tail, which is where it stopped.
        let lines: Vec<&str> = text.lines().collect();
        s.push_str("            last output:\n");
        for l in &lines[lines.len().saturating_sub(6)..] {
            s.push_str(&format!("            | {l}\n"));
        }
    }
    s
}

fn write_file(path: &str, data: &[u8]) -> bool {
    let fd = sys_open_flags(path, O_CREAT | O_TRUNC);
    if fd < 0 {
        return false;
    }
    let mut off = 0;
    while off < data.len() {
        let n = sys_write(fd, &data[off..]);
        if n <= 0 {
            break;
        }
        off += n as usize;
    }
    sys_close(fd);
    off == data.len()
}
