//! Runs the checker against the real kernel dispatcher, and proves on that same file that a
//! duplicate is caught. These tests read `nyx-kernel/src/interrupts.rs` and never modify it.

use nyx_syscheck::{analyze, Issue};

const FUNCTION: &str = "syscall_dispatch_inner";

fn kernel_source() -> String {
    let p = concat!(env!("CARGO_MANIFEST_DIR"), "/../../nyx-kernel/src/interrupts.rs");
    std::fs::read_to_string(p).expect("nyx-kernel/src/interrupts.rs must be readable")
}

/// Insert `arm` as the dispatcher's FIRST arm, so it shadows any later arm with the same number.
fn inject_first_arm(src: &str, arm: &str) -> String {
    let fn_at = src.find(&format!("fn {FUNCTION}")).expect("dispatcher function present");
    let rel = src[fn_at..].find("match id {").expect("`match id {` inside the dispatcher");
    let at = fn_at + rel + "match id {".len();
    format!("{}\n        {arm}{}", &src[..at], &src[at..])
}

#[test]
fn real_dispatcher_has_no_conflicts() {
    let a = analyze(&kernel_source(), FUNCTION, "id").expect("dispatcher must be analysable");
    assert!(a.issues.is_empty(), "conflicts in the kernel dispatcher: {:#?}", a.issues);
    // Sanity floors, not pinned counts: the table grows as syscalls are added. If these ever fail,
    // the checker has stopped seeing the dispatcher. That is a checker bug, not a clean bill of health.
    assert!(a.numbered_unguarded() > 100, "only {} arms seen", a.numbered_unguarded());
    assert!(a.table().len() > 100);
    assert_eq!(a.catch_alls(), 1, "expected exactly one `_ =>` fallback");
    assert_eq!(a.arms.last().map(|x| x.catch_all), Some(true), "fallback must be last");
}

#[test]
fn injected_duplicate_in_real_dispatcher_is_caught() {
    // `1` is SYS_WRITE: certainly present further down.
    let src = inject_first_arm(&kernel_source(), "1 => {},");
    let a = analyze(&src, FUNCTION, "id").unwrap();
    assert_eq!(a.issues.len(), 1, "{:#?}", a.issues);
    match a.issues[0] {
        Issue::Shadowed { number: 1, dead_line, first_line } => assert!(dead_line > first_line),
        ref other => panic!("wrong issue: {other:?}"),
    }
}

#[test]
fn injected_catch_all_in_real_dispatcher_kills_every_later_arm() {
    let src = inject_first_arm(&kernel_source(), "_ => {},");
    let a = analyze(&src, FUNCTION, "id").unwrap();
    let real_arms = a.arms.len() - 1;
    assert_eq!(a.issues.len(), real_arms);
    assert!(a.issues.iter().all(|i| matches!(i, Issue::AfterCatchAll { .. })));
}

#[test]
fn injected_guarded_arm_is_not_a_conflict() {
    // The legitimate pattern the kernel already uses for 502/536/538.
    let src = inject_first_arm(&kernel_source(), "1 if false => {},");
    let a = analyze(&src, FUNCTION, "id").unwrap();
    assert!(a.issues.is_empty(), "{:#?}", a.issues);
}
