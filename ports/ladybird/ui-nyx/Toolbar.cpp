/*
 * Ladybird on Nyx — the browser toolbar. See Toolbar.h.
 */

#include "Toolbar.h"

#include <AK/StringBuilder.h>
#include <LibCore/File.h>
#include <LibGfx/Font/Font.h>
#include <LibGfx/Font/Typeface.h>

#include <core/SkCanvas.h>
#include <core/SkFont.h>
#include <core/SkFontMetrics.h>
#include <core/SkImageInfo.h>
#include <core/SkPaint.h>
#include <core/SkPath.h>
#include <core/SkPathBuilder.h>
#include <core/SkRRect.h>
#include <core/SkSurface.h>

namespace Nyx {

// Meridian `.dark` (libs/meridian/src/tokens.rs). Alpha tokens there are per-mille.
static constexpr SkColor SURFACE = 0xFF0F1113;
static constexpr SkColor RAISED = 0xFF16181B;
static constexpr SkColor LINE = SkColorSetARGB(18, 255, 255, 255);   // 70/1000
static constexpr SkColor LINE_2 = SkColorSetARGB(33, 255, 255, 255); // 130/1000
static constexpr SkColor FG = 0xFFF4F5F6;
static constexpr SkColor FG_2 = 0xFFBCC0C6;
static constexpr SkColor FG_4 = 0xFF74787E;
static constexpr SkColor ACCENT = 0xFF4676F0;
static constexpr SkColor ACC_DIM = SkColorSetARGB(160, 70, 118, 240); // 160/1000 ≈ 41

// Geometry: three 32px buttons from x=8, then the field.
static constexpr int BUTTON = 32;
static constexpr int BUTTONS_X = 8;
static constexpr int FIELD_X = BUTTONS_X + 3 * BUTTON + 8;
static constexpr int FIELD_Y = 6;
static constexpr int FIELD_H = 28;
static constexpr int FIELD_PAD = 10;
static constexpr int RIGHT_PAD = 12;

Toolbar::Toolbar()
{
    // Meridian's UI face first; the bundle's DejaVu if the system fonts are missing.
    for (auto path : { "/mnt/nvme/fonts/Inter-Regular.ttf"sv, "/mnt/nvme/ladybird/share/fonts/DejaVuSans.ttf"sv }) {
        auto file = Core::File::open(path, Core::File::OpenMode::Read);
        if (file.is_error())
            continue;
        auto bytes = file.value()->read_until_eof();
        if (bytes.is_error())
            continue;
        m_font_data = bytes.release_value();
        auto typeface = Gfx::Typeface::try_load_from_externally_owned_memory(m_font_data.bytes());
        if (typeface.is_error())
            continue;
        m_font = typeface.value()->font(10); // 10pt ≈ 13px
        break;
    }
    if (!m_font)
        dbgln("ladybird: toolbar has no font (text will not be drawn)");
}

Toolbar::~Toolbar() = default;

static int field_width(int width) { return max(0, width - FIELD_X - RIGHT_PAD); }

Toolbar::Hit Toolbar::hit(int x, int y, int width) const
{
    if (y < 0 || y >= HEIGHT)
        return Hit::None;
    if (x >= BUTTONS_X && x < BUTTONS_X + BUTTON)
        return Hit::Back;
    if (x >= BUTTONS_X + BUTTON && x < BUTTONS_X + 2 * BUTTON)
        return Hit::Forward;
    if (x >= BUTTONS_X + 2 * BUTTON && x < BUTTONS_X + 3 * BUTTON)
        return Hit::Reload;
    if (x >= FIELD_X && x < FIELD_X + field_width(width))
        return Hit::Field;
    return Hit::None;
}

void Toolbar::begin_edit()
{
    m_editing = true;
    m_text = url;
    m_caret = m_text.length();
    m_select_all = true; // like every browser: a click on the address selects it, typing replaces it
}

Toolbar::KeyResult Toolbar::key(uint32_t c)
{
    if (!m_editing)
        return KeyResult::NotMine;

    auto take_selection = [&] {
        if (m_select_all) {
            m_text = {};
            m_caret = 0;
            m_select_all = false;
        }
    };

    switch (c) {
    case '\n':
    case '\r':
        m_editing = false;
        return KeyResult::Navigate;
    case 0x1b:
        m_editing = false;
        return KeyResult::Cancel;
    case 0x08: // Backspace
        if (m_select_all) {
            take_selection();
        } else if (m_caret > 0) {
            m_text = ByteString::formatted("{}{}", m_text.substring_view(0, m_caret - 1), m_text.substring_view(m_caret));
            --m_caret;
        }
        return KeyResult::Handled;
    case 0xE016: // Delete
        if (m_select_all) {
            take_selection();
        } else if (m_caret < m_text.length()) {
            m_text = ByteString::formatted("{}{}", m_text.substring_view(0, m_caret), m_text.substring_view(m_caret + 1));
        }
        return KeyResult::Handled;
    case 0xE010: // Left
        m_select_all = false;
        if (m_caret > 0)
            --m_caret;
        return KeyResult::Handled;
    case 0xE011: // Right
        m_select_all = false;
        if (m_caret < m_text.length())
            ++m_caret;
        return KeyResult::Handled;
    case 0xE014: // Home
        m_select_all = false;
        m_caret = 0;
        return KeyResult::Handled;
    case 0xE015: // End
        m_select_all = false;
        m_caret = m_text.length();
        return KeyResult::Handled;
    default:
        // The field edits ASCII (an address is typed, and the PS/2 layout is US); anything else
        // that is not ours is still swallowed — a keystroke meant for the field must not reach the page.
        if (c >= 0x20 && c < 0x7f) {
            take_selection();
            char ch = char(c);
            m_text = ByteString::formatted("{}{}{}", m_text.substring_view(0, m_caret), StringView { &ch, 1 }, m_text.substring_view(m_caret));
            ++m_caret;
        }
        return KeyResult::Handled;
    }
}

// ── Drawing ───────────────────────────────────────────────────────────────────────────────────

static void stroke(SkCanvas& canvas, SkPath const& path, SkColor color)
{
    SkPaint paint;
    paint.setAntiAlias(true);
    paint.setStyle(SkPaint::kStroke_Style);
    paint.setStrokeWidth(1.6f);
    paint.setStrokeCap(SkPaint::kRound_Cap);
    paint.setStrokeJoin(SkPaint::kRound_Join);
    paint.setColor(color);
    canvas.drawPath(path, paint);
}

static void chevron(SkCanvas& canvas, float cx, float cy, bool left, SkColor color)
{
    float d = left ? 1.f : -1.f;
    SkPathBuilder path;
    path.moveTo(cx + 3 * d, cy - 6);
    path.lineTo(cx - 3 * d, cy);
    path.lineTo(cx + 3 * d, cy + 6);
    stroke(canvas, path.detach(), color);
}

static void reload_glyph(SkCanvas& canvas, float cx, float cy, SkColor color)
{
    // A circle open at the top right, with its arrowhead.
    constexpr float r = 6.f;
    SkPathBuilder arc;
    arc.addArc(SkRect::MakeLTRB(cx - r, cy - r, cx + r, cy + r), -60.f, 300.f);
    stroke(canvas, arc.detach(), color);
    // The arc ends at -60°; the head points along the travel direction there.
    float ex = cx + r * 0.5f, ey = cy - r * 0.866f;
    SkPathBuilder head;
    head.moveTo(ex - 4.f, ey - 1.f);
    head.lineTo(ex, ey);
    head.lineTo(ex - 0.5f, ey + 4.f);
    stroke(canvas, head.detach(), color);
}

void Toolbar::draw(uint32_t* pixels, int width)
{
    if (width <= 0)
        return;
    auto info = SkImageInfo::Make(width, HEIGHT, kBGRA_8888_SkColorType, kPremul_SkAlphaType);
    auto surface = SkSurfaces::WrapPixels(info, pixels, size_t(width) * 4);
    if (!surface)
        return;
    auto& canvas = *surface->getCanvas();

    canvas.clear(SURFACE);
    SkPaint hairline;
    hairline.setColor(LINE);
    canvas.drawRect(SkRect::MakeXYWH(0, HEIGHT - 1, width, 1), hairline);

    float mid = HEIGHT / 2.f;
    chevron(canvas, BUTTONS_X + BUTTON * 0.5f, mid, true, can_go_back ? FG_2 : FG_4);
    chevron(canvas, BUTTONS_X + BUTTON * 1.5f, mid, false, can_go_forward ? FG_2 : FG_4);
    reload_glyph(canvas, BUTTONS_X + BUTTON * 2.5f, mid, FG_2);

    // The field.
    int fw = field_width(width);
    auto field = SkRect::MakeXYWH(FIELD_X, FIELD_Y, fw, FIELD_H);
    SkPaint fill;
    fill.setAntiAlias(true);
    fill.setColor(RAISED);
    canvas.drawRRect(SkRRect::MakeRectXY(field, 6, 6), fill);
    SkPaint border;
    border.setAntiAlias(true);
    border.setStyle(SkPaint::kStroke_Style);
    border.setStrokeWidth(1);
    border.setColor(m_editing ? ACCENT : LINE_2);
    canvas.drawRRect(SkRRect::MakeRectXY(field.makeInset(0.5f, 0.5f), 6, 6), border);

    if (m_font) {
        SkFont font = m_font->skia_font(1);
        SkFontMetrics metrics;
        font.getMetrics(&metrics);
        float baseline = FIELD_Y + FIELD_H / 2.f - (metrics.fAscent + metrics.fDescent) / 2.f;
        float inner_x = FIELD_X + FIELD_PAD;
        float inner_w = fw - 2 * FIELD_PAD;

        ByteString const& shown = m_editing ? m_text : url;
        auto measure = [&](size_t n) {
            return font.measureText(shown.characters(), n, SkTextEncoding::kUTF8);
        };
        // Keep the caret in view: shift the text left when it would run past the field.
        float shift = 0;
        if (m_editing) {
            float caret_x = measure(m_caret);
            if (caret_x > inner_w)
                shift = caret_x - inner_w;
        }

        canvas.save();
        canvas.clipRect(SkRect::MakeXYWH(inner_x, FIELD_Y, inner_w, FIELD_H));
        if (m_editing && m_select_all && !shown.is_empty()) {
            SkPaint sel;
            sel.setColor(ACC_DIM);
            canvas.drawRect(SkRect::MakeXYWH(inner_x, FIELD_Y + 5, min(measure(shown.length()), inner_w), FIELD_H - 10), sel);
        }
        SkPaint text;
        text.setAntiAlias(true);
        text.setColor(m_editing ? FG : FG_2);
        canvas.drawSimpleText(shown.characters(), shown.length(), SkTextEncoding::kUTF8, inner_x - shift, baseline, font, text);
        if (m_editing && !m_select_all) {
            SkPaint caret;
            caret.setColor(ACCENT);
            float x = inner_x - shift + measure(m_caret);
            canvas.drawRect(SkRect::MakeXYWH(x, FIELD_Y + 6, 1.5f, FIELD_H - 12), caret);
        }
        canvas.restore();
    }

    // Loading: a thin accent line along the strip's lower edge.
    if (loading) {
        SkPaint line;
        line.setColor(ACCENT);
        canvas.drawRect(SkRect::MakeXYWH(0, HEIGHT - 2, width, 2), line);
    }
}

}
