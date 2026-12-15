/*
 * ICU data as ONE FILE on Nyx, not 33 MB linked into every binary.
 *
 * libicudata.a is the whole ICU data set (~33 MB) as one symbol, icudt78_dat. Ladybird links ICU
 * statically into each of its five processes, so that is ~165 MB of identical bytes on disk and in
 * the image. ICU's standard alternative ("archive" data packaging) is what this sets up:
 *
 *   - this file defines icudt78_dat as an EMPTY data package (ICU's own stubdata/stubdata.cpp,
 *     transcribed), linked INSTEAD of libicudata.a;
 *   - the real data ships once as icudt78l.dat (the official ICU 78.3 data-bin-l release file);
 *   - ICU finds the empty entry point, then opens <data dir>/icudt78l.dat and mmaps it. The data
 *     directory is ICU_DATA in the environment, or u_setDataDirectory() before first use.
 *
 * Unchanged layout from ICU: a 32-byte header, then a table of contents with zero entries.
 */
#include <unicode/udata.h>
#include <unicode/utypes.h>
#include <unicode/uversion.h>

typedef struct {
    uint16_t headerSize;
    uint8_t magic1, magic2;
    UDataInfo info;
    char padding[8];
    uint32_t count, reserved;
    int fakeNameAndData[4];
} ICU_Data_Header;

U_EXPORT const ICU_Data_Header U_ICUDATA_ENTRY_POINT = {
    32,          /* headerSize */
    0xda, 0x27,  /* magic */
    {
        sizeof(UDataInfo),
        0,
#if U_IS_BIG_ENDIAN
        1,
#else
        0,
#endif
        U_CHARSET_FAMILY,
        sizeof(UChar),
        0,
        { 0x54, 0x6f, 0x43, 0x50 }, /* dataFormat "ToCP" */
        { 1, 0, 0, 0 },             /* formatVersion */
        { 0, 0, 0, 0 }              /* dataVersion */
    },
    { 0, 0, 0, 0, 0, 0, 0, 0 },
    0, /* count: no entries — everything comes from the .dat file */
    0,
    { 0, 0, 0, 0 }
};
