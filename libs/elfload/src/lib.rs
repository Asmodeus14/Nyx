//! Validating ELF64 parser for `execve` (M1-T7).
//!
//! **Why.** The kernel's loader checked only the ELF magic, then trusted every offset in the file.
//! The program-header table and each segment's `p_offset + p_filesz` were read with no bounds, so a
//! crafted file made the kernel copy memory past the end of its buffer into the new process (SEC-08,
//! M1-T3 case B12). `execve` also destroyed the caller's address space before it ever looked at the
//! file, so ANY malformed binary killed the caller (ARCH-P4, case B11).
//!
//! **Contract.** [`parse`] checks everything the loader will later rely on, and returns an
//! [`ElfImage`] that holds only validated numbers. Once `parse` succeeds, the loader can do plain
//! arithmetic: every range is already proven not to overflow, to lie inside the file, and to lie
//! below `user_top`. `execve` calls `parse` BEFORE tearing anything down, so a bad file is ENOEXEC
//! to an intact caller.
//!
//! no_std, no dependencies, no allocation (segments live in a fixed array), so the kernel runs the
//! exact code `cargo test -p nyx-elfload` tests.
#![cfg_attr(not(test), no_std)]

pub const EHDR_SIZE: usize = 64;
pub const PHDR_SIZE: usize = 56;
/// More program headers than any real static binary has. It bounds the work a hostile file can ask
/// for, and the segment table's size.
pub const MAX_PHNUM: usize = 64;
/// The lowest address a segment may occupy: never the null page.
pub const MIN_VADDR: u64 = 0x1000;

pub const PT_LOAD: u32 = 1;
pub const PT_DYNAMIC: u32 = 2;
pub const PT_INTERP: u32 = 3;
pub const PT_PHDR: u32 = 6;
pub const PT_TLS: u32 = 7;
pub const PF_X: u32 = 1;
pub const PF_W: u32 = 2;
pub const PF_R: u32 = 4;
pub const ET_EXEC: u16 = 2;
pub const ET_DYN: u16 = 3;
pub const EM_X86_64: u16 = 62;

/// Why a file was refused. Every variant has its own unit test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElfError {
    TooSmall,
    BadMagic,
    NotElf64,
    NotLittleEndian,
    BadIdentVersion,
    WrongMachine,
    BadType,
    BadPhentsize,
    TooManyPhdrs,
    PhdrTableOutOfBounds,
    NoLoadSegment,
    FileszExceedsMemsz,
    SegmentOffsetOverflow,
    SegmentOutsideFile,
    SegmentVaddrOverflow,
    SegmentAboveUserTop,
    SegmentInNullPage,
    BadAlign,
    TlsOutOfBounds,
    EntryNotExecutable,
    DynamicUnsupported,
    InterpUnsupported,
    /// parse_with_len: the program-header table lies past the prefix given (read more).
    HeadersTruncated,
}

