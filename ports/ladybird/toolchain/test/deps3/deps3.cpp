// L9–L10 gate: skia (CPU raster: shapes, text through freetype, PNG encode), SDL3, and the image
// codecs (dav1d/libavif, libjxl) built by vcpkg for x64-nyx-musl-static, working on Nyx. Linked
// through CMake find_package, the way Ladybird consumes them.
#include <SDL3/SDL.h>
#include <avif/avif.h>
#include <cstdio>
#include <cstring>
#include <dav1d/dav1d.h>
#include <include/core/SkCanvas.h>
#include <include/core/SkData.h>
#include <include/core/SkFont.h>
#include <include/core/SkFontMgr.h>
#include <include/core/SkPaint.h>
#include <include/core/SkStream.h>
#include <include/core/SkSurface.h>
#include <include/core/SkImage.h>
#include <include/ports/SkFontMgr_directory.h>
#include <jxl/decode_cxx.h>
#include <jxl/encode_cxx.h>
#include <string>
#include <unistd.h>
#include <vector>

static int failures;
static void check(bool ok, std::string const& what)
{
    std::printf("  %s  %s\n", ok ? "ok  " : "FAIL", what.c_str());
    std::fflush(stdout);
    if (!ok)
        failures++;
}
static void section(char const* s) { std::printf("[%s]\n", s); std::fflush(stdout); }

