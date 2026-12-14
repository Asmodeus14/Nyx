// L5 gate: the "simple" Ladybird dependencies, built by vcpkg for x64-nyx-musl-static, each doing
// real work on Nyx — not just linking. mimalloc in particular is an allocator built on mmap/madvise
// and is the one most likely to find a kernel gap.
#include <brotli/decode.h>
#include <brotli/encode.h>
#include <cstdio>
#include <cstring>
#include <fast_float/fast_float.h>
#include <fmt/format.h>
#include <libpsl.h>
#include <libxml/parser.h>
#include <libxml/tree.h>
#include <mimalloc.h>
#include <png.h>
#include <simdjson.h>
#include <simdutf.h>
#include <sqlite3.h>
#include <string>
#include <thread>
#include <vector>
#include <webp/decode.h>
#include <webp/encode.h>
#include <zlib.h>
#include <zstd.h>

static int failures;
static void check(bool ok, char const* what)
{
    std::printf("  %s  %s\n", ok ? "ok  " : "FAIL", what);
    std::fflush(stdout);
    if (!ok)
        failures++;
}

static std::string sample()
{
    std::string s;
    for (int i = 0; i < 2000; i++)
        s += "Ladybird on Nyx " + std::to_string(i) + "\n";
    return s;
}

int main()
{
    std::printf("deps1: Ladybird's simple dependencies (vcpkg x64-nyx-musl-static) on Nyx\n");
    std::string const text = sample();

    { // zlib
        uLongf clen = compressBound(text.size());
        std::vector<Bytef> c(clen);
        bool ok = compress(c.data(), &clen, (Bytef const*)text.data(), text.size()) == Z_OK;
        std::vector<Bytef> d(text.size());
        uLongf dlen = d.size();
        ok = ok && uncompress(d.data(), &dlen, c.data(), clen) == Z_OK && dlen == text.size() && !memcmp(d.data(), text.data(), dlen);
        check(ok, "zlib round trip");
    }
    { // brotli
        size_t clen = BrotliEncoderMaxCompressedSize(text.size());
        std::vector<uint8_t> c(clen);
        bool ok = BrotliEncoderCompress(5, 22, BROTLI_MODE_TEXT, text.size(), (uint8_t const*)text.data(), &clen, c.data());
        std::vector<uint8_t> d(text.size());
        size_t dlen = d.size();
        ok = ok && BrotliDecoderDecompress(clen, c.data(), &dlen, d.data()) == BROTLI_DECODER_RESULT_SUCCESS && dlen == text.size();
        check(ok, "brotli round trip");
    }
    { // zstd
        std::vector<char> c(ZSTD_compressBound(text.size()));
        size_t clen = ZSTD_compress(c.data(), c.size(), text.data(), text.size(), 3);
        std::vector<char> d(text.size());
        size_t dlen = ZSTD_decompress(d.data(), d.size(), c.data(), clen);
        check(!ZSTD_isError(clen) && dlen == text.size() && !memcmp(d.data(), text.data(), dlen), "zstd round trip");
    }
    { // libpng: encode a gradient to memory, decode it back
        png_image img {};
        img.version = PNG_IMAGE_VERSION;
        img.width = 64;
        img.height = 32;
        img.format = PNG_FORMAT_RGBA;
        std::vector<uint8_t> px(64 * 32 * 4);
        for (size_t i = 0; i < px.size(); i++)
            px[i] = (uint8_t)(i * 7);
        png_alloc_size_t sz = 0;
        bool ok = png_image_write_to_memory(&img, nullptr, &sz, 0, px.data(), 0, nullptr) && sz > 0;
        std::vector<uint8_t> mem(sz);
        ok = ok && png_image_write_to_memory(&img, mem.data(), &sz, 0, px.data(), 0, nullptr);
        png_image back {};
        back.version = PNG_IMAGE_VERSION;
        ok = ok && png_image_begin_read_from_memory(&back, mem.data(), sz);
        back.format = PNG_FORMAT_RGBA;
        std::vector<uint8_t> px2(PNG_IMAGE_SIZE(back));
        ok = ok && png_image_finish_read(&back, nullptr, px2.data(), 0, nullptr) && px2 == px;
        check(ok, "libpng encode + decode 64x32 RGBA, pixels identical");
    }
    { // libwebp lossless round trip
        std::vector<uint8_t> px(16 * 16 * 4, 0);
        for (size_t i = 0; i < px.size(); i++)
            px[i] = (uint8_t)(i * 3);
        uint8_t* out = nullptr;
        size_t n = WebPEncodeLosslessRGBA(px.data(), 16, 16, 64, &out);
        int w = 0, h = 0;
        uint8_t* dec = n ? WebPDecodeRGBA(out, n, &w, &h) : nullptr;
        check(dec && w == 16 && h == 16 && !memcmp(dec, px.data(), px.size()), "libwebp lossless encode + decode");
        WebPFree(dec);
        WebPFree(out);
    }
    { // sqlite in memory
        sqlite3* db = nullptr;
        bool ok = sqlite3_open(":memory:", &db) == SQLITE_OK;
        ok = ok && sqlite3_exec(db, "create table t(a int); insert into t values(20),(22);", nullptr, nullptr, nullptr) == SQLITE_OK;
        int sum = 0;
        ok = ok && sqlite3_exec(db, "select sum(a) from t;", [](void* p, int, char** v, char**) { *(int*)p = atoi(v[0]); return 0; }, &sum, nullptr) == SQLITE_OK;
        sqlite3_close(db);
        check(ok && sum == 42, "sqlite3 in-memory table, sum = 42");
    }
    { // libxml2
        char const* xml = "<root><item id='1'>a</item><item id='2'>b</item></root>";
        xmlDocPtr doc = xmlReadMemory(xml, (int)strlen(xml), "x.xml", nullptr, 0);
        int n = 0;
        if (doc)
            for (xmlNodePtr c = xmlDocGetRootElement(doc)->children; c; c = c->next)
                n += c->type == XML_ELEMENT_NODE;
        xmlFreeDoc(doc);
        check(n == 2, "libxml2 parses a document with 2 elements");
    }
    { // simdjson + simdutf + fast_float + fmt
        simdjson::dom::parser parser;
        auto doc = parser.parse(simdjson::padded_string(std::string(R"({"name":"nyx","n":[1,2,3.5]})")));
        double third = 0;
        bool ok = !doc.error() && doc["n"].at(2).get(third) == simdjson::SUCCESS && third == 3.5;
        check(ok, fmt::format("simdjson parses JSON (implementation: {})", simdjson::get_active_implementation()->name()).c_str());
        char const* u = "h\xc3\xa9llo \xe2\x9c\x93";
        check(simdutf::validate_utf8(u, strlen(u)) && simdutf::count_utf8(u, strlen(u)) == 7, "simdutf validates + counts UTF-8");
        double v = 0;
        char const* s = "3.14159e2";
        auto r = fast_float::from_chars(s, s + strlen(s), v);
        check(r.ec == std::errc() && v == 314.159, "fast_float parses 3.14159e2");
        check(fmt::format("{:>6}|{:x}", "ok", 255) == "    ok|ff", "fmt formats");
    }
    { // libpsl
        psl_ctx_t const* psl = psl_builtin();
        check(psl && psl_is_public_suffix(psl, "co.uk") && !psl_is_public_suffix(psl, "example.co.uk"),
            "libpsl: co.uk is a public suffix, example.co.uk is not");
    }
    { // mimalloc: many sizes, frees from other threads, a large block
        // Its own diagnostics on (they go to stderr, which `probes` captures): an OS-level failure
        // inside mimalloc names the call and errno, which a NULL from mi_malloc does not.
        mi_option_enable(mi_option_show_errors);
        mi_option_enable(mi_option_verbose);
        std::vector<void*> ptrs;
        int nulls = 0, first_null = -1;
        for (int i = 0; i < 20000; i++) {
            void* p = mi_malloc(16 + (i % 997) * 8);
            if (!p) {
                if (first_null < 0)
                    first_null = i;
                nulls++;
            } else {
                memset(p, i, 16);
            }
            ptrs.push_back(p);
        }
        check(nulls == 0, fmt::format("mimalloc {}: 20000 small blocks ({} NULL, first at #{})", mi_version(), nulls, first_null).c_str());
        std::thread t([&] { for (size_t i = 0; i < ptrs.size(); i += 2) mi_free(ptrs[i]); });
        t.join();
        for (size_t i = 1; i < ptrs.size(); i += 2)
            mi_free(ptrs[i]);
        check(true, "mimalloc: frees from another thread did not crash");
        void* mid = mi_malloc(1 << 20);
        check(mid != nullptr, "mimalloc: a 1 MiB block");
        mi_free(mid);
        void* big = mi_malloc(64 << 20);
        if (big)
            memset(big, 0xab, 64 << 20);
        check(big != nullptr, "mimalloc: a 64 MiB block, written through");
        mi_free(big);
        mi_collect(true);
        mi_option_disable(mi_option_verbose);
    }

    std::printf("deps1: %s (%d failure%s)\n", failures ? "FAILED" : "ALL PASSED", failures, failures == 1 ? "" : "s");
    return failures ? 1 : 0;
}