impl ElfError {
    pub fn as_str(self) -> &'static str {
        match self {
            ElfError::TooSmall => "file smaller than an ELF header",
            ElfError::HeadersTruncated => "program headers lie beyond the bytes read",
            ElfError::BadMagic => "bad ELF magic",
            ElfError::NotElf64 => "not ELFCLASS64",
            ElfError::NotLittleEndian => "not little-endian",
            ElfError::BadIdentVersion => "EI_VERSION != 1",
            ElfError::WrongMachine => "e_machine is not x86-64",
            ElfError::BadType => "e_type is not EXEC or DYN",
            ElfError::BadPhentsize => "e_phentsize != 56",
            ElfError::TooManyPhdrs => "more than 64 program headers",
            ElfError::PhdrTableOutOfBounds => "program-header table outside the file",
            ElfError::NoLoadSegment => "no PT_LOAD segment",
            ElfError::FileszExceedsMemsz => "PT_LOAD p_filesz > p_memsz",
            ElfError::SegmentOffsetOverflow => "PT_LOAD p_offset + p_filesz overflows",
            ElfError::SegmentOutsideFile => "PT_LOAD file range past end of file",
            ElfError::SegmentVaddrOverflow => "PT_LOAD p_vaddr + p_memsz overflows",
            ElfError::SegmentAboveUserTop => "PT_LOAD outside user space",
            ElfError::SegmentInNullPage => "PT_LOAD in the null page",
            ElfError::BadAlign => "p_align is not 0 or a power of two",
            ElfError::TlsOutOfBounds => "PT_TLS out of bounds",
            ElfError::EntryNotExecutable => "entry point not inside an executable PT_LOAD",
            ElfError::DynamicUnsupported => "PT_DYNAMIC: dynamic binaries unsupported (static only)",
            ElfError::InterpUnsupported => "PT_INTERP: interpreter unsupported (static only)",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Segment {
    pub offset: u64,
    pub vaddr: u64,
    pub filesz: u64,
    pub memsz: u64,
    pub flags: u32,
}

impl Segment {
    /// First page and page count the segment occupies. It cannot overflow: `parse` bounded
    /// `vaddr + memsz` by user_top, which is far below u64::MAX - 0xFFF.
    pub fn pages(&self) -> (u64, usize) {
        let start = self.vaddr & !0xFFF;
        let end = (self.vaddr + self.memsz + 0xFFF) & !0xFFF;
        (start, ((end - start) / 0x1000) as usize)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tls {
    pub vaddr: u64,
    pub filesz: u64,
    pub memsz: u64,
    pub align: u64,
}

/// A validated image. It is deliberately SMALL (about 100 bytes) and holds no segment table: the
/// first version kept `[Segment; 64]` (2.6 KB), returned it by value, and overflowed a 16 KiB
/// process kernel stack inside `execve`, which double-faulted every boot. Instead it borrows the
/// exact bytes it validated, and `loads()` decodes the PT_LOAD entries from them on demand. Every
/// value it yields was checked by `parse`, and the borrow ties the image to the file it came from.
#[derive(Debug, Clone, Copy)]
pub struct ElfImage<'a> {
    data: &'a [u8],
    pub entry: u64,
    pub phoff: u64,
    pub phentsize: u64,
    pub phnum: u64,
    /// In-memory address of the program-header table (AT_PHDR), or 0 if it is not mapped.
    pub phdr_vaddr: u64,
    pub tls: Option<Tls>,
    nloads: usize,
}

impl<'a> ElfImage<'a> {
    /// The PT_LOAD segments, in file order, each already validated by `parse`.
    pub fn loads(&self) -> impl Iterator<Item = Segment> + 'a {
        let (data, phoff) = (self.data, self.phoff as usize);
        (0..self.phnum as usize).filter_map(move |i| {
            let o = phoff + i * PHDR_SIZE;
            if u32_at(data, o) != PT_LOAD { return None; }
            Some(Segment {
                flags: u32_at(data, o + 4),
                offset: u64_at(data, o + 8),
                vaddr: u64_at(data, o + 16),
                filesz: u64_at(data, o + 32),
                memsz: u64_at(data, o + 40),
            })
        })
    }
    pub fn load_count(&self) -> usize { self.nloads }
}

fn u16_at(d: &[u8], o: usize) -> u16 { u16::from_le_bytes([d[o], d[o + 1]]) }
fn u32_at(d: &[u8], o: usize) -> u32 { u32::from_le_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]]) }
fn u64_at(d: &[u8], o: usize) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&d[o..o + 8]);
    u64::from_le_bytes(b)
}

/// Validate `data` as a static x86-64 ELF executable that loads entirely below `user_top`.
pub fn parse(data: &[u8], user_top: u64) -> Result<ElfImage<'_>, ElfError> {
    parse_with_len(data, data.len() as u64, user_top)
}

