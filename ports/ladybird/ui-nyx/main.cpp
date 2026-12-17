/*
 * Ladybird on Nyx — the front-end.
 *
 * Stage 1: open a Meridian window, load the URL given on the command line, and show every frame
 * WebContent paints. Stage 2: window events reach Ladybird's event loop — a resize re-lays the page
 * out at the new size, and closing the window quits (taking the helper processes with it). Stage 3:
 * mouse, keyboard and scroll reach the page. Stage 4: a toolbar (back, forward, reload, address
 * field; F3 reload, F4 address), the page title in the caption, and a window sized to the screen.
 * Ladybird's own WebView::HeadlessWebView already does everything a front-end
 * must (dialogs, child views, window-geometry requests); NyxWebView adds only the part a headless
 * view leaves out: getting the painted frame onto a screen.
 *
 *   ladybird [url]        (default: about:blank)
 */

#include "NyxWindow.h"
#include "Toolbar.h"

#include <AK/LexicalPath.h>
#include <LibCore/EventLoop.h>
#include <LibCore/Notifier.h>
#include <LibGfx/Bitmap.h>
#include <LibGfx/SharedImageBuffer.h>
#include <LibGfx/SystemTheme.h>
#include <AK/Time.h>
#include <LibMain/Main.h>
#include <LibWeb/Page/InputEvent.h>
#include <LibWeb/UIEvents/KeyCode.h>
#include <LibWeb/UIEvents/MouseButton.h>
#include <LibWebView/Application.h>
#include <LibWebView/HeadlessWebView.h>
#include <LibWebView/Menu.h>
#include <LibWebView/SearchEngine.h>
#include <LibWebView/Settings.h>
#include <LibWebView/URL.h>
#include <LibURL/URL.h>
#include <sys/syscall.h>
#include <LibWebView/Utilities.h>
#include <fcntl.h>
#include <string.h>
#include <unistd.h>

namespace Ladybird {

class Application final : public WebView::Application {
    WEB_VIEW_APPLICATION(Application)

public:
    explicit Application(Optional<ByteString> ladybird_binary_path)
        : WebView::Application(move(ladybird_binary_path))
    {
    }

    // One window, one process: no single-instance coordination with an existing browser yet.
    virtual bool should_coordinate_browser_process() const override { return false; }
};

class NyxWebView final : public WebView::HeadlessWebView {
public:
    static NonnullOwnPtr<NyxWebView> create(Core::AnonymousBuffer theme, Nyx::Window& window)
    {
        auto view = adopt_own(*new NyxWebView(move(theme), window));
        view->initialize_client(CreateNewClient::Yes);
        view->draw_toolbar();
        return view;
    }

private:
    static constexpr int TB = Nyx::Toolbar::HEIGHT;

    // The page gets the window below the toolbar.
    static Web::DevicePixelSize page_size(Nyx::Window& window)
    {
        return { window.width(), window.height() > uint32_t(TB) ? window.height() - TB : 1 };
    }

    NyxWebView(Core::AnonymousBuffer theme, Nyx::Window& window)
        : HeadlessWebView(move(theme), page_size(window))
        , m_window(window)
    {
        on_ready_to_paint = [this] { present(); };
        on_title_change = [this](auto const& title) {
            dbgln("ladybird: title \"{}\"", title);
            // The caption's context: "Ladybird · <page title>".
            auto utf8 = title.to_utf8();
            m_window.set_context(utf8.bytes_as_string_view().characters_without_null_termination(), utf8.bytes().size());
        };
        on_url_change = [this](URL::URL const& url) {
            m_toolbar.url = url.serialize().to_byte_string();
            draw_toolbar();
        };
        on_load_start = [this] {
            m_toolbar.loading = true;
            draw_toolbar();
        };
        on_load_finish = [this](auto const& url) {
            dbgln("ladybird: loaded {}", url);
            m_toolbar.loading = false;
            draw_toolbar();
        };
    }

public:
    // The window is now `width` x `height`: give the window a buffer that size and lay the page out
    // again. The old picture stays up (clipped/padded) until WebContent paints the new one.
    void resize(uint32_t width, uint32_t height)
    {
        if (!m_window.resize(width, height))
            return;
        dbgln("ladybird: resized to {}x{}", m_window.width(), m_window.height());
        m_logged_size = {};
        reset_viewport_size(page_size(m_window));
        draw_toolbar();
    }

