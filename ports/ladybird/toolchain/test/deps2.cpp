// L6–L8 gate: ICU, OpenSSL, curl and the font stack (freetype, harfbuzz, fontconfig), built by vcpkg
// for x64-nyx-musl-static, doing real work on Nyx. The curl case fetches https://example.com with
// certificate verification when there is a network, and is a skip (not a failure) when there is not.
#include <cstdio>
#include <cstring>
#include <curl/curl.h>
#include <fontconfig/fontconfig.h>
#include <ft2build.h>
#include FT_FREETYPE_H
#include <harfbuzz/hb-ft.h>
#include <harfbuzz/hb.h>
#include <openssl/evp.h>
#include <openssl/rand.h>
#include <openssl/ssl.h>
#include <string>
#include <unicode/brkiter.h>
#include <unicode/coll.h>
#include <unicode/normalizer2.h>
#include <unicode/numfmt.h>
#include <unicode/putil.h>
#include <unicode/uchar.h>
#include <unicode/unistr.h>
#include <unicode/uversion.h>
#include <cstdlib>
#include <arpa/inet.h>
#include <ctime>
#include <netdb.h>
#include <netinet/in.h>
#include <poll.h>
#include <sys/socket.h>
#include <sys/uio.h>
#include <unistd.h>

static int failures;
static void check(bool ok, char const* what)
{
    std::printf("  %s  %s\n", ok ? "ok  " : "FAIL", what);
    std::fflush(stdout);
    if (!ok)
        failures++;
}
static void section(char const* s) { std::printf("[%s]\n", s); std::fflush(stdout); }

static char const* FONT = "/mnt/nvme/fonts/Inter-Regular.ttf";
static char const* FONT_DIR = "/mnt/nvme/fonts";
static char const* CA = "/mnt/nvme/etc/ssl/certs/ca-certificates.crt";

static size_t collect(char* p, size_t sz, size_t n, void* ud)
{
    static_cast<std::string*>(ud)->append(p, sz * n);
    return sz * n;
}

// One timed getaddrinfo, printed on one line. Used at the very start (a fresh process) and again
// just before curl, to tell "the lookup never works here" from "something earlier breaks it".
static void timed_lookup(char const* when)
{
    timespec t0, t1;
    clock_gettime(CLOCK_MONOTONIC, &t0);
    addrinfo hints {};
    hints.ai_family = AF_INET;
    hints.ai_socktype = SOCK_STREAM;
    addrinfo* res = nullptr;
    int gai = getaddrinfo("example.com", "443", &hints, &res);
    clock_gettime(CLOCK_MONOTONIC, &t1);
    long ms = (t1.tv_sec - t0.tv_sec) * 1000 + (t1.tv_nsec - t0.tv_nsec) / 1000000;
    char ip[INET_ADDRSTRLEN] = "?";
    if (gai == 0 && res)
        inet_ntop(AF_INET, &reinterpret_cast<sockaddr_in*>(res->ai_addr)->sin_addr, ip, sizeof ip);
    std::printf("        getaddrinfo(example.com) [%s] -> %s in %ld ms\n", when, gai == 0 ? ip : gai_strerror(gai), ms);
    std::fflush(stdout);
    if (res)
        freeaddrinfo(res);
}