/// Validate an executable from a PREFIX of it: `data` is the first bytes of a file whose full
/// length is `file_len`. Every check is the same as `parse`, against the real length — segments
/// must lie inside the FILE — and the ELF header plus the whole program-header table must lie
/// inside `data` (else `HeadersTruncated`: read more and call again).
///
/// Why: execve used to read the whole executable into the kernel heap just to validate it. A
/// Ladybird helper is ~115 MB, the allocation failed, and the kernel panicked. With this the kernel
/// reads only the headers, validates, and copies segments from the file in chunks.
pub fn parse_with_len(data: &[u8], file_len: u64, user_top: u64) -> Result<ElfImage<'_>, ElfError> {
    let len = file_len;
    if (data.len() as u64) > file_len { return Err(ElfError::TooSmall); }
    if data.len() < EHDR_SIZE { return Err(ElfError::TooSmall); }
    if data[0..4] != [0x7F, b'E', b'L', b'F'] { return Err(ElfError::BadMagic); }
    if data[4] != 2 { return Err(ElfError::NotElf64); }
    if data[5] != 1 { return Err(ElfError::NotLittleEndian); }
    if data[6] != 1 { return Err(ElfError::BadIdentVersion); }
    let e_type = u16_at(data, 16);
    if u16_at(data, 18) != EM_X86_64 { return Err(ElfError::WrongMachine); }
    if e_type != ET_EXEC && e_type != ET_DYN { return Err(ElfError::BadType); }
    let entry = u64_at(data, 24);
    let phoff = u64_at(data, 32);
    let phentsize = u16_at(data, 54) as u64;
    let phnum = u16_at(data, 56) as u64;
    if phentsize != PHDR_SIZE as u64 { return Err(ElfError::BadPhentsize); }
    if phnum > MAX_PHNUM as u64 { return Err(ElfError::TooManyPhdrs); }
    let table_end = phnum.checked_mul(phentsize).and_then(|n| phoff.checked_add(n));
    match table_end {
        Some(e) if e <= len => {}
        _ => return Err(ElfError::PhdrTableOutOfBounds),
    }
    // In the file, but not in the prefix we were given: the caller must read further.
    if table_end.unwrap() > data.len() as u64 { return Err(ElfError::HeadersTruncated); }

    let mut img = ElfImage { data, entry, phoff, phentsize, phnum, phdr_vaddr: 0, tls: None, nloads: 0 };

    for i in 0..phnum as usize {
        let o = phoff as usize + i * PHDR_SIZE;
        let p_type = u32_at(data, o);
        let offset = u64_at(data, o + 8);
        let vaddr = u64_at(data, o + 16);
        let filesz = u64_at(data, o + 32);
        let memsz = u64_at(data, o + 40);
        let align = u64_at(data, o + 48);

        match p_type {
            PT_DYNAMIC => return Err(ElfError::DynamicUnsupported),
            PT_INTERP => return Err(ElfError::InterpUnsupported),
            PT_PHDR => img.phdr_vaddr = vaddr,
            PT_TLS => {
                let in_file = offset.checked_add(filesz).map_or(false, |e| e <= len);
                let in_mem = vaddr.checked_add(memsz).map_or(false, |e| e <= user_top);
                if filesz > memsz || !in_file || !in_mem { return Err(ElfError::TlsOutOfBounds); }
                if align != 0 && !align.is_power_of_two() { return Err(ElfError::BadAlign); }
                img.tls = Some(Tls { vaddr, filesz, memsz, align: align.max(1) });
            }
            PT_LOAD => {
                if align != 0 && !align.is_power_of_two() { return Err(ElfError::BadAlign); }
                if filesz > memsz { return Err(ElfError::FileszExceedsMemsz); }
                let file_end = offset.checked_add(filesz).ok_or(ElfError::SegmentOffsetOverflow)?;
                if file_end > len { return Err(ElfError::SegmentOutsideFile); }
                let mem_end = vaddr.checked_add(memsz).ok_or(ElfError::SegmentVaddrOverflow)?;
                if mem_end > user_top { return Err(ElfError::SegmentAboveUserTop); }
                if vaddr < MIN_VADDR { return Err(ElfError::SegmentInNullPage); }
                img.nloads += 1;
                // AT_PHDR, when no PT_PHDR says so: the table lies inside this segment's file image.
                if img.phdr_vaddr == 0 && phoff >= offset && table_end.unwrap() <= file_end {
                    img.phdr_vaddr = vaddr + (phoff - offset);
                }
            }
            _ => {}
        }
    }

    if img.nloads == 0 { return Err(ElfError::NoLoadSegment); }
    let entry_ok = img.loads().any(|s| s.flags & PF_X != 0 && entry >= s.vaddr && entry < s.vaddr + s.memsz);
    if !entry_ok { return Err(ElfError::EntryNotExecutable); }
    Ok(img)
}

