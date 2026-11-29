//! Syscall dispatcher consistency check.
//!
//! **Source of truth:** the `match <scrutinee> { … }` inside the kernel's dispatcher function
//! (`syscall_dispatch_inner` in `nyx-kernel/src/interrupts.rs`). It is the only place where a
//! syscall number becomes behaviour.
//! - `libs/api` is not authoritative. It names only some numbers, and passes many raw.
//! - Nothing is generated.
//!
//! **What is a conflict** (the compiler's own match semantics):
//! - An **unguarded** arm claims its numbers. Any *later* arm naming one of them is unreachable.
//! - A **guarded** arm (`502 if cond => …`) claims nothing, because it falls through when the guard
//!   is false. A guarded arm followed by an unguarded arm for the same number is the intended
//!   pattern, and the kernel uses it three times.
//! - An unguarded **catch-all** (`_`, or a bare binding) makes *every* later arm unreachable.
//!
//! **Fail closed.** Any pattern this checker cannot classify (a named constant, a negative literal,
//! a struct pattern…) is an error, not a skip. A checker that cannot see an arm cannot certify that
//! nothing shadows it.

use std::collections::BTreeMap;
use std::fmt;

use syn::spanned::Spanned;
use syn::{Expr, ExprLit, ExprRange, Lit, Pat, RangeLimits};

/// Ranges wider than this are rejected rather than expanded. No real dispatcher arm is a range at
/// all today, and a giant range is far more likely to be a typo than a design.
pub const MAX_RANGE_WIDTH: u64 = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Arm {
    /// 1-based source line of the arm's pattern.
    pub line: usize,
    /// The syscall numbers this arm matches (empty for a catch-all).
    pub numbers: Vec<u64>,
    pub guarded: bool,
    pub catch_all: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Issue {
    /// `number` is claimed by the unguarded arm at `first_line`, so the arm at `dead_line` can never
    /// run for it.
    Shadowed { number: u64, first_line: usize, dead_line: usize },
    /// An unguarded catch-all at `catch_line` makes the arm at `dead_line` unreachable.
    AfterCatchAll { catch_line: usize, dead_line: usize },
}

impl fmt::Display for Issue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Issue::Shadowed { number, first_line, dead_line } => write!(
                f,
                "syscall {number}: arm at line {dead_line} is DEAD CODE, shadowed by the unguarded \
                 arm at line {first_line} (match arms are tried in order)"
            ),
            Issue::AfterCatchAll { catch_line, dead_line } => write!(
                f,
                "arm at line {dead_line} is DEAD CODE: the unguarded catch-all at line \
                 {catch_line} matches everything first"
            ),
        }
    }
}

#[derive(Debug)]
pub struct Analysis {
    pub arms: Vec<Arm>,
    pub issues: Vec<Issue>,
}

impl Analysis {
    pub fn numbered_unguarded(&self) -> usize {
        self.arms.iter().filter(|a| !a.guarded && !a.catch_all).count()
    }
    pub fn guarded(&self) -> usize {
        self.arms.iter().filter(|a| a.guarded).count()
    }
    pub fn catch_alls(&self) -> usize {
        self.arms.iter().filter(|a| a.catch_all).count()
    }
    /// Every number with at least one arm, mapped to the lines of all arms naming it.
    pub fn table(&self) -> BTreeMap<u64, Vec<usize>> {
        let mut t: BTreeMap<u64, Vec<usize>> = BTreeMap::new();
        for a in &self.arms {
            for &n in &a.numbers {
                t.entry(n).or_default().push(a.line);
            }
        }
        t
    }
}

/// Errors that mean the check could not be performed. Distinct from [`Issue`], which means it was
/// performed and failed.
#[derive(Debug, PartialEq, Eq)]
pub enum CheckError {
    Parse(String),
    FunctionNotFound(String),
    MatchNotFound { function: String, scrutinee: String },
    AmbiguousMatch { function: String, scrutinee: String, lines: Vec<usize> },
    UnsupportedPattern { line: usize, reason: String },
}

impl fmt::Display for CheckError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CheckError::Parse(e) => write!(f, "could not parse the file as Rust: {e}"),
            CheckError::FunctionNotFound(n) => write!(f, "no function named `{n}` in the file"),
            CheckError::MatchNotFound { function, scrutinee } => {
                write!(f, "no `match {scrutinee} {{ … }}` inside `{function}`")
            }
            CheckError::AmbiguousMatch { function, scrutinee, lines } => write!(
                f,
                "`match {scrutinee}` occurs {} times inside `{function}` (lines {lines:?}); \
                 refusing to guess which one is the dispatcher",
                lines.len()
            ),
            CheckError::UnsupportedPattern { line, reason } => write!(
                f,
                "line {line}: cannot classify this arm's pattern ({reason}). The checker fails \
                 closed rather than skip an arm it cannot see; extend `classify_pat` if the \
                 pattern is intentional"
            ),
        }
    }
}

