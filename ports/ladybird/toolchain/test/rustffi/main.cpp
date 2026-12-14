// L3 gate driver: C++ (libc++) calling into a Rust staticlib, both through the Nyx toolchain.
#include <cstdio>
#include <cstring>
#include <stdexcept>
#include <string>

extern "C" {
unsigned long long rust_threaded_sum(unsigned long long n);
int rust_caught_panic();
char* rust_greeting(int x);
void rust_free_string(char*);
}

static int failures;
static void check(bool ok, char const* what)
{
    std::printf("  %s  %s\n", ok ? "ok  " : "FAIL", what);
    std::fflush(stdout);
    if (!ok)
        failures++;
}

int main()
{
    std::printf("rustffi: Rust (x86_64-unknown-linux-musl staticlib) called from C++\n");
    check(rust_threaded_sum(1000) == 500500, "Rust std threads: sum 1..1000 over 4 threads");
    check(rust_caught_panic() == 1, "a Rust panic is caught by catch_unwind");
    char* g = rust_greeting(7);
    check(g && std::strncmp(g, "hello from rust, x=7, linux", 27) == 0, "Rust heap String across FFI");
    if (g)
        std::printf("        %s\n", g);
    rust_free_string(g);
    bool cpp_ok = false;
    try {
        throw std::runtime_error("after rust");
    } catch (std::exception const& e) {
        cpp_ok = std::string(e.what()) == "after rust";
    }
    check(cpp_ok, "C++ exceptions still work in the same binary");
    std::printf("rustffi: %s (%d failure%s)\n", failures ? "FAILED" : "ALL PASSED", failures, failures == 1 ? "" : "s");
    return failures ? 1 : 0;
}