    // ── Stage 3: input ───────────────────────────────────────────────────────────────────────────
    // The window server's protocol is coarser than the web's, so a little is synthesised here:
    //  - MSG_MOUSE_EVENT is ONE message per click (no button, no release): it becomes down + up of
    //    the primary button, with click_count 2 for a second click close in time and place (that is
    //    what selects a word).
    //  - MSG_KEY_EVENT is one character per key press (no release): it becomes KeyDown + KeyUp.
    //    Navigation keys arrive as private-use characters (libs/api `keys`).
    // Window coordinates arrive here; the page starts TB pixels down (stage 4's toolbar).

    void mouse_move(int x, int y)
    {
        if (y < TB) {
            if (!m_pointer_in_toolbar)
                mouse_leave();
            m_pointer_in_toolbar = true;
            return;
        }
        m_pointer_in_toolbar = false;
        m_pointer = { x, y - TB };
        mouse(Web::MouseEvent::Type::MouseMove, Web::UIEvents::MouseButton::None, Web::UIEvents::MouseButton::None, 0);
    }

    void mouse_leave()
    {
        mouse(Web::MouseEvent::Type::MouseLeave, Web::UIEvents::MouseButton::None, Web::UIEvents::MouseButton::None, 0);
    }

    void click(int x, int y)
    {
        if (y < TB) {
            toolbar_click(x, y);
            return;
        }
        if (m_toolbar.editing()) {
            m_toolbar.end_edit(); // clicking the page leaves the address field, as everywhere
            draw_toolbar();
        }
        y -= TB;
        auto now = MonotonicTime::now();
        bool again = m_last_click.has_value() && (now - *m_last_click).to_milliseconds() < 500
            && abs(x - m_pointer.x()) <= 4 && abs(y - m_pointer.y()) <= 4;
        m_click_count = again ? m_click_count + 1 : 1;
        m_last_click = now;
        m_pointer = { x, y };
        auto primary = Web::UIEvents::MouseButton::Primary;
        mouse(Web::MouseEvent::Type::MouseDown, primary, primary, m_click_count);
        mouse(Web::MouseEvent::Type::MouseUp, primary, Web::UIEvents::MouseButton::None, m_click_count);
        dbgln("ladybird: click at {},{} (count {})", x, y, m_click_count);
    }

    void scroll_by(i64 pixels)
    {
        Web::MouseEvent event { Web::MouseEvent::Type::MouseWheel, position(), position(),
            Web::UIEvents::MouseButton::None, Web::UIEvents::MouseButton::None, Web::UIEvents::Mod_None,
            0, double(pixels), 0, nullptr };
        enqueue_input_event(move(event));
    }

    void key(u32 c)
    {
        // Browser commands. No modifier chords exist on Nyx, so these are the classic F-keys.
        // F3/F4, not the usual F5/F6: the shell binds F5/F6 to screen brightness by default (the
        // Dell's real brightness keys never reach the OS), and a browser must not take those.
        constexpr u32 F3 = 0xE022, F4 = 0xE023;
        if (c == F3) {
            dbgln("ladybird: reload (F3)");
            reload();
            return;
        }
        if (c == F4) {
            m_toolbar.begin_edit();
            draw_toolbar();
            return;
        }
        switch (m_toolbar.key(c)) {
        case Nyx::Toolbar::KeyResult::NotMine:
            break;
        case Nyx::Toolbar::KeyResult::Navigate:
            navigate(m_toolbar.text());
            draw_toolbar();
            return;
        case Nyx::Toolbar::KeyResult::Handled:
        case Nyx::Toolbar::KeyResult::Cancel:
            draw_toolbar();
            return;
        }
        page_key(c);
    }

private:
    void toolbar_click(int x, int y)
    {
        switch (m_toolbar.hit(x, y, int(m_window.width()))) {
        case Nyx::Toolbar::Hit::Back:
            if (navigate_back_action().enabled()) {
                dbgln("ladybird: back");
                navigate_back_action().activate();
            }
            break;
        case Nyx::Toolbar::Hit::Forward:
            if (navigate_forward_action().enabled()) {
                dbgln("ladybird: forward");
                navigate_forward_action().activate();
            }
            break;
        case Nyx::Toolbar::Hit::Reload:
            dbgln("ladybird: reload");
            reload();
            break;
        case Nyx::Toolbar::Hit::Field:
            if (!m_toolbar.editing())
                m_toolbar.begin_edit();
            break;
        case Nyx::Toolbar::Hit::None:
            break;
        }
        draw_toolbar();
    }

    // Whatever was typed into the address field: a URL, a host, or words to search for.
    void navigate(ByteString const& text)
    {
        auto engine = WebView::Application::settings().search_engine();
        if (!engine.has_value()) {
            for (auto const& builtin : WebView::builtin_search_engines()) {
                if (builtin.name == "DuckDuckGo"sv) {
                    engine = builtin;
                    break;
                }
            }
        }
        auto url = WebView::sanitize_url(text, engine, WebView::AppendTLD::No);
        if (!url.has_value()) {
            dbgln("ladybird: cannot make a URL of \"{}\"", text);
            return;
        }
        dbgln("ladybird: navigate to {}", *url);
        m_toolbar.url = url->serialize().to_byte_string();
        load(*url);
    }

