/*
 * Ladybird on Nyx — the window thread. See NyxWindow.h.
 */

#include "NyxWindow.h"

#include <sched.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>

namespace Nyx {

static constexpr uint64_t COMPOSITOR_PID = 4;
static constexpr uint32_t WIN_MAGIC = 0x4E595857;
static constexpr uint64_t FRAME_BUDGET_MS = 16;

// Nyx native syscalls (libs/api/src/lib.rs). musl's syscall() passes the number straight through.
static uint64_t sys_create_shm(uint64_t size) { return (uint64_t)syscall(530, size, 0, 0, 0, 0, 0); }
static uint64_t sys_map_shm(uint64_t id) { return (uint64_t)syscall(531, id, 0, 0, 0, 0, 0); }
static bool sys_ipc_send(uint64_t pid, uint64_t type, uint64_t d1, uint64_t d2) { return syscall(532, pid, type, d1, d2, 0, 0) == 1; }
static bool sys_ipc_recv_timeout(IpcMessage* m, uint64_t ms) { return syscall(533, m, 2, ms, 0, 0, 0) == 1; }
// R1: unmap our mapping at `base` and free the frames. Only once the server no longer maps it.
static bool sys_destroy_shm(uint64_t id, void* base) { return syscall(539, id, (uint64_t)base, 0, 0, 0, 0) == 1; }

Window* Window::create(uint32_t width, uint32_t height, char const* title)
{
    auto* w = new Window;
    w->m_req_width = width & ~15u;
    w->m_req_height = height;
    strncpy(w->m_title, title, sizeof(w->m_title) - 1);
    if (pipe(w->m_event_pipe) != 0) {
        delete w;
        return nullptr;
    }
    if (pthread_create(&w->m_thread, nullptr, &Window::thread_main, w) != 0) {
        delete w;
        return nullptr;
    }
    // Creation is a handful of IPC round trips; wait for it so callers get a usable window.
    while (w->m_state.load(std::memory_order_acquire) == 0)
        sched_yield();
    if (w->m_state.load() < 0)
        return nullptr; // the thread has exited; the object is deliberately leaked (tiny, once)
    return w;
}

bool Window::resize(uint32_t width, uint32_t height)
{
    width &= ~15u;
    if (width == 0 || height == 0 || (width == m_header->width && height == m_header->height))
        return false;
    uint64_t size = sizeof(WindowHeader) + uint64_t(width) * height * 4;
    uint64_t id = sys_create_shm(size);
    if (id == 0)
        return false;
    auto* base = reinterpret_cast<uint8_t*>(sys_map_shm(id));
    auto* header = reinterpret_cast<WindowHeader*>(base);
    auto* pixels = reinterpret_cast<uint32_t*>(base + sizeof(WindowHeader));

    // Same title/icon/context/flags as before; only the size changes.
    memcpy(header, m_header, sizeof(WindowHeader));
    header->width = width;
    header->height = height;
    uint32_t const old_w = m_header->width, old_h = m_header->height;
    for (uint32_t y = 0; y < height; ++y) {
        uint32_t* row = pixels + size_t(y) * width;
        uint32_t keep = y < old_h ? (width < old_w ? width : old_w) : 0;
        if (keep)
            memcpy(row, m_pixels + size_t(y) * old_w, size_t(keep) * 4);
        for (uint32_t x = keep; x < width; ++x)
            row[x] = 0xFFFFFFFF;
    }

    Buffer old { m_shm_id, m_header };
    {
        std::lock_guard guard(m_swap_lock);
        m_header = header;
        m_pixels = pixels;
        m_shm_id = id;
        if (m_pending_swap) {
            // Two resizes before the window thread got to announce the first: the server never saw
            // that buffer, so it is ours alone and can go now.
            sys_destroy_shm(old.id, old.base);
        } else {
            m_retiring.push_back(old);
        }
        m_pending_swap = id;
    }
    mark_dirty();
    return true;
}

// Window thread: publish the main thread's latest drawing.
void Window::flush_or_swap()
{
    uint64_t swap;
    {
        std::lock_guard guard(m_swap_lock);
        swap = m_pending_swap;
        m_pending_swap = 0;
    }
    if (swap)
        sys_ipc_send(COMPOSITOR_PID, MSG_WINDOW_UPDATE_SHM, swap, 0);
    else
        sys_ipc_send(COMPOSITOR_PID, MSG_FLUSH_WINDOW, 0, 0);
}

// Window thread: the server has unmapped `shm_id`; it is single-owner again.
void Window::retire(uint64_t shm_id)
{
    std::lock_guard guard(m_swap_lock);
    for (size_t i = 0; i < m_retiring.size(); ++i) {
        if (m_retiring[i].id == shm_id) {
            sys_destroy_shm(m_retiring[i].id, m_retiring[i].base);
            m_retiring.erase(m_retiring.begin() + i);
            return;
        }
    }
}

void* Window::thread_main(void* self)
{
    static_cast<Window*>(self)->run();
    return nullptr;
}

void Window::run()
{
    uint64_t size = sizeof(WindowHeader) + uint64_t(m_req_width) * m_req_height * 4;
    m_shm_id = sys_create_shm(size);
    if (m_shm_id == 0) {
        m_state.store(-1, std::memory_order_release);
        return;
    }
    auto* base = reinterpret_cast<uint8_t*>(sys_map_shm(m_shm_id));
    m_header = reinterpret_cast<WindowHeader*>(base);
    m_header->magic = WIN_MAGIC;
    m_header->requested_x = -1;
    m_header->requested_y = -1;
    m_header->width = m_req_width;
    m_header->height = m_req_height;
    m_header->flags = WIN_FLAG_SCROLL_DELTA;
    memcpy(m_header->title, m_title, sizeof(m_title));
    // The shell maps a window to its dock slot by the DIRECTORY of the icon path it declares, so
    // this is what makes the dock's Ladybird glyph show as running (apps/shell APPS row).
    static constexpr char icon[] = "/mnt/nvme/ladybird/icon.png";
    memcpy(m_header->icon, icon, sizeof(icon));
    m_pixels = reinterpret_cast<uint32_t*>(base + sizeof(WindowHeader));
    // An opaque white page until Ladybird's first frame arrives.
    for (uint64_t i = 0; i < uint64_t(m_req_width) * m_req_height; ++i)
        m_pixels[i] = 0xFFFFFFFF;

    if (!sys_ipc_send(COMPOSITOR_PID, MSG_REQ_WINDOW, m_shm_id, 0)) {
        m_state.store(-1, std::memory_order_release);
        return;
    }
    IpcMessage msg {};
    for (;;) {
        if (sys_ipc_recv_timeout(&msg, 1000) && msg.msg_type == MSG_WINDOW_CREATED)
            break;
    }
    m_state.store(1, std::memory_order_release);

    // Forward every message; flush whenever the main thread has drawn. The timed wait is what lets
    // a flush go out within a frame even when no event arrives.
    for (;;) {
        if (sys_ipc_recv_timeout(&msg, FRAME_BUDGET_MS)) {
            if (msg.msg_type == MSG_SHM_RELEASED) {
                retire(msg.data1);
                continue;
            }
            // A full pipe would mean the main thread has stopped reading; dropping is better than
            // blocking the only thread that can flush.
            (void)!write(m_event_pipe[1], &msg, sizeof(msg));
            if (msg.msg_type == MSG_WINDOW_CLOSE)
                return;
        }
        if (m_dirty.exchange(false, std::memory_order_acq_rel))
            flush_or_swap();
    }
}

}
