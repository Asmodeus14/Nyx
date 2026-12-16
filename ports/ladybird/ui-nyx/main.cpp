/*
 * Ladybird on Nyx — the front-end.
 *
 * Stage 1: open a Meridian window, load the URL given on the command line, and show every frame
 * WebContent paints. Ladybird's own WebView::HeadlessWebView already does everything a front-end
 * must (dialogs, child views, window-geometry requests); NyxWebView adds only the part a headless
 * view leaves out: getting the painted frame onto a screen.
 *
 *   ladybird [url]        (default: about:blank)
 */

#include "NyxWindow.h"

#include <AK/LexicalPath.h>
#include <LibCore/EventLoop.h>
#include <LibCore/Notifier.h>
#include <LibGfx/Bitmap.h>
#include <LibGfx/SharedImageBuffer.h>
#include <LibGfx/SystemTheme.h>
#include <LibMain/Main.h>
#include <LibWebView/Application.h>
#include <LibWebView/HeadlessWebView.h>
#include <LibWebView/Utilities.h>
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
        return view;
    }

private:
    NyxWebView(Core::AnonymousBuffer theme, Nyx::Window& window)
        : HeadlessWebView(move(theme), Web::DevicePixelSize { window.width(), window.height() })
        , m_window(window)
    {
        on_ready_to_paint = [this] { present(); };
        on_title_change = [](auto const& title) { dbgln("ladybird: title \"{}\"", title); };
        on_load_finish = [](auto const& url) { dbgln("ladybird: loaded {}", url); };
    }

    // Copy WebContent's front bitmap into the window's shared pixels. Both are 32-bit B,G,R,A in
    // memory (Ladybird BGRA8888/BGRx8888, Nyx 0xAARRGGBB little-endian), so a row is one memcpy;
    // alpha is forced opaque because the window server blends by it.
    void present()
    {
        if (!m_client_state.has_usable_bitmap || !m_client_state.front_bitmap.shared_image_buffer)
            return;
        auto bitmap = m_client_state.front_bitmap.shared_image_buffer->bitmap();
        auto painted = m_client_state.front_bitmap.last_painted_size.to_type<int>();
        int const w = min(min(painted.width(), bitmap->width()), int(m_window.width()));
        int const h = min(min(painted.height(), bitmap->height()), int(m_window.height()));
        uint32_t* dst = m_window.pixels();
        for (int y = 0; y < h; ++y) {
            auto const* src = reinterpret_cast<uint32_t const*>(bitmap->scanline_u8(y));
            uint32_t* row = dst + size_t(y) * m_window.width();
            for (int x = 0; x < w; ++x)
                row[x] = src[x] | 0xFF000000u;
        }
        m_window.mark_dirty();
        if (!m_first_frame_logged) {
            m_first_frame_logged = true;
            dbgln("ladybird: first frame presented ({}x{})", w, h);
        }
    }

    Nyx::Window& m_window;
    bool m_first_frame_logged { false };
};

}

ErrorOr<int> ladybird_main(Main::Arguments arguments)
{
#if defined(LADYBIRD_BINARY_PATH)
    auto app = TRY(Ladybird::Application::create(arguments, LADYBIRD_BINARY_PATH));
#else
    auto app = TRY(Ladybird::Application::create(arguments, OptionalNone {}));
#endif

    auto theme_path = LexicalPath::join(WebView::s_ladybird_resource_root, "themes"sv, "Default.ini"sv);
    auto theme = TRY(Gfx::load_system_theme(theme_path.string()));

    auto* window = Nyx::Window::create(1024, 704, "Ladybird");
    if (!window) {
        warnln("ladybird: the window server refused a window");
        return 1;
    }

    auto view = Ladybird::NyxWebView::create(theme, *window);

    // Window events (stage 1: only close matters).
    auto notifier = Core::Notifier::construct(window->event_fd(), Core::Notifier::Type::Read);
    notifier->on_activation = [&] {
        Nyx::IpcMessage msg {};
        if (read(window->event_fd(), &msg, sizeof(msg)) != sizeof(msg))
            return;
        if (msg.msg_type == Nyx::MSG_WINDOW_CLOSE)
            Core::EventLoop::current().quit(0);
    };

    auto const& urls = WebView::Application::browser_options().urls;
    view->load(urls.is_empty() ? URL::about_blank() : urls.first());

    return app->execute();
}