    void draw_toolbar()
    {
        m_toolbar.can_go_back = navigate_back_action().enabled();
        m_toolbar.can_go_forward = navigate_forward_action().enabled();
        m_toolbar.draw(m_window.pixels(), int(m_window.width()));
        m_window.mark_dirty();
    }

    void page_key(u32 c)
    {
        using namespace Web::UIEvents;
        KeyCode code = Key_Invalid;
        u32 code_point = 0;
        bool insert = false;
        auto mods = Mod_None;
        switch (c) {
        case '\n':
        case '\r':
            code = Key_Return, code_point = '\n', insert = true;
            break;
        case 0x08:
            code = Key_Backspace;
            break;
        case '\t':
            code = Key_Tab, code_point = '\t';
            break;
        case 0x1b:
            code = Key_Escape;
            break;
        case 0xE010: code = Key_Left; break;
        case 0xE011: code = Key_Right; break;
        case 0xE012: code = Key_Up; break;
        case 0xE013: code = Key_Down; break;
        case 0xE014: code = Key_Home; break;
        case 0xE015: code = Key_End; break;
        case 0xE016: code = Key_Delete; break;
        case 0xE017: code = Key_PageUp; break;
        case 0xE018: code = Key_PageDown; break;
        default:
            if (c >= 0x20 && c < 0xE000) {
                code = code_point_to_key_code(c);
                code_point = c;
                insert = true;
                if (c >= 'A' && c <= 'Z')
                    mods = Mod_Shift;
            }
            break;
        }
        if (code == Key_Invalid && code_point == 0)
            return; // other F-keys, media keys, ...: not for the page
        enqueue_input_event(Web::KeyEvent { Web::KeyEvent::Type::KeyDown, code, mods, code_point, false, insert, nullptr });
        enqueue_input_event(Web::KeyEvent { Web::KeyEvent::Type::KeyUp, code, mods, code_point, false, false, nullptr });
    }

    Web::DevicePixelPoint position() const { return { m_pointer.x(), m_pointer.y() }; }

    void mouse(Web::MouseEvent::Type type, Web::UIEvents::MouseButton button, Web::UIEvents::MouseButton buttons, int clicks)
    {
        enqueue_input_event(Web::MouseEvent { type, position(), position(), button, buttons,
            Web::UIEvents::Mod_None, 0, 0, clicks, nullptr });
    }

    // Copy WebContent's front bitmap into the window's shared pixels, below the toolbar. Both are
    // 32-bit B,G,R,A in memory (Ladybird BGRA8888/BGRx8888, Nyx 0xAARRGGBB little-endian); alpha
    // is forced opaque because the window server blends by it.
    void present()
    {
        if (!m_client_state.has_usable_bitmap || !m_client_state.front_bitmap.shared_image_buffer)
            return;
        auto bitmap = m_client_state.front_bitmap.shared_image_buffer->bitmap();
        auto painted = m_client_state.front_bitmap.last_painted_size.to_type<int>();
        int const page_h = int(m_window.height()) - TB;
        int const w = min(min(painted.width(), bitmap->width()), int(m_window.width()));
        int const h = min(min(painted.height(), bitmap->height()), page_h);
        uint32_t* dst = m_window.pixels() + size_t(TB) * m_window.width();
        for (int y = 0; y < h; ++y) {
            auto const* src = reinterpret_cast<uint32_t const*>(bitmap->scanline_u8(y));
            uint32_t* row = dst + size_t(y) * m_window.width();
            for (int x = 0; x < w; ++x)
                row[x] = src[x] | 0xFF000000u;
        }
        m_window.mark_dirty();
        // Once per size: the first frame, and the first frame after each resize (the test reads
        // these to tell a re-layout from a stretched or clipped old frame).
        if (m_logged_size != Gfx::IntSize { w, h }) {
            m_logged_size = { w, h };
            dbgln("ladybird: frame presented ({}x{})", w, h);
        }
    }

    Nyx::Window& m_window;
    Nyx::Toolbar m_toolbar;
    Gfx::IntSize m_logged_size;
    Gfx::IntPoint m_pointer;
    bool m_pointer_in_toolbar { false };
    Optional<MonotonicTime> m_last_click;
    int m_click_count { 0 };
};

}