int main()
{
    std::printf("deps3: skia, SDL3, dav1d/libavif, libjxl on Nyx\n");
    char const* font_dir = access("/mnt/nvme/fonts/Inter-Regular.ttf", R_OK) == 0 ? "/mnt/nvme/fonts" : "/mnt/c/CODE/nyx/libs/meridian/fonts";

    section("skia (CPU raster)");
    {
        auto surface = SkSurfaces::Raster(SkImageInfo::MakeN32Premul(320, 96));
        check(surface != nullptr, "a 320x96 raster surface");
        if (surface) {
            SkCanvas* c = surface->getCanvas();
            c->clear(SK_ColorWHITE);
            SkPaint p;
            p.setAntiAlias(true);
            p.setColor(SK_ColorRED);
            c->drawCircle(48, 48, 32, p);
            SkPixmap pm;
            surface->peekPixels(&pm);
            check(pm.getColor(48, 48) == SK_ColorRED && pm.getColor(2, 2) == SK_ColorWHITE, "an anti-aliased circle: red inside, white outside");

            auto mgr = SkFontMgr_New_Custom_Directory(font_dir);
            int families = mgr ? mgr->countFamilies() : 0;
            check(families > 0, "font manager over the fonts directory finds " + std::to_string(families) + " famil" + (families == 1 ? "y" : "ies"));
            sk_sp<SkTypeface> tf = mgr ? mgr->matchFamilyStyle("Inter", SkFontStyle()) : nullptr;
            if (!tf && mgr && families)
                tf = mgr->legacyMakeTypeface(nullptr, SkFontStyle());
            check(tf != nullptr, "a typeface for Inter");
            int dark = 0;
            if (tf) {
                SkFont font(tf, 40);
                p.setColor(SK_ColorBLACK);
                c->drawString("Ladybird", 96, 64, font, p);
                for (int y = 20; y < 80; y++)
                    for (int x = 96; x < 316; x++)
                        if (SkColorGetR(pm.getColor(x, y)) < 64)
                            dark++;
            }
            check(dark > 300, "drawString(\"Ladybird\") put " + std::to_string(dark) + " dark pixels on the surface");

            // (Not SkPngEncoder: vcpkg's skia, with Ladybird's feature set, is built without it —
            // Ladybird encodes PNG with its own LibGfx.) What Ladybird does use: snapshotting a
            // surface into an immutable image and reading it back.
            sk_sp<SkImage> img = surface->makeImageSnapshot();
            SkPixmap ipm;
            bool snap = img && img->peekPixels(&ipm) && ipm.getColor(48, 48) == SK_ColorRED;
            check(snap, "image snapshot of the surface reads back the same pixels");
        }
    }

    section("SDL3");
    {
        check(SDL_Init(0), std::string("SDL_Init with no subsystems") + (SDL_GetError()[0] ? std::string(": ") + SDL_GetError() : ""));
        int v = SDL_GetVersion();
        std::printf("        SDL %d.%d.%d\n", SDL_VERSIONNUM_MAJOR(v), SDL_VERSIONNUM_MINOR(v), SDL_VERSIONNUM_MICRO(v));
        SDL_Quit();
    }

    section("dav1d / libavif");
    {
        std::printf("        dav1d %s, libavif %s\n", dav1d_version(), avifVersion());
        char const* name = avifCodecName(AVIF_CODEC_CHOICE_DAV1D, AVIF_CODEC_FLAG_CAN_DECODE);
        check(name && std::strcmp(name, "dav1d") == 0, "libavif decodes through dav1d");
        avifDecoder* d = avifDecoderCreate();
        check(d != nullptr, "avifDecoderCreate");
        if (d)
            avifDecoderDestroy(d);
    }

    section("libjxl");
    {
        // Lossless 16x16 RGB round trip.
        uint32_t const W = 16, H = 16;
        std::vector<uint8_t> px(W * H * 3);
        for (size_t i = 0; i < px.size(); i++)
            px[i] = (uint8_t)(i * 13);
        auto enc = JxlEncoderMake(nullptr);
        JxlBasicInfo info;
        JxlEncoderInitBasicInfo(&info);
        info.xsize = W;
        info.ysize = H;
        info.bits_per_sample = 8;
        info.num_color_channels = 3;
        info.uses_original_profile = JXL_TRUE;
        bool ok = JxlEncoderSetBasicInfo(enc.get(), &info) == JXL_ENC_SUCCESS;
        JxlColorEncoding ce;
        JxlColorEncodingSetToSRGB(&ce, JXL_FALSE);
        ok = ok && JxlEncoderSetColorEncoding(enc.get(), &ce) == JXL_ENC_SUCCESS;
        auto* fs = JxlEncoderFrameSettingsCreate(enc.get(), nullptr);
        JxlEncoderSetFrameLossless(fs, JXL_TRUE);
        JxlPixelFormat fmt = { 3, JXL_TYPE_UINT8, JXL_NATIVE_ENDIAN, 0 };
        ok = ok && JxlEncoderAddImageFrame(fs, &fmt, px.data(), px.size()) == JXL_ENC_SUCCESS;
        JxlEncoderCloseInput(enc.get());
        std::vector<uint8_t> out(4096);
        uint8_t* next = out.data();
        size_t avail = out.size();
        ok = ok && JxlEncoderProcessOutput(enc.get(), &next, &avail) == JXL_ENC_SUCCESS;
        out.resize(next - out.data());
        check(ok && !out.empty(), "lossless encode of 16x16 RGB (" + std::to_string(out.size()) + " bytes)");

        auto dec = JxlDecoderMake(nullptr);
        JxlDecoderSubscribeEvents(dec.get(), JXL_DEC_FULL_IMAGE);
        JxlDecoderSetInput(dec.get(), out.data(), out.size());
        JxlDecoderCloseInput(dec.get());
        std::vector<uint8_t> back(px.size());
        bool done = false;
        for (int guard = 0; guard < 16 && !done; guard++) {
            JxlDecoderStatus s = JxlDecoderProcessInput(dec.get());
            if (s == JXL_DEC_NEED_IMAGE_OUT_BUFFER)
                JxlDecoderSetImageOutBuffer(dec.get(), &fmt, back.data(), back.size());
            else if (s == JXL_DEC_FULL_IMAGE || s == JXL_DEC_SUCCESS)
                done = true;
            else if (s == JXL_DEC_ERROR)
                break;
        }
        check(done && back == px, "decoded back pixel-identical");
    }

    std::printf("deps3: %s (%d failure%s)\n", failures ? "FAILED" : "ALL PASSED", failures, failures == 1 ? "" : "s");
    return failures ? 1 : 0;
}