/// Analyse `source`: find `fn <function>`, take the single `match <scrutinee>` inside it, and check
/// its arms.
pub fn analyze(source: &str, function: &str, scrutinee: &str) -> Result<Analysis, CheckError> {
    let file = syn::parse_file(source).map_err(|e| CheckError::Parse(e.to_string()))?;

    let body = file
        .items
        .iter()
        .find_map(|item| match item {
            syn::Item::Fn(f) if f.sig.ident == function => Some(&f.block),
            _ => None,
        })
        .ok_or_else(|| CheckError::FunctionNotFound(function.to_string()))?;

    let mut found: Vec<&syn::ExprMatch> = Vec::new();
    for stmt in &body.stmts {
        collect_stmt(stmt, scrutinee, &mut found);
    }
    let m = match found.len() {
        0 => {
            return Err(CheckError::MatchNotFound {
                function: function.to_string(),
                scrutinee: scrutinee.to_string(),
            })
        }
        1 => found[0],
        _ => {
            return Err(CheckError::AmbiguousMatch {
                function: function.to_string(),
                scrutinee: scrutinee.to_string(),
                lines: found.iter().map(|m| m.span().start().line).collect(),
            })
        }
    };

    let mut arms = Vec::with_capacity(m.arms.len());
    for arm in &m.arms {
        let line = arm.pat.span().start().line;
        let mut numbers = Vec::new();
        let catch_all = classify_pat(&arm.pat, line, &mut numbers)?;
        arms.push(Arm { line, numbers, guarded: arm.guard.is_some(), catch_all });
    }

    let issues = find_issues(&arms);
    Ok(Analysis { arms, issues })
}

/// The shadowing rules, separated from parsing so they can be tested on hand-built arm lists.
pub fn find_issues(arms: &[Arm]) -> Vec<Issue> {
    let mut issues = Vec::new();
    let mut claimed: BTreeMap<u64, usize> = BTreeMap::new();
    let mut catch_all: Option<usize> = None;

    for arm in arms {
        if let Some(catch_line) = catch_all {
            issues.push(Issue::AfterCatchAll { catch_line, dead_line: arm.line });
            continue;
        }
        let mut in_this_arm: Vec<u64> = Vec::new();
        for &n in &arm.numbers {
            if let Some(&first_line) = claimed.get(&n) {
                issues.push(Issue::Shadowed { number: n, first_line, dead_line: arm.line });
            } else if in_this_arm.contains(&n) {
                // `7 | 7`: the second alternative can never be the one that matches.
                issues.push(Issue::Shadowed { number: n, first_line: arm.line, dead_line: arm.line });
            }
            in_this_arm.push(n);
        }
        if !arm.guarded {
            if arm.catch_all {
                catch_all = Some(arm.line);
            }
            for &n in &arm.numbers {
                claimed.entry(n).or_insert(arm.line);
            }
        }
    }
    issues
}

/// Returns `Ok(true)` for a catch-all pattern; pushes matched numbers otherwise.
fn classify_pat(pat: &Pat, line: usize, out: &mut Vec<u64>) -> Result<bool, CheckError> {
    let unsupported = |reason: &str| CheckError::UnsupportedPattern { line, reason: reason.into() };
    match pat {
        Pat::Lit(ExprLit { lit: Lit::Int(i), .. }) => {
            out.push(i.base10_parse::<u64>().map_err(|e| unsupported(&e.to_string()))?);
            Ok(false)
        }
        Pat::Or(or) => {
            let mut any_catch_all = false;
            for case in &or.cases {
                any_catch_all |= classify_pat(case, line, out)?;
            }
            Ok(any_catch_all)
        }
        Pat::Paren(p) => classify_pat(&p.pat, line, out),
        Pat::Range(r) => {
            expand_range(r, line, out)?;
            Ok(false)
        }
        Pat::Wild(_) => Ok(true),
        // A bare identifier is either a binding (matches everything, like `_`) or a CONSTANT.
        // Syntax cannot tell them apart, and only name resolution can. Rust convention decides:
        // an UPPER_CASE name is a constant whose value a parser cannot see, so it fails closed. A
        // lower-case name is a binding, so it is a catch-all.
        Pat::Ident(id) if id.subpat.is_none() && id.by_ref.is_none() => {
            let name = id.ident.to_string();
            if name.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
                Err(unsupported(&format!(
                    "`{name}` looks like a named constant; its value is not visible to a parser"
                )))
            } else {
                Ok(true)
            }
        }
        Pat::Ident(_) => Err(unsupported("binding with a sub-pattern (`x @ …`)")),
        Pat::Lit(_) => Err(unsupported("non-integer literal")),
        Pat::Path(_) => Err(unsupported("named constant: its value is not visible to a parser")),
        _ => Err(unsupported("pattern kind not used by the dispatcher")),
    }
}