// The helper services' own entry points, compiled into this binary with `ladybird_main` renamed
// (see CMakeLists.txt: one multi-call binary for every Ladybird process).
ErrorOr<int> nyx_WebContent_main(Main::Arguments);
ErrorOr<int> nyx_RequestServer_main(Main::Arguments);
ErrorOr<int> nyx_ImageDecoder_main(Main::Arguments);
ErrorOr<int> nyx_WebWorker_main(Main::Arguments);
ErrorOr<int> nyx_Compositor_main(Main::Arguments);

static ErrorOr<int> browser_main(Main::Arguments);

ErrorOr<int> ladybird_main(Main::Arguments arguments)
{
    // Which process are we? libexec/<Service> is a hard link to this file, and Ladybird execs a
    // helper by that path, so argv[0]'s basename names the service. Anything else is the browser.
    StringView self = arguments.argc > 0 ? StringView { arguments.argv[0], strlen(arguments.argv[0]) } : ""sv;
    if (auto slash = self.find_last('/'); slash.has_value())
        self = self.substring_view(*slash + 1);
    if (self == "WebContent"sv)
        return nyx_WebContent_main(arguments);
    if (self == "RequestServer"sv)
        return nyx_RequestServer_main(arguments);
    if (self == "ImageDecoder"sv)
        return nyx_ImageDecoder_main(arguments);
    if (self == "WebWorker"sv)
        return nyx_WebWorker_main(arguments);
    if (self == "Compositor"sv)
        return nyx_Compositor_main(arguments);
    return browser_main(arguments);
}

static ErrorOr<int> browser_main(Main::Arguments arguments)
{
#if defined(LADYBIRD_BINARY_PATH)
    auto app = TRY(Ladybird::Application::create(arguments, LADYBIRD_BINARY_PATH));
#else
    auto app = TRY(Ladybird::Application::create(arguments, OptionalNone {}));
#endif

    auto theme_path = LexicalPath::join(WebView::s_ladybird_resource_root, "themes"sv, "Default.ini"sv);
    auto theme = TRY(Gfx::load_system_theme(theme_path.string()));

    // Sized to the screen (syscall 507: width, height, stride), leaving the desktop around it.
    uint64_t screen_w = 0, screen_h = 0, stride = 0;
    syscall(507, &screen_w, &screen_h, &stride, 0, 0, 0);
    uint32_t win_w = screen_w > 400 ? uint32_t(min<uint64_t>(screen_w - 160, 1600)) : 1024;
    uint32_t win_h = screen_h > 400 ? uint32_t(min<uint64_t>(screen_h - 200, 1000)) : 704;
    auto* window = Nyx::Window::create(win_w, win_h, "Ladybird");
    if (!window) {
        warnln("ladybird: the window server refused a window");
        return 1;
    }

    auto view = Ladybird::NyxWebView::create(theme, *window);

    // Window events. Everything queued is drained per wakeup and resizes are coalesced: a resize
    // drag sends MSG_WINDOW_RESIZED far faster than a page can be laid out, and only the final size
    // is worth a buffer and a layout.
    fcntl(window->event_fd(), F_SETFL, O_NONBLOCK);
    auto notifier = Core::Notifier::construct(window->event_fd(), Core::Notifier::Type::Read);
    notifier->on_activation = [&] {
        Nyx::IpcMessage msg {};
        Optional<Gfx::IntSize> resize;
        while (read(window->event_fd(), &msg, sizeof(msg)) == sizeof(msg)) {
            switch (msg.msg_type) {
            case Nyx::MSG_WINDOW_CLOSE:
                dbgln("ladybird: window closed, quitting");
                Core::EventLoop::current().quit(0);
                return;
            case Nyx::MSG_WINDOW_RESIZED:
                resize = Gfx::IntSize { int(msg.data1), int(msg.data2) };
                break;
            case Nyx::MSG_MOUSE_MOVE:
                view->mouse_move(int(msg.data1), int(msg.data2));
                break;
            case Nyx::MSG_MOUSE_EVENT:
                view->click(int(msg.data1), int(msg.data2));
                break;
            case Nyx::MSG_MOUSE_LEAVE:
                view->mouse_leave();
                break;
            case Nyx::MSG_SCROLL_DELTA:
                view->scroll_by(i64(msg.data1));
                break;
            case Nyx::MSG_KEY_EVENT:
                view->key(u32(msg.data1));
                break;
            default:
                break; // theme: later
            }
        }
        if (resize.has_value())
            view->resize(uint32_t(resize->width()), uint32_t(resize->height()));
    };

    auto const& urls = WebView::Application::browser_options().urls;
    view->load(urls.is_empty() ? URL::about_blank() : urls.first());

    return app->execute();
}
