/*
 * Ladybird on Nyx — the browser toolbar (stage 4).
 *
 * One 40px strip at the top of the window: back, forward, reload, and the address field. Drawn with
 * Skia straight into the window's shared pixels, in Meridian's dark tokens (libs/meridian/src/
 * tokens.rs) and Meridian's typeface (Inter, installed at /mnt/nvme/fonts), so it reads as part of
 * the desktop rather than as a foreign toolkit.
 *
 * There are no modifier chords on Nyx (Ctrl/Alt never reach an app), so the keyboard side is the
 * F-keys: F3 reload, F4 the address field (F5/F6 are the shell's default brightness keys). Enter
 * navigates, Escape cancels.
 */

#pragma once

#include <AK/ByteBuffer.h>
#include <AK/ByteString.h>
#include <AK/RefPtr.h>
#include <stdint.h>

namespace Gfx {
class Font;
}

namespace Nyx {

class Toolbar {
public:
    static constexpr int HEIGHT = 40;

    enum class Hit {
        None,
        Back,
        Forward,
        Reload,
        Field,
    };

    enum class KeyResult {
        NotMine,  // not editing: the key belongs to the page
        Handled,  // edited the field (redraw)
        Navigate, // Enter: go to text()
        Cancel,   // Escape: editing ended (redraw)
    };

    Toolbar();
    ~Toolbar();

    // Paint rows [0, HEIGHT) of a `width`-pixel-wide B,G,R,A buffer.
    void draw(uint32_t* pixels, int width);
    Hit hit(int x, int y, int width) const;

    // What the strip shows.
    bool can_go_back { false };
    bool can_go_forward { false };
    bool loading { false };
    ByteString url;

    bool editing() const { return m_editing; }
    void begin_edit();
    void end_edit() { m_editing = false; }
    KeyResult key(uint32_t code_point);
    ByteString const& text() const { return m_text; }

private:
    RefPtr<Gfx::Font> m_font;
    ByteBuffer m_font_data; // the typeface reads from this; it must outlive m_font

    bool m_editing { false };
    bool m_select_all { false };
    ByteString m_text;
    size_t m_caret { 0 };
};

}