// The exact exchange udpprobe does (which works on the Dell): one A query for example.com to the
// first resolv.conf nameserver, sendto + poll + recvmsg. Prints what happened.
static void manual_query()
{
    char ns[64] = "";
    if (FILE* rc = std::fopen("/etc/resolv.conf", "r")) {
        char line[128];
        while (std::fgets(line, sizeof line, rc))
            if (std::sscanf(line, "nameserver %63s", ns) == 1)
                break;
        std::fclose(rc);
    }
    if (!ns[0]) {
        std::printf("        manual query: no nameserver in /etc/resolv.conf\n");
        return;
    }
    static unsigned char const q[] = { 0x4e, 0x59, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        7, 'e', 'x', 'a', 'm', 'p', 'l', 'e', 3, 'c', 'o', 'm', 0, 0x00, 0x01, 0x00, 0x01 };
    int d = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
    sockaddr_in rs {};
    rs.sin_family = AF_INET;
    rs.sin_port = htons(53);
    inet_pton(AF_INET, ns, &rs.sin_addr);
    ssize_t s = sendto(d, q, sizeof q, MSG_NOSIGNAL, reinterpret_cast<sockaddr*>(&rs), sizeof rs);
    pollfd pf { d, POLLIN, 0 };
    int pr = poll(&pf, 1, 3000);
    unsigned char ans[512];
    sockaddr_in from {};
    iovec iov { ans, sizeof ans };
    msghdr mh {};
    mh.msg_name = &from;
    mh.msg_namelen = sizeof from;
    mh.msg_iov = &iov;
    mh.msg_iovlen = 1;
    ssize_t r = pr == 1 ? recvmsg(d, &mh, 0) : -1;
    std::printf("        manual query to %s: sendto %zd, poll %d, recvmsg %zd, sender %s\n", ns, s, pr, r,
        r > 0 && std::memcmp(&from, &rs, sizeof rs) == 0 ? "matches" : "DIFFERS/none");
    std::fflush(stdout);
    close(d);
}