fn expand_range(r: &ExprRange, line: usize, out: &mut Vec<u64>) -> Result<(), CheckError> {
    let unsupported = |reason: &str| CheckError::UnsupportedPattern { line, reason: reason.into() };
    let bound = |e: &Option<Box<Expr>>| -> Result<u64, CheckError> {
        match e.as_deref() {
            Some(Expr::Lit(ExprLit { lit: Lit::Int(i), .. })) => {
                i.base10_parse::<u64>().map_err(|e| unsupported(&e.to_string()))
            }
            Some(_) => Err(unsupported("range bound is not an integer literal")),
            None => Err(unsupported("open-ended range")),
        }
    };
    let lo = bound(&r.start)?;
    let hi_incl = match r.limits {
        RangeLimits::Closed(_) => bound(&r.end)?,
        RangeLimits::HalfOpen(_) => bound(&r.end)?
            .checked_sub(1)
            .ok_or_else(|| unsupported("empty range"))?,
    };
    if hi_incl < lo {
        return Err(unsupported("empty range"));
    }
    if hi_incl - lo >= MAX_RANGE_WIDTH {
        return Err(unsupported("range wider than MAX_RANGE_WIDTH"));
    }
    out.extend(lo..=hi_incl);
    Ok(())
}

fn collect_stmt<'a>(stmt: &'a syn::Stmt, scrutinee: &str, out: &mut Vec<&'a syn::ExprMatch>) {
    match stmt {
        syn::Stmt::Expr(e, _) => collect_expr(e, scrutinee, out),
        syn::Stmt::Local(l) => {
            if let Some(init) = &l.init {
                collect_expr(&init.expr, scrutinee, out);
            }
        }
        _ => {}
    }
}

