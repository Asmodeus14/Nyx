use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::{String, ToString};
use core::str;

/// Where the installer remembers what it last wrote: one line per entry, `<kind> <size> <mtime>
/// <path>[ -> <link target>]`, with the size and mtime copied from the entry's tar header.
const MANIFEST: &str = "/mnt/nvme/.initrd-manifest";

/// Unpacks the initrd (the bootloader's ramdisk) onto the mounted ext4 drive under /mnt/nvme.
///
/// ★ INCREMENTAL. Every boot used to rewrite every byte, which was tolerable at a few MB and is
/// not at hundreds (the Ladybird bundle ships here). An entry whose tar header size + mtime match
/// the manifest from the last install, and whose file is still present at that size, is skipped.
/// A changed file is DELETED before it is rewritten: `VFS.write_file` does not truncate, so writing
/// a shorter file over a longer one used to leave the old tail in place.
///
/// Understands: regular files ('0'/NUL, including empty ones), directories ('5'), HARD LINKS ('1':
/// the multi-call Ladybird binary ships its helpers as hard links to one file), and GNU long names
/// ('L': a path over 100 bytes arrives as a `././@LongLink` entry carrying the real name).
pub fn extract_tar_to_ext4(tar_data: &'static [u8]) {
    crate::vga_println!("[INSTALLER] Installing the initrd onto the NVMe ext4 partition...");
    let previous = load_manifest();
    let mut manifest = String::new();
    let (mut written, mut skipped, mut linked, mut bytes) = (0u32, 0u32, 0u32, 0u64);
    let mut long_name: Option<String> = None;
    // Files rewritten in THIS pass. A hard link to one must be redone even if its own manifest line
    // is unchanged: the old link still names the deleted file's inode, not the new one.
    let mut rewritten: BTreeSet<String> = BTreeSet::new();
    let mut offset = 0;

    while offset + 512 <= tar_data.len() {
        let header = &tar_data[offset..offset + 512];
        if header[0] == 0 { break; } // Two null blocks indicate the end of the archive

        let size = octal(&header[124..136]);
        let mtime = octal(&header[136..148]);
        let typeflag = header[156];
        offset += 512;
        if offset + size > tar_data.len() {
            crate::vga_println!("[INSTALLER] ERROR: truncated archive (entry runs past the ramdisk)");
            break;
        }
        let data = &tar_data[offset..offset + size];
        offset += (size + 511) & !511; // next 512-byte block boundary

        if typeflag == b'L' {
            // GNU long name: this entry's DATA is the name of the next entry.
            long_name = Some(cstr(data).to_string());
            continue;
        }
        let name = match long_name.take() {
            Some(n) => n,
            None => cstr(&header[..100]).to_string(),
        };
        let clean = name.trim_start_matches("./").trim_end_matches('/');
        if clean.is_empty() { continue; }
        let path = format!("/mnt/nvme/{}", clean);

        match typeflag {
            b'5' => {
                crate::vfs::VFS.create_dir(&path);
            }
            b'1' => {
                // Hard link to an earlier entry of this archive.
                let target = format!("/mnt/nvme/{}", cstr(&header[157..257]).trim_start_matches("./"));
                let line = format!("L {} {} {} -> {}\n", size, mtime, path, target);
                let unchanged = previous.get(&path).map_or(false, |l| *l == line)
                    && !rewritten.contains(&target)
                    && crate::vfs::VFS.stat(&path).is_some();
                if !unchanged {
                    crate::vfs::VFS.delete_file(&path);
                    if let Err(e) = crate::vfs::VFS.link(&target, &path) {
                        crate::vga_println!("[INSTALLER] link {} -> {} failed ({})", path, target, e);
                        continue;
                    }
                    linked += 1;
                }
                manifest.push_str(&line);
            }
            b'0' | 0 => {
                let line = format!("F {} {} {}\n", size, mtime, path);
                let unchanged = previous.get(&path).map_or(false, |l| *l == line)
                    && crate::vfs::VFS.stat(&path).map_or(false, |st| st.size == size as u64);
                if unchanged {
                    skipped += 1;
                } else {
                    // Delete first: write_file does not truncate (and a stale hard link must be
                    // broken, not written through).
                    crate::vfs::VFS.delete_file(&path);
                    let ok = if size == 0 {
                        crate::vfs::VFS.create_file(&path)
                    } else {
                        crate::vfs::VFS.write_file(&path, data)
                    };
                    if !ok {
                        crate::vga_println!("[INSTALLER] write {} failed", path);
                        continue; // not recorded, so the next boot retries it
                    }
                    written += 1;
                    bytes += size as u64;
                    rewritten.insert(path.clone());
                }
                manifest.push_str(&line);
            }
            _ => {} // symlinks, devices, ...: nothing in the initrd uses them
        }
    }

    crate::vfs::VFS.delete_file(MANIFEST);
    crate::vfs::VFS.write_file(MANIFEST, manifest.as_bytes());
    crate::vga_println!(
        "[INSTALLER] {} written ({} KiB), {} unchanged, {} hard links",
        written, (bytes / 1024) as u32, skipped, linked
    );
    crate::serial_println!(
        "[INSTALLER] {} written ({} KiB), {} unchanged, {} hard links",
        written, (bytes / 1024) as u32, skipped, linked
    );
}

/// The previous install's manifest, keyed by path, each value the whole line it was recorded as.
fn load_manifest() -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let Some(bytes) = crate::vfs::VFS.read_file_alloc(MANIFEST) else { return map };
    let Ok(text) = str::from_utf8(&bytes) else { return map };
    for line in text.lines() {
        // "<kind> <size> <mtime> <path>[ -> <target>]": the path is the 4th field.
        let mut parts = line.splitn(4, ' ');
        let (Some(_), Some(_), Some(_), Some(rest)) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let path = rest.split(" -> ").next().unwrap_or(rest);
        map.insert(path.to_string(), format!("{}\n", line));
    }
    map
}

/// A NUL-terminated (or field-filling) string from a tar header field.
fn cstr(field: &[u8]) -> &str {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    str::from_utf8(&field[..end]).unwrap_or("")
}

/// A tar numeric field: octal digits, padded with spaces/NULs.
fn octal(field: &[u8]) -> usize {
    let s = cstr(field).trim();
    usize::from_str_radix(s, 8).unwrap_or(0)
}