#[cfg(test)]
mod tests {
    use super::*;
    const TOP: u64 = 0x0000_8000_0000_0000;
    const V: u64 = 0x4000_0000;

    /// A minimal valid image: one R+X PT_LOAD covering the whole file, entry at its start.
    struct B { d: Vec<u8> }
    impl B {
        fn new() -> B {
            let mut d = vec![0u8; 0x200];
            d[0..4].copy_from_slice(&[0x7F, b'E', b'L', b'F']);
            d[4] = 2; d[5] = 1; d[6] = 1;
            let mut b = B { d };
            b.h16(16, ET_EXEC); b.h16(18, EM_X86_64); b.h32(20, 1);
            b.h64(24, V); b.h64(32, 64); b.h16(52, 64); b.h16(54, 56); b.h16(56, 1);
            b.ph(0, PT_LOAD, PF_R | PF_X, 0, V, 0x200, 0x1000, 0x1000);
            b
        }
        fn h16(&mut self, o: usize, v: u16) -> &mut Self { self.d[o..o + 2].copy_from_slice(&v.to_le_bytes()); self }
        fn h32(&mut self, o: usize, v: u32) -> &mut Self { self.d[o..o + 4].copy_from_slice(&v.to_le_bytes()); self }
        fn h64(&mut self, o: usize, v: u64) -> &mut Self { self.d[o..o + 8].copy_from_slice(&v.to_le_bytes()); self }
        /// Write phdr `i` (the table starts at 64).
        fn ph(&mut self, i: usize, t: u32, f: u32, off: u64, va: u64, fsz: u64, msz: u64, al: u64) -> &mut Self {
            let o = 64 + i * 56;
            if self.d.len() < o + 56 { self.d.resize(o + 56, 0); }
            self.h32(o, t).h32(o + 4, f).h64(o + 8, off).h64(o + 16, va).h64(o + 24, va)
                .h64(o + 32, fsz).h64(o + 40, msz).h64(o + 48, al)
        }
        fn phnum(&mut self, n: u16) -> &mut Self { self.h16(56, n) }
        fn parse(&self) -> Result<ElfImage<'_>, ElfError> { parse(&self.d, TOP) }
    }

