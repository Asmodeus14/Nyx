//! L3 gate: a Rust staticlib (std, threads, panics, heap) called from C++, linked by nyx-clang++ —
//! the way Ladybird's CMake links its Rust crates (LibJS, LibWeb, LibGfx, ...).

use std::sync::{Arc, Mutex};

/// Sum 1..=n across 4 std threads.
#[no_mangle]
pub extern "C" fn rust_threaded_sum(n: u64) -> u64 {
    let total = Arc::new(Mutex::new(0u64));
    let handles: Vec<_> = (0..4u64)
        .map(|t| {
            let total = Arc::clone(&total);
            std::thread::spawn(move || {
                let s: u64 = (1..=n).filter(|i| i % 4 == t).sum();
                *total.lock().unwrap() += s;
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let v = *total.lock().unwrap();
    v
}

/// A panic inside Rust, caught inside Rust (unwinding through Rust frames with the shared unwinder).
#[no_mangle]
pub extern "C" fn rust_caught_panic() -> i32 {
    std::panic::set_hook(Box::new(|_| {}));
    match std::panic::catch_unwind(|| {
        let v: Vec<i32> = Vec::new();
        v[3]
    }) {
        Ok(_) => 0,
        Err(_) => 1,
    }
}

/// Heap + formatting + a String handed back across FFI (caller frees with rust_free_string).
#[no_mangle]
pub extern "C" fn rust_greeting(x: i32) -> *mut std::ffi::c_char {
    let s = format!("hello from rust, x={x}, {}", std::env::consts::OS);
    std::ffi::CString::new(s).unwrap().into_raw()
}

#[no_mangle]
pub extern "C" fn rust_free_string(p: *mut std::ffi::c_char) {
    if !p.is_null() {
        unsafe { drop(std::ffi::CString::from_raw(p)) };
    }
}
