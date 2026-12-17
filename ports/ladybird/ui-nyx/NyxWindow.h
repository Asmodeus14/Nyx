/*
 * Ladybird on Nyx — a Meridian window, driven from Ladybird's event loop.
 *
 * Nyx windows are not file descriptors. The app asks the window server (pid 4) for a window over
 * Nyx's native IPC (syscalls 530–533), draws into a shared-memory buffer, and receives mouse, key,
 * scroll, resize and close events as 32-byte IPC messages. Two Nyx facts shape this class:
 *
 *   1. IPC mailboxes belong to THREADS, and the window server answers the sending thread's own id.
 *      Whichever thread sends MSG_REQ_WINDOW receives every event for that window, and every later
 *      flush must come from it too. So one dedicated window thread owns the window for its life.
 *   2. Ladybird's event loop waits on file descriptors. The window thread therefore forwards each
 *      message into a pipe, which the main thread watches with a Core::Notifier.
 *
 * Drawing happens on the main thread straight into the shared pixels; it then marks the window
 * dirty, and the window thread sends the flush (within one 16 ms wait at most).
 *
 * Resize (stage 2) follows the window server's SHM handshake (libs/gui/src/app.rs): the main thread
 * allocates a buffer of the new size and switches to it; the window thread announces it with
 * MSG_WINDOW_UPDATE_SHM instead of the next flush, and destroys the old buffer only when the server
 * answers MSG_SHM_RELEASED (it may still be reading it until then). MSG_SHM_RELEASED is handled on
 * the window thread and never forwarded.
 */

#pragma once

#include <atomic>
#include <mutex>
#include <pthread.h>
#include <vector>
#include <stdint.h>
#include <string.h>

namespace Nyx {

// Mirrors libs/api/src/lib.rs (the Rust side is the source of truth).
enum : uint64_t {
    MSG_REQ_WINDOW = 1,
    MSG_WINDOW_CREATED = 2,
    MSG_FLUSH_WINDOW = 3,
    MSG_KEY_EVENT = 4,
    MSG_MOUSE_EVENT = 5,
    MSG_WINDOW_CLOSE = 6,
    MSG_WINDOW_RESIZED = 7,
    MSG_WINDOW_UPDATE_SHM = 8,
    MSG_SCROLL = 9,
    MSG_SHM_RELEASED = 10,
    MSG_MOUSE_MOVE = 11,
    MSG_MOUSE_LEAVE = 12,
    MSG_THEME_CHANGED = 13,
    MSG_SCROLL_DELTA = 15, // data1 = i64 pixels, positive scrolls toward the end
};

// libs/api WIN_FLAG_SCROLL_DELTA: we scroll ourselves (WebContent owns the page's scroll position),
// so the shell draws no scrollbar and sends touchpad scrolling as MSG_SCROLL_DELTA.
static constexpr uint32_t WIN_FLAG_SCROLL_DELTA = 4;

struct IpcMessage {
    uint64_t sender_pid;
    uint64_t msg_type;
    uint64_t data1;
    uint64_t data2;
};

// libs/api WindowHeader: exactly one page, so the pixels after it are page-aligned.
struct WindowHeader {
    uint32_t magic;
    int32_t requested_x;
    int32_t requested_y;
    uint32_t width;
    uint32_t height;
    uint32_t flags;
    uint32_t content_h;
    uint32_t scroll_off;
    char title[64];
    char icon[96];
    char context[64];
    uint32_t dirty;
    uint8_t pad[4096 - 260];
};
static_assert(sizeof(WindowHeader) == 4096);

class Window {
public:
    // Starts the window thread, which creates the window and blocks until the server confirms it.
    // Returns nullptr if the window server refused. `width` is rounded down to a multiple of 16
    // (the GPU compositor's pitch requirement).
    static Window* create(uint32_t width, uint32_t height, char const* title);

    // Read end of the event pipe: each read yields whole IpcMessage records.
    int event_fd() const { return m_event_pipe[0]; }

    uint32_t width() const { return m_header->width; }
    uint32_t height() const { return m_header->height; }
    uint32_t* pixels() const { return m_pixels; }

    // Ask the window thread to flush the shared pixels to the screen.
    void mark_dirty() { m_dirty.store(true, std::memory_order_release); }

    // Main thread: the caption's live context (the shell draws "name · context"). UTF-8, cut to the
    // header's 63 bytes on a character boundary — a split codepoint would make the shell drop it.
    void set_context(char const* utf8, size_t length)
    {
        size_t n = length < sizeof(m_header->context) - 1 ? length : sizeof(m_header->context) - 1;
        while (n > 0 && n < length && (static_cast<unsigned char>(utf8[n]) & 0xC0) == 0x80)
            --n;
        memset(m_header->context, 0, sizeof(m_header->context));
        memcpy(m_header->context, utf8, n);
        mark_dirty();
    }

    // Main thread: switch to a fresh buffer of `width` x `height` (as the server sent it in
    // MSG_WINDOW_RESIZED). The old picture is kept top-left, the rest is white, until the next frame.
    // False (and nothing changed) if the buffer could not be allocated.
    bool resize(uint32_t width, uint32_t height);

private:
    Window() = default;
    static void* thread_main(void*);
    void run();
    void flush_or_swap();
    void retire(uint64_t shm_id);

    WindowHeader* m_header { nullptr };
    uint32_t* m_pixels { nullptr };
    uint64_t m_shm_id { 0 };
    int m_event_pipe[2] { -1, -1 };
    std::atomic<bool> m_dirty { false };
    std::atomic<int> m_state { 0 }; // 0 starting, 1 created, -1 failed
    uint32_t m_req_width { 0 };
    uint32_t m_req_height { 0 };
    char m_title[64] {};
    pthread_t m_thread {};

    // Shared between the main thread (resize) and the window thread (announce, retire).
    struct Buffer {
        uint64_t id;
        void* base;
    };
    std::mutex m_swap_lock;
    uint64_t m_pending_swap { 0 };   // new buffer not yet announced to the server (0 = none)
    std::vector<Buffer> m_retiring;  // announced away from; destroyed on MSG_SHM_RELEASED
};

}