int main()
{
    std::printf("deps2: ICU, OpenSSL, curl, freetype/harfbuzz/fontconfig on Nyx\n");
    // In a FRESH process, before ICU or OpenSSL have run.
    timed_lookup("fresh process");
    // Host runs (the Linux gate) use the host's copies of the same files.
    if (access(FONT, R_OK) != 0) {
        FONT = "/mnt/c/CODE/nyx/libs/meridian/fonts/Inter-Regular.ttf";
        FONT_DIR = "/mnt/c/CODE/nyx/libs/meridian/fonts";
        CA = "/etc/ssl/certs/ca-certificates.crt";
    }

    section("ICU");
    {
        // ICU's data is ONE shared file here (ports/ladybird/icu/icudata_stub.c), not linked in.
        std::string icu_dir = "/mnt/nvme/share/icu";
        if (access((icu_dir + "/icudt78l.dat").c_str(), R_OK) != 0)
            icu_dir = std::string(getenv("HOME") ? getenv("HOME") : "") + "/dl/icu";
        u_setDataDirectory(icu_dir.c_str());
        std::printf("        data: %s/icudt78l.dat\n", icu_dir.c_str());
        UErrorCode e = U_ZERO_ERROR;
        icu::UnicodeString s = icu::UnicodeString::fromUTF8("The quick (\"brown\") fox can't jump 32.3 feet, right?");
        std::unique_ptr<icu::BreakIterator> bi(icu::BreakIterator::createWordInstance(icu::Locale::getUS(), e));
        int words = 0;
        if (U_SUCCESS(e)) {
            bi->setText(s);
            for (int32_t p = bi->first(); p != icu::BreakIterator::DONE; p = bi->next())
                if (bi->getRuleStatus() != UBRK_WORD_NONE) words++;
        }
        check(U_SUCCESS(e) && words == 9, ("word break iterator finds 9 words (got " + std::to_string(words) + ") - needs ICU data").c_str());

        e = U_ZERO_ERROR;
        auto const* nfc = icu::Normalizer2::getNFCInstance(e);
        icu::UnicodeString decomposed = icu::UnicodeString::fromUTF8("e\xCC\x81"); // e + combining acute
        icu::UnicodeString composed = U_SUCCESS(e) ? nfc->normalize(decomposed, e) : icu::UnicodeString();
        check(U_SUCCESS(e) && composed.length() == 1 && composed.charAt(0) == 0x00E9, "NFC composes e + U+0301 into U+00E9");

        e = U_ZERO_ERROR;
        std::unique_ptr<icu::NumberFormat> nf(icu::NumberFormat::createInstance(icu::Locale::getGermany(), e));
        icu::UnicodeString out;
        std::string utf8;
        if (U_SUCCESS(e))
            nf->format(1234567.891, out).toUTF8String(utf8);
        check(utf8 == "1.234.567,891", ("German number format: " + utf8).c_str());

        e = U_ZERO_ERROR;
        std::unique_ptr<icu::Collator> col(icu::Collator::createInstance(icu::Locale("sv"), e));
        bool sv = U_SUCCESS(e) && col->compare(icu::UnicodeString::fromUTF8("\xC3\xB6"), icu::UnicodeString("z")) == UCOL_GREATER;
        check(sv, "Swedish collation sorts \xC3\xB6 after z");
        check(u_isalpha(0x05D0) && u_charDirection(0x05D0) == U_RIGHT_TO_LEFT, "Unicode properties: Hebrew alef is a right-to-left letter");
        std::printf("        ICU %s\n", U_ICU_VERSION);
    }

    section("OpenSSL");
    {
        unsigned char md[32];
        unsigned int len = 0;
        EVP_Digest("abc", 3, md, &len, EVP_sha256(), nullptr);
        static unsigned char const want[4] = { 0xba, 0x78, 0x16, 0xbf };
        check(len == 32 && std::memcmp(md, want, 4) == 0, "SHA-256(\"abc\") = ba7816bf...");
        unsigned char r[32] = {};
        check(RAND_bytes(r, sizeof r) == 1, "RAND_bytes (needs getrandom or /dev/urandom)");
        SSL_CTX* ctx = SSL_CTX_new(TLS_client_method());
        check(ctx != nullptr, "a TLS client context");
        SSL_CTX_free(ctx);
        std::printf("        %s\n", OpenSSL_version(OPENSSL_VERSION));
    }

    section("curl");
    {
        check(curl_global_init(CURL_GLOBAL_DEFAULT) == CURLE_OK, "curl_global_init");
        curl_version_info_data* v = curl_version_info(CURLVERSION_NOW);
        bool feats = v && (v->features & CURL_VERSION_SSL) && (v->features & CURL_VERSION_HTTP2) && (v->features & CURL_VERSION_BROTLI) && (v->features & CURL_VERSION_ZSTD);
        check(feats, "built with SSL, HTTP/2, brotli and zstd");
        if (v)
            std::printf("        curl %s, %s\n", v->version, v->ssl_version);
        // Self-describing: on the Dell this section once hung for minutes with nothing on screen.
        // Each step now prints before it runs, so the last line shown is where it stopped.
        if (FILE* rc = std::fopen("/etc/resolv.conf", "r")) {
            char line[128];
            while (std::fgets(line, sizeof line, rc))
                if (line[0] != '#')
                    std::printf("        resolv.conf: %s", line);
            std::fclose(rc);
        } else {
            std::printf("        resolv.conf: cannot open\n");
        }
        manual_query();
        timed_lookup("before curl, 1st");
        timed_lookup("before curl, 2nd");
        std::printf("        curl GET https://example.com/ (verbose log follows) ...\n");
        std::fflush(stdout);
        CURL* c = curl_easy_init();
        curl_easy_setopt(c, CURLOPT_VERBOSE, 1L); // to stderr, which `probes` captures
        curl_easy_setopt(c, CURLOPT_NOSIGNAL, 1L);
        std::string body;
        curl_easy_setopt(c, CURLOPT_URL, "https://example.com/");
        curl_easy_setopt(c, CURLOPT_CAINFO, CA);
        curl_easy_setopt(c, CURLOPT_WRITEFUNCTION, collect);
        curl_easy_setopt(c, CURLOPT_WRITEDATA, &body);
        curl_easy_setopt(c, CURLOPT_CONNECTTIMEOUT, 8L);
        curl_easy_setopt(c, CURLOPT_TIMEOUT, 20L);
        curl_easy_setopt(c, CURLOPT_ACCEPT_ENCODING, "");
        CURLcode rc = curl_easy_perform(c);
        long code = 0;
        curl_easy_getinfo(c, CURLINFO_RESPONSE_CODE, &code);
        if (rc == CURLE_COULDNT_RESOLVE_HOST || rc == CURLE_COULDNT_CONNECT || rc == CURLE_OPERATION_TIMEDOUT) {
            std::printf("  skip  no network: %s\n", curl_easy_strerror(rc));
        } else {
            char* ver = nullptr;
            long httpver = 0;
            curl_easy_getinfo(c, CURLINFO_HTTP_VERSION, &httpver);
            check(rc == CURLE_OK && code == 200, ("GET https://example.com/, certificate verified: " + std::string(curl_easy_strerror(rc)) + ", HTTP " + std::to_string(code)).c_str());
            check(body.find("Example Domain") != std::string::npos, "the page body arrived");
            std::printf("        %zu bytes over HTTP/%s\n", body.size(), httpver == CURL_HTTP_VERSION_2_0 ? "2" : "1.1");
            (void)ver;
        }
        curl_easy_cleanup(c);
    }

    section("fonts");
    {
        FT_Library ft = nullptr;
        FT_Face face = nullptr;
        bool ok = FT_Init_FreeType(&ft) == 0 && FT_New_Face(ft, FONT, 0, &face) == 0;
        check(ok, "freetype opens Inter-Regular.ttf");
        if (ok) {
            FT_Set_Pixel_Sizes(face, 0, 32);
            bool r = FT_Load_Char(face, 'g', FT_LOAD_RENDER) == 0 && face->glyph->bitmap.width > 0 && face->glyph->bitmap.rows > 0;
            check(r, "and rasterises 'g' at 32 px");
            hb_font_t* hf = hb_ft_font_create_referenced(face);
            hb_buffer_t* b = hb_buffer_create();
            hb_buffer_add_utf8(b, "Ladybird", -1, 0, -1);
            hb_buffer_guess_segment_properties(b);
            hb_shape(hf, b, nullptr, 0);
            unsigned n = 0;
            hb_glyph_position_t* pos = hb_buffer_get_glyph_positions(b, &n);
            int adv = 0;
            for (unsigned i = 0; i < n; i++)
                adv += pos[i].x_advance;
            check(n == 8 && adv > 0, ("harfbuzz shapes \"Ladybird\" into 8 glyphs, advance " + std::to_string(adv / 64) + " px").c_str());
            hb_buffer_destroy(b);
            hb_font_destroy(hf);
        }
        FT_Done_FreeType(ft);

        // fontconfig with no config file at all: a config built in code over the font directory.
        FcConfig* cfg = FcConfigCreate();
        bool added = cfg && FcConfigAppFontAddDir(cfg, (FcChar8 const*)FONT_DIR);
        FcPattern* pat = FcNameParse((FcChar8 const*)"Inter");
        FcConfigSubstitute(cfg, pat, FcMatchPattern);
        FcDefaultSubstitute(pat);
        FcResult res;
        FcPattern* m = added ? FcFontMatch(cfg, pat, &res) : nullptr;
        FcChar8* family = nullptr;
        bool found = m && FcPatternGetString(m, FC_FAMILY, 0, &family) == FcResultMatch && std::strstr((char const*)family, "Inter");
        check(found, ("fontconfig finds the Inter family in the fonts directory" + std::string(found ? "" : " (no match)")).c_str());
        if (m)
            FcPatternDestroy(m);
        FcPatternDestroy(pat);
        if (cfg)
            FcConfigDestroy(cfg);
    }

    std::printf("deps2: %s (%d failure%s)\n", failures ? "FAILED" : "ALL PASSED", failures, failures == 1 ? "" : "s");
    return failures ? 1 : 0;
}
