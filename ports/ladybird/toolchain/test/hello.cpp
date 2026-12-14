// Gate for the Nyx cross toolchain (L2): C++ that a Ladybird process cannot live without —
// exceptions across frames, threads with a condition variable, static constructors/destructors,
// thread_local, iostream-free formatting, and a heap. Prints one PASS/FAIL line per check and a
// summary in the `probes` format.
#include <atomic>
#include <condition_variable>
#include <cstdio>
#include <memory>
#include <mutex>
#include <stdexcept>
#include <string>
#include <thread>
#include <vector>

static int failures;
static void check(bool ok, const char* what)
{
    std::printf("  %s  %s\n", ok ? "ok  " : "FAIL", what);
    std::fflush(stdout);
    if (!ok)
        failures++;
}

struct Global {
    int value = 42;
    Global() { value = 7; }
};
static Global g;
thread_local int tls_counter = 100;

[[gnu::noinline]] static void thrower(int depth)
{
    if (depth == 0)
        throw std::runtime_error("deep");
    thrower(depth - 1);
}

int main()
{
    std::printf("nyxtc: clang 21 + musl + libc++ toolchain\n");
    check(g.value == 7, "static constructor ran");

    bool caught = false;
    try {
        thrower(8);
    } catch (std::exception const& e) {
        caught = std::string(e.what()) == "deep";
    }
    check(caught, "exception thrown 8 frames down is caught with its message");

    std::mutex m;
    std::condition_variable cv;
    bool ready = false;
    std::atomic<int> sum { 0 };
    std::vector<std::thread> ts;
    for (int i = 0; i < 4; i++)
        ts.emplace_back([&, i] {
            tls_counter += i;
            sum += tls_counter;
            std::unique_lock lock(m);
            cv.wait(lock, [&] { return ready; });
        });
    {
        std::lock_guard lock(m);
        ready = true;
    }
    cv.notify_all();
    for (auto& t : ts)
        t.join();
    check(sum == 406, "4 threads, each with its own thread_local, joined after a condvar");
    check(tls_counter == 100, "main thread's thread_local untouched");

    auto v = std::make_unique<std::vector<std::string>>();
    for (int i = 0; i < 1000; i++)
        v->push_back(std::to_string(i));
    check(v->size() == 1000 && (*v)[999] == "999", "heap: 1000 strings");

    std::printf("nyxtc: %s (%d failure%s)\n", failures ? "FAILED" : "ALL PASSED", failures, failures == 1 ? "" : "s");
    return failures ? 1 : 0;
}