    #[test] fn minimal_valid_image_parses() {
        let b = B::new();
        let img = b.parse().unwrap();
        assert_eq!(img.entry, V);
        assert_eq!(img.load_count(), 1);
        assert_eq!(img.loads().next().unwrap().pages(), (V, 1));
        assert_eq!(img.phdr_vaddr, V + 64); // the table is inside the loaded file image
    }
    #[test] fn too_small() { assert_eq!(parse(&[0x7F, b'E', b'L', b'F'], TOP).unwrap_err(), ElfError::TooSmall); }

    // parse_with_len: validating from a header prefix, as execve now does for large binaries.
    #[test] fn prefix_with_real_length_parses_like_the_whole_file() {
        let b = B::new();
        let prefix = &b.d[..64 + 56]; // ELF header + the one phdr
        let img = parse_with_len(prefix, b.d.len() as u64, TOP).unwrap();
        assert_eq!(img.entry, V);
        assert_eq!(img.load_count(), 1);
        assert_eq!(img.loads().next().unwrap().filesz, 0x200);
    }
    #[test] fn prefix_missing_part_of_the_phdr_table_says_read_more() {
        let b = B::new();
        assert_eq!(parse_with_len(&b.d[..64 + 30], b.d.len() as u64, TOP).unwrap_err(), ElfError::HeadersTruncated);
    }
    #[test] fn segments_are_still_checked_against_the_real_file_length() {
        let b = B::new(); // its PT_LOAD claims 0x200 bytes of file
        assert_eq!(parse_with_len(&b.d[..64 + 56], 0x100, TOP).unwrap_err(), ElfError::SegmentOutsideFile);
    }
    #[test] fn prefix_longer_than_the_claimed_file_is_refused() {
        let b = B::new();
        assert_eq!(parse_with_len(&b.d, 0x10, TOP).unwrap_err(), ElfError::TooSmall);
    }
    #[test] fn bad_magic() { let mut b = B::new(); b.d[1] = b'X'; assert_eq!(b.parse().unwrap_err(), ElfError::BadMagic); }
    #[test] fn not_elf64() { let mut b = B::new(); b.d[4] = 1; assert_eq!(b.parse().unwrap_err(), ElfError::NotElf64); }
    #[test] fn not_little_endian() { let mut b = B::new(); b.d[5] = 2; assert_eq!(b.parse().unwrap_err(), ElfError::NotLittleEndian); }
    #[test] fn bad_ident_version() { let mut b = B::new(); b.d[6] = 0; assert_eq!(b.parse().unwrap_err(), ElfError::BadIdentVersion); }
    #[test] fn wrong_machine() { let mut b = B::new(); b.h16(18, 3); assert_eq!(b.parse().unwrap_err(), ElfError::WrongMachine); }
    #[test] fn bad_type() { let mut b = B::new(); b.h16(16, 1); assert_eq!(b.parse().unwrap_err(), ElfError::BadType); }
    #[test] fn dyn_type_accepted() { let mut b = B::new(); b.h16(16, ET_DYN); assert!(b.parse().is_ok()); }
    #[test] fn bad_phentsize() { let mut b = B::new(); b.h16(54, 32); assert_eq!(b.parse().unwrap_err(), ElfError::BadPhentsize); }
    #[test] fn too_many_phdrs() { let mut b = B::new(); b.phnum(65); assert_eq!(b.parse().unwrap_err(), ElfError::TooManyPhdrs); }
    #[test] fn phdr_table_truncated() {
        // B11 case 1: phnum=1 but the file ends right after the ELF header.
        let mut b = B::new(); b.d.truncate(64);
        assert_eq!(b.parse().unwrap_err(), ElfError::PhdrTableOutOfBounds);
    }
    #[test] fn phoff_overflow() { let mut b = B::new(); b.h64(32, u64::MAX - 10); assert_eq!(b.parse().unwrap_err(), ElfError::PhdrTableOutOfBounds); }
    #[test] fn no_load_segment() { let mut b = B::new(); b.ph(0, 4 /* PT_NOTE */, 0, 0, 0, 0, 0, 0); assert_eq!(b.parse().unwrap_err(), ElfError::NoLoadSegment); }
    #[test] fn filesz_exceeds_memsz() { let mut b = B::new(); b.ph(0, PT_LOAD, PF_R | PF_X, 0, V, 0x200, 0x100, 0x1000); assert_eq!(b.parse().unwrap_err(), ElfError::FileszExceedsMemsz); }
    #[test] fn segment_offset_overflow() { let mut b = B::new(); b.ph(0, PT_LOAD, PF_R | PF_X, u64::MAX - 4, V, 0x10, 0x1000, 0x1000); assert_eq!(b.parse().unwrap_err(), ElfError::SegmentOffsetOverflow); }
    #[test] fn segment_offset_past_eof() {
        // B11 case 2.
        let mut b = B::new(); b.ph(0, PT_LOAD, PF_R | PF_X, 0x10000, V, 0x100, 0x100, 0x1000);
        assert_eq!(b.parse().unwrap_err(), ElfError::SegmentOutsideFile);
    }
    #[test] fn segment_filesz_runs_past_eof() {
        // B12: offset 0, filesz 4 KiB past the end of the file. Previously a kernel OOB read.
        let mut b = B::new(); b.d.resize(0x1000, 0); b.ph(0, PT_LOAD, PF_R | PF_X, 0, V, 0x2000, 0x2000, 0x1000);
        assert_eq!(b.parse().unwrap_err(), ElfError::SegmentOutsideFile);
    }
    #[test] fn segment_vaddr_overflow() {
        // B11 case 5.
        let mut b = B::new(); b.h64(24, 0xFFFF_FFFF_FFFF_F000);
        b.ph(0, PT_LOAD, PF_R | PF_X, 0, 0xFFFF_FFFF_FFFF_F000, 0, 0x2000, 0x1000);
        assert_eq!(b.parse().unwrap_err(), ElfError::SegmentVaddrOverflow);
    }
    #[test] fn segment_above_user_top() { let mut b = B::new(); b.ph(0, PT_LOAD, PF_R | PF_X, 0, TOP - 0x1000, 0x200, 0x2000, 0x1000); assert_eq!(b.parse().unwrap_err(), ElfError::SegmentAboveUserTop); }
    #[test] fn segment_ending_exactly_at_user_top_is_allowed() {
        let mut b = B::new(); b.h64(24, TOP - 0x1000); b.ph(0, PT_LOAD, PF_R | PF_X, 0, TOP - 0x1000, 0x200, 0x1000, 0x1000);
        assert!(b.parse().is_ok());
    }
    #[test] fn segment_in_kernel_half() { let mut b = B::new(); b.ph(0, PT_LOAD, PF_R | PF_X, 0, 0xFFFF_9000_0000_0000, 0x200, 0x1000, 0x1000); assert_eq!(b.parse().unwrap_err(), ElfError::SegmentAboveUserTop); }
    #[test] fn segment_in_null_page() { let mut b = B::new(); b.h64(24, 0x10); b.ph(0, PT_LOAD, PF_R | PF_X, 0, 0, 0x200, 0x1000, 0x1000); assert_eq!(b.parse().unwrap_err(), ElfError::SegmentInNullPage); }
    #[test] fn bad_align() { let mut b = B::new(); b.ph(0, PT_LOAD, PF_R | PF_X, 0, V, 0x200, 0x1000, 0x1001); assert_eq!(b.parse().unwrap_err(), ElfError::BadAlign); }
    #[test] fn zero_align_is_allowed() { let mut b = B::new(); b.ph(0, PT_LOAD, PF_R | PF_X, 0, V, 0x200, 0x1000, 0); assert!(b.parse().is_ok()); }
    #[test] fn tls_outside_file() {
        let mut b = B::new(); b.phnum(2); b.ph(1, PT_TLS, PF_R, 0x10000, V + 0x100, 0x10, 0x20, 8);
        assert_eq!(b.parse().unwrap_err(), ElfError::TlsOutOfBounds);
    }
    #[test] fn tls_filesz_exceeds_memsz() {
        let mut b = B::new(); b.phnum(2); b.ph(1, PT_TLS, PF_R, 0x100, V + 0x100, 0x40, 0x20, 8);
        assert_eq!(b.parse().unwrap_err(), ElfError::TlsOutOfBounds);
    }
    #[test] fn tls_valid_is_recorded() {
        let mut b = B::new(); b.phnum(2); b.ph(1, PT_TLS, PF_R, 0x100, V + 0x100, 0x10, 0x20, 8);
        assert_eq!(b.parse().unwrap().tls, Some(Tls { vaddr: V + 0x100, filesz: 0x10, memsz: 0x20, align: 8 }));
    }
    #[test] fn entry_outside_any_segment() { let mut b = B::new(); b.h64(24, V + 0x5000); assert_eq!(b.parse().unwrap_err(), ElfError::EntryNotExecutable); }
    #[test] fn entry_in_non_executable_segment() { let mut b = B::new(); b.ph(0, PT_LOAD, PF_R | PF_W, 0, V, 0x200, 0x1000, 0x1000); assert_eq!(b.parse().unwrap_err(), ElfError::EntryNotExecutable); }
    #[test] fn dynamic_rejected() { let mut b = B::new(); b.phnum(2); b.ph(1, PT_DYNAMIC, PF_R, 0, V, 0, 0, 8); assert_eq!(b.parse().unwrap_err(), ElfError::DynamicUnsupported); }
    #[test] fn interp_rejected() { let mut b = B::new(); b.phnum(2); b.ph(1, PT_INTERP, PF_R, 0, V, 0, 0, 1); assert_eq!(b.parse().unwrap_err(), ElfError::InterpUnsupported); }
    #[test] fn pt_phdr_wins_for_at_phdr() {
        let mut b = B::new(); b.phnum(2); b.ph(1, PT_PHDR, PF_R, 64, V + 0x40, 112, 112, 8);
        assert_eq!(b.parse().unwrap().phdr_vaddr, V + 0x40);
    }
    #[test] fn multi_segment_page_math() {
        let mut b = B::new(); b.phnum(2); b.ph(1, PT_LOAD, PF_R | PF_W, 0x100, V + 0x1F80, 0x80, 0x2100, 0x1000);
        let img = b.parse().unwrap();
        // 0x1F80..0x4080 touches the pages at 0x1000, 0x2000, 0x3000 and 0x4000: 4 pages.
        assert_eq!(img.loads().nth(1).unwrap().pages(), (V + 0x1000, 4));
    }

    /// ACCEPT CORPUS (AC1): every real Nyx binary must parse. Set NYX_ELF_CORPUS to a
    /// comma-separated list of directories. Files there that start with the ELF magic are checked,
    /// recursively. With the variable set, an empty corpus is a FAILURE, so a CI step cannot pass
    /// by finding nothing. Without it, the test is skipped (host-tests has no built image).
    #[test] fn real_binaries_parse() {
        let Ok(dirs) = std::env::var("NYX_ELF_CORPUS") else { eprintln!("NYX_ELF_CORPUS unset: corpus skipped"); return; };
        fn walk(p: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            if let Ok(rd) = std::fs::read_dir(p) {
                for e in rd.flatten() {
                    let q = e.path();
                    if q.is_dir() { walk(&q, out) } else { out.push(q) }
                }
            }
        }
        let mut files = Vec::new();
        for d in dirs.split(',') { walk(std::path::Path::new(d.trim()), &mut files); }
        let (mut ok, mut objects, mut bad) = (0, 0, Vec::new());
        for f in &files {
            let Ok(data) = std::fs::read(f) else { continue };
            if data.len() < 4 || data[0..4] != [0x7F, b'E', b'L', b'F'] { continue; }
            // A relocatable object (.o, e_type ET_REL = 1) is a build intermediate, not something
            // execve could ever be handed. tests/helloc keeps one (nostdlib_rt.o). It is correctly
            // rejected (BadType), and it is not part of the accept corpus.
            if data.len() >= 18 && u16::from_le_bytes([data[16], data[17]]) == 1 { objects += 1; continue; }
            match parse(&data, TOP) {
                Ok(_) => ok += 1,
                Err(e) => bad.push(format!("{}: {}", f.display(), e.as_str())),
            }
        }
        eprintln!("ELF corpus: {} executables parsed, {} rejected ({} relocatable .o skipped)", ok, bad.len(), objects);
        assert!(ok > 0, "NYX_ELF_CORPUS={} contained no ELF files", dirs);
        assert!(bad.is_empty(), "real binaries rejected:\n{}", bad.join("\n"));
    }
}

#[cfg(test)]
mod size_tests {
    /// Regression guard for the double fault: ElfImage travels through execve on a 16 KiB kernel
    /// stack, by value. Keep it small.
    #[test] fn elf_image_stays_small() {
        assert!(core::mem::size_of::<super::ElfImage>() <= 128, "ElfImage is {} bytes", core::mem::size_of::<super::ElfImage>());
    }
}
