//! `nyx-syscheck`: fail if two arms of the kernel's syscall dispatcher claim the same number.
//!
//! ```text
//! cargo run -q -p nyx-syscheck --locked                 # check the kernel dispatcher
//! cargo run -q -p nyx-syscheck --locked -- --list       # also print number -> line(s)
//! cargo run -q -p nyx-syscheck -- --file X.rs --function f --scrutinee id
//! ```
//!
//! Exit status:
//! - 0 means no conflicts.
//! - 1 means conflicts were found. Each one is printed with both lines.
//! - 2 means the check could not run: unreadable file, missing function or match, or an arm pattern
//!   the checker cannot classify. That is deliberately distinct from 0.

use std::path::PathBuf;
use std::process::ExitCode;

use nyx_syscheck::analyze;

const DEFAULT_FILE: &str = "nyx-kernel/src/interrupts.rs";
const DEFAULT_FUNCTION: &str = "syscall_dispatch_inner";
const DEFAULT_SCRUTINEE: &str = "id";

fn main() -> ExitCode {
    let mut file: Option<PathBuf> = None;
    let mut function = DEFAULT_FUNCTION.to_string();
    let mut scrutinee = DEFAULT_SCRUTINEE.to_string();
    let mut list = false;

    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut value = |flag: &str| {
            args.next().unwrap_or_else(|| {
                eprintln!("[syscheck] {flag} needs a value");
                std::process::exit(2)
            })
        };
        match a.as_str() {
            "--file" => file = Some(PathBuf::from(value("--file"))),
            "--function" => function = value("--function"),
            "--scrutinee" => scrutinee = value("--scrutinee"),
            "--list" => list = true,
            "-h" | "--help" => {
                println!(
                    "usage: nyx-syscheck [--file PATH] [--function NAME] [--scrutinee NAME] [--list]\n\
                     defaults: {DEFAULT_FILE} :: {DEFAULT_FUNCTION}, match {DEFAULT_SCRUTINEE}"
                );
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("[syscheck] unknown argument `{other}` (try --help)");
                return ExitCode::from(2);
            }
        }
    }

    // Default path is resolved from this crate's location, not the cwd, so the check works when run
    // from any directory.
    let path = file.unwrap_or_else(|| {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..").join(DEFAULT_FILE)
    });
    let path = std::fs::canonicalize(&path).unwrap_or(path);
    let shown = path.display().to_string().replace('\\', "/");

    let source = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[syscheck] ✗ cannot read {shown}: {e}");
            return ExitCode::from(2);
        }
    };

    let analysis = match analyze(&source, &function, &scrutinee) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("[syscheck] ✗ {shown}: {e}");
            return ExitCode::from(2);
        }
    };

    let table = analysis.table();
    println!("[syscheck] {shown} :: fn {function}, match {scrutinee}");
    println!(
        "[syscheck] {} arms: {} unguarded numbered, {} guarded, {} catch-all; {} distinct syscall numbers",
        analysis.arms.len(),
        analysis.numbered_unguarded(),
        analysis.guarded(),
        analysis.catch_alls(),
        table.len()
    );

    if list {
        for (n, lines) in &table {
            let l: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
            println!("  {n:>5}  line {}", l.join(", "));
        }
    }

    if analysis.issues.is_empty() {
        println!("[syscheck] ✓ no shadowed or unreachable arms");
        ExitCode::SUCCESS
    } else {
        eprintln!("[syscheck] ✗ {} conflict(s) in {shown}:", analysis.issues.len());
        for issue in &analysis.issues {
            eprintln!("  {shown}: {issue}");
        }
        ExitCode::from(1)
    }
}