/// Finds `match <scrutinee>` expressions. It descends through blocks, `unsafe`, `if`, loops and match
/// arm bodies, but does **not** descend into a matching match's own arms. Multiplexed sub-dispatch
/// (`match op { … }` inside an arm) uses other scrutinees, but a `match id` nested inside the
/// dispatcher would be a different match, not more arms of this one.
fn collect_expr<'a>(e: &'a Expr, scrutinee: &str, out: &mut Vec<&'a syn::ExprMatch>) {
    match e {
        Expr::Match(m) => {
            let is_target = matches!(&*m.expr, Expr::Path(p)
                if p.qself.is_none() && p.path.is_ident(scrutinee));
            if is_target {
                out.push(m);
            }
            collect_expr(&m.expr, scrutinee, out);
            if !is_target {
                for arm in &m.arms {
                    collect_expr(&arm.body, scrutinee, out);
                }
            }
        }
        Expr::Block(b) => b.block.stmts.iter().for_each(|s| collect_stmt(s, scrutinee, out)),
        Expr::Unsafe(u) => u.block.stmts.iter().for_each(|s| collect_stmt(s, scrutinee, out)),
        Expr::If(i) => {
            i.then_branch.stmts.iter().for_each(|s| collect_stmt(s, scrutinee, out));
            if let Some((_, els)) = &i.else_branch {
                collect_expr(els, scrutinee, out);
            }
        }
        Expr::Loop(l) => l.body.stmts.iter().for_each(|s| collect_stmt(s, scrutinee, out)),
        Expr::While(w) => w.body.stmts.iter().for_each(|s| collect_stmt(s, scrutinee, out)),
        Expr::ForLoop(f) => f.body.stmts.iter().for_each(|s| collect_stmt(s, scrutinee, out)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src(arms: &str) -> String {
        format!("fn dispatch(id: u64) {{\n    match id {{\n{arms}\n    }}\n}}\n")
    }
    fn run(arms: &str) -> Result<Analysis, CheckError> {
        analyze(&src(arms), "dispatch", "id")
    }

    #[test]
    fn clean_table_passes() {
        let a = run("        0 => {}\n        1 | 2 => {}\n        500..=502 => {}\n        _ => {}").unwrap();
        assert!(a.issues.is_empty(), "{:?}", a.issues);
        assert_eq!(a.numbered_unguarded(), 3);
        assert_eq!(a.catch_alls(), 1);
        assert_eq!(a.table().len(), 6);
    }

    #[test]
    fn simple_duplicate_is_reported_with_both_lines() {
        // The historical bug: a `10 => { rax = 0 }` stub above the real mprotect.
        let a = run("        10 => {}\n        11 => {}\n        10 => {}").unwrap();
        assert_eq!(a.issues, vec![Issue::Shadowed { number: 10, first_line: 3, dead_line: 5 }]);
    }

    #[test]
    fn duplicate_inside_or_pattern_is_reported() {
        let a = run("        22 | 293 => {}\n        293 => {}").unwrap();
        assert_eq!(a.issues, vec![Issue::Shadowed { number: 293, first_line: 3, dead_line: 4 }]);
    }

    #[test]
    fn repeated_number_within_one_arm_is_reported() {
        let a = run("        7 | 7 => {}").unwrap();
        assert_eq!(a.issues, vec![Issue::Shadowed { number: 7, first_line: 3, dead_line: 3 }]);
    }

    #[test]
    fn range_overlap_is_reported() {
        let a = run("        500..=505 => {}\n        503 => {}").unwrap();
        assert_eq!(a.issues, vec![Issue::Shadowed { number: 503, first_line: 3, dead_line: 4 }]);
    }

    #[test]
    fn half_open_range_excludes_its_end() {
        let a = run("        500..503 => {}\n        503 => {}").unwrap();
        assert!(a.issues.is_empty(), "{:?}", a.issues);
    }

    #[test]
    fn guarded_arm_before_unguarded_is_the_intended_pattern() {
        // Exactly the kernel's `502 if screen_is_claimed() => …` followed by `502 => …`.
        let a = run("        502 if claimed() => {}\n        502 => {}").unwrap();
        assert!(a.issues.is_empty(), "{:?}", a.issues);
        assert_eq!(a.guarded(), 1);
    }

    #[test]
    fn guarded_arm_after_unguarded_is_dead() {
        let a = run("        502 => {}\n        502 if claimed() => {}").unwrap();
        assert_eq!(a.issues, vec![Issue::Shadowed { number: 502, first_line: 3, dead_line: 4 }]);
    }

    #[test]
    fn arms_after_a_catch_all_are_dead() {
        let a = run("        _ => {}\n        5 => {}").unwrap();
        assert_eq!(a.issues, vec![Issue::AfterCatchAll { catch_line: 3, dead_line: 4 }]);
        let b = run("        other => {}\n        5 => {}").unwrap();
        assert_eq!(b.issues, vec![Issue::AfterCatchAll { catch_line: 3, dead_line: 4 }]);
    }

    #[test]
    fn guarded_catch_all_is_not_a_catch_all() {
        let a = run("        n if n > 1000 => {}\n        5 => {}").unwrap();
        assert!(a.issues.is_empty(), "{:?}", a.issues);
    }

    #[test]
    fn hex_and_underscore_literals_normalise() {
        let a = run("        0x10 => {}\n        1_6 => {}").unwrap();
        assert_eq!(a.issues, vec![Issue::Shadowed { number: 16, first_line: 3, dead_line: 4 }]);
    }

    #[test]
    fn named_constant_fails_closed() {
        let e = run("        SYS_READ => {}").unwrap_err();
        assert!(matches!(e, CheckError::UnsupportedPattern { line: 3, .. }), "{e:?}");
    }

    #[test]
    fn oversized_range_fails_closed() {
        let e = run("        0..=100000 => {}").unwrap_err();
        assert!(matches!(e, CheckError::UnsupportedPattern { .. }), "{e:?}");
    }

    #[test]
    fn missing_function_and_match_are_errors_not_passes() {
        let s = src("        0 => {}");
        assert_eq!(analyze(&s, "nope", "id").unwrap_err(), CheckError::FunctionNotFound("nope".into()));
        assert!(matches!(analyze(&s, "dispatch", "op").unwrap_err(), CheckError::MatchNotFound { .. }));
    }

    #[test]
    fn match_inside_unsafe_or_let_is_found() {
        let s = "fn dispatch(id: u64) { unsafe { let _r = match id { 1 => 0, 1 => 1, _ => 2 }; } }";
        let a = analyze(s, "dispatch", "id").unwrap();
        assert_eq!(a.issues.len(), 1);
    }

    #[test]
    fn two_target_matches_are_ambiguous() {
        let s = "fn dispatch(id: u64) { match id { _ => {} } match id { _ => {} } }";
        assert!(matches!(analyze(s, "dispatch", "id").unwrap_err(), CheckError::AmbiguousMatch { .. }));
    }

    #[test]
    fn nested_sub_dispatch_with_other_scrutinee_is_ignored() {
        let s = "fn dispatch(id: u64, op: u64) { match id { 9 => match op { 1 => {} 1 => {} _ => {} }, _ => {} } }";
        let a = analyze(s, "dispatch", "id").unwrap();
        assert!(a.issues.is_empty(), "{:?}", a.issues);
    }
}
