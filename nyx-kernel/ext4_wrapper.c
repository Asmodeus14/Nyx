#include "ext4.h"
#include "ext4_mbr.h"
// ext4.h stops at the public API; `struct ext4_inode`'s accessors and the endian helpers live one
// level down, and nyx_fs_stat needs both to read a size out of a raw inode.
#include "ext4_inode.h"
#include "ext4_super.h"
#include <stdint.h>
#include <stdbool.h>

// 1. These are the Rust NVMe functions we will call from C
extern bool nyx_nvme_read_block(uint64_t sector, uint8_t* buf);
extern bool nyx_nvme_write_block(uint64_t sector, const uint8_t* buf);

// 2. Map lwext4 block requests to your Rust NVMe driver
static int bridge_bread(struct ext4_blockdev *bdev, void *buf, uint64_t blk_id, uint32_t blk_cnt) {
    uint8_t* p = (uint8_t*)buf;
    for (uint32_t i = 0; i < blk_cnt; i++) {
        if (!nyx_nvme_read_block(blk_id + i, p + (i * 512))) return EIO;
    }
    return EOK;
}

static int bridge_bwrite(struct ext4_blockdev *bdev, const void *buf, uint64_t blk_id, uint32_t blk_cnt) {
    const uint8_t* p = (const uint8_t*)buf;
    for (uint32_t i = 0; i < blk_cnt; i++) {
        if (!nyx_nvme_write_block(blk_id + i, p + (i * 512))) return EIO;
    }
    return EOK;
}

// Provide dummy open/close functions for safety
static int bridge_open(struct ext4_blockdev *bdev) { return EOK; }
static int bridge_close(struct ext4_blockdev *bdev) { return EOK; }

// 🔥 FIX: The new hardware interface layout expected by modern lwext4
static struct ext4_blockdev_iface nyx_bdif = {
    .open = bridge_open,
    .bread = bridge_bread,
    .bwrite = bridge_bwrite,
    .close = bridge_close,
    .ph_bsize = 512,
    .ph_bcnt = 0, // Set dynamically during mount
};

// 🔥 FIX: The main block device struct now just points to the interface
static struct ext4_blockdev nyx_bdev = {
    .bdif = &nyx_bdif,
    .part_offset = 0,
    .part_size = 0,
};

// ==========================================
// THE API EXPOSED TO RUST
// ==========================================

//  FIX: Now returns 'int' instead of 'bool'
// Add a tracker variable
static bool is_dev_registered = false;

int nyx_fs_mount(uint64_t partition_start_sector, uint64_t total_sectors) {
    nyx_bdev.part_offset = partition_start_sector * 512;
    nyx_bdev.part_size = total_sectors * 512;
    nyx_bdif.ph_bcnt = total_sectors;

    // Only register the device the very first time
    if (!is_dev_registered) {
        ext4_device_register(&nyx_bdev, "nx");
        is_dev_registered = true;
    }

    // Return the exact POSIX error code directly to Rust! (0 = Success)
    return ext4_mount("nx", "/mnt/", false);
}

int nyx_fs_read_file(const char* path, uint32_t offset, uint8_t* buf, uint32_t len) {
    ext4_file f;
    if (ext4_fopen(&f, path, "r") != EOK) return 0;

    // ★ lwext4's ext4_fseek REFUSES an offset past EOF (EINVAL) and leaves the position at 0. The
    // result used to be ignored, so a read past the end returned the file's FIRST bytes instead of
    // EOF. POSIX: a read at or beyond the end returns 0.
    if ((uint64_t)offset >= ext4_fsize(&f)) { ext4_fclose(&f); return 0; }
    if (ext4_fseek(&f, offset, SEEK_SET) != EOK) { ext4_fclose(&f); return 0; }
    size_t bytes_read = 0;
    ext4_fread(&f, buf, len, &bytes_read);
    ext4_fclose(&f);
    
    return (int)bytes_read;
}

int nyx_fs_write_file(const char* path, uint32_t offset, const uint8_t* buf, uint32_t len) {
    ext4_file f;
    // "r+" opens for read/write. If it fails, "w+" creates it.
    if (ext4_fopen(&f, path, "r+") != EOK) {
        if (ext4_fopen(&f, path, "w+") != EOK) return 0;
    }
    
    // ★ A write past EOF must leave a zero-filled gap and land AT `offset`. lwext4's ext4_fseek
    // refuses to seek past EOF and leaves the position at 0, and the result used to be ignored —
    // so the write silently overwrote the START of the file. SQLite does exactly this (journal
    // header is 28 bytes, the first page record goes at sector offset 512), and every ext4
    // database came back empty on reopen. Fill the gap first, as nyx_fs_truncate grows a file.
    uint64_t cur = ext4_fsize(&f);
    if ((uint64_t)offset > cur) {
        static const uint8_t zeros[4096];
        if (ext4_fseek(&f, (int64_t)cur, SEEK_SET) != EOK) { ext4_fclose(&f); return 0; }
        uint64_t gap = (uint64_t)offset - cur;
        while (gap > 0) {
            size_t chunk = gap < sizeof zeros ? (size_t)gap : sizeof zeros;
            size_t wrote = 0;
            if (ext4_fwrite(&f, zeros, chunk, &wrote) != EOK || wrote != chunk) { ext4_fclose(&f); return 0; }
            gap -= wrote;
        }
    }
    if (ext4_fseek(&f, offset, SEEK_SET) != EOK) { ext4_fclose(&f); return 0; }
    size_t bytes_written = 0;
    ext4_fwrite(&f, buf, len, &bytes_written);
    ext4_fclose(&f);
    
    return (int)bytes_written;
}

// truncate(2) / ftruncate(2) on a regular file: shrink, or grow with zeros. Returns 1 on success.
// lwext4's ext4_ftruncate only SHRINKS (a larger size returns EOK and changes nothing), so a grow
// is done here by writing zeros past the end, as POSIX requires the new bytes to read as zero.
int nyx_fs_truncate(const char* path, uint64_t size) {
    ext4_file f;
    if (ext4_fopen(&f, path, "r+") != EOK) return 0;
    uint64_t cur = ext4_fsize(&f);
    int ok = 1;
    if (size < cur) {
        ok = ext4_ftruncate(&f, size) == EOK;
    } else if (size > cur) {
        static const uint8_t zeros[4096];
        ext4_fseek(&f, (int64_t)cur, SEEK_SET);
        uint64_t left = size - cur;
        while (ok && left > 0) {
            size_t chunk = left < sizeof zeros ? (size_t)left : sizeof zeros;
            size_t wrote = 0;
            ok = ext4_fwrite(&f, zeros, chunk, &wrote) == EOK && wrote == chunk;
            left -= wrote;
        }
    }
    ext4_fclose(&f);
    return ok;
}

int nyx_fs_get_size(const char* path) {
    ext4_file f;
    if (ext4_fopen(&f, path, "r") != EOK) return -1;
    int size = (int)ext4_fsize(&f);
    ext4_fclose(&f);
    return size;
}

int nyx_fs_create_dir(const char* path) {
    return ext4_dir_mk(path) == EOK ? 1 : 0;
}

// ==========================================
// DIRECTORY LISTING BRIDGE
// ==========================================
void nyx_fs_list_dir(const char* path, void (*cb)(const char*, unsigned char, void*), void* ctx) {
    ext4_dir dir;
    if (ext4_dir_open(&dir, path) != EOK) return;

    const ext4_direntry *de;
    while ((de = ext4_dir_entry_next(&dir)) != 0) {
        // Copy the non-null-terminated C-string into a safe buffer
        char name_buf[256];
        int len = de->name_length;
        if (len > 255) len = 255;
        
        for(int i = 0; i < len; i++) {
            name_buf[i] = de->name[i];
        }
        name_buf[len] = '\0'; // Null terminate it for Rust

        // Trigger the Rust Callback (Pass the name, the file type, and the memory context)
        cb(name_buf, de->inode_type, ctx);
    }
    
    ext4_dir_close(&dir);
}

int nyx_fs_create_file(const char* path) {
    ext4_file f;
    // ★ An EXISTING file must be left alone. open(O_CREAT) without O_TRUNC calls this on every
    // open, and "w+" truncates: every ext4 file opened that way was silently emptied (SQLite
    // reopens its database with O_RDWR|O_CREAT, and found it empty). O_TRUNC is a separate
    // delete+create in the dispatcher, so truncation never needed to happen here.
    if (ext4_fopen(&f, path, "r+") == EOK) { ext4_fclose(&f); return 1; }
    // "w+" creates an empty file for reading and writing.
    if (ext4_fopen(&f, path, "w+") != EOK) return 0;
    
    // Close it immediately since we just want to create it
    ext4_fclose(&f);
    return 1;
}

// Deletes a file (or an empty directory) from the Ext4 partition
int nyx_fs_delete_file(const char* path) {
    if (ext4_fremove(path) == EOK) {
        return 1; // Success
    }
    return 0; // Failed (e.g., file doesn't exist, or folder not empty)
}

// ==========================================
// METADATA + NAMESPACE BRIDGES  (Phase 1: the POSIX floor)
// ==========================================
//
// These exist because lwext4 already implements all of it. The Phase 1 plan assumed the VFS had no
// inode numbers, no timestamps and no rename/symlink backing, and budgeted three synthesised
// half-answers (st_ino = path hash, st_mtime = RTC-now, rename = honest ENOSYS). Reading the
// vendored ext4.h showed that was wrong on every count — so `stat` reports the real on-disk inode
// and the real mtime, and `rename`/`symlink` do the real thing instead of lying or refusing.

// Fills a caller-provided block with the metadata `stat(2)` needs. Returns 1 on success, 0 if the
// path does not resolve. Every out-param is optional-by-value (written only on success), so a
// partially-failing call cannot leave the caller reading uninitialised fields as real data.
int nyx_fs_stat(const char* path,
                uint32_t* out_mode, uint64_t* out_size, uint32_t* out_ino,
                uint32_t* out_atime, uint32_t* out_mtime, uint32_t* out_ctime) {
    uint32_t mode = 0;
    if (ext4_mode_get(path, &mode) != EOK) return 0;

    // Size comes from the inode, not from fopen: opening a directory fails, and a directory still
    // has a size. ext4_raw_inode_fill gives both the inode number and the raw inode.
    //
    // ext4_inode_get_size DEREFERENCES the superblock (it checks rev_level before folding in
    // size_hi), so it must never be handed NULL — that is a null deref inside kernel C, which on Nyx
    // is a kernel-mode fault and takes the machine down. Fetch the real superblock; if that fails,
    // fall back to the low half of the size, which is correct for anything under 4 GB.
    uint32_t ino = 0;
    struct ext4_inode inode;
    uint64_t size = 0;
    if (ext4_raw_inode_fill(path, &ino, &inode) == EOK) {
        struct ext4_sblock *sb = 0;
        if (ext4_get_sblock("/mnt/", &sb) == EOK && sb) {
            size = ext4_inode_get_size(sb, &inode);
        } else {
            size = (uint64_t)to_le32(inode.size_lo);
        }
    }

    uint32_t atime = 0, mtime = 0, ctime = 0;
    ext4_atime_get(path, &atime);
    ext4_mtime_get(path, &mtime);
    ext4_ctime_get(path, &ctime);

    *out_mode  = mode;
    *out_size  = size;
    *out_ino   = ino;
    *out_atime = atime;
    *out_mtime = mtime;
    *out_ctime = ctime;
    return 1;
}

// Removes an EMPTY directory. `ext4_fremove` is the file path and fails on a directory, so rmdir
// needs its own call — conflating them is how "rmdir succeeded" ends up meaning nothing happened.
int nyx_fs_remove_dir(const char* path) {
    return ext4_dir_rm(path) == EOK ? 1 : 0;
}

int nyx_fs_rename(const char* path, const char* new_path) {
    return ext4_frename(path, new_path) == EOK ? 1 : 0;
}

// Hard link: a second directory entry for the inode at `path` (lwext4 refuses directories).
int nyx_fs_link(const char* path, const char* new_path) {
    return ext4_flink(path, new_path) == EOK ? 1 : 0;
}

int nyx_fs_symlink(const char* target, const char* path) {
    return ext4_fsymlink(target, path) == EOK ? 1 : 0;
}

// The target text of a symlink, NOT NUL-terminated (readlink(2) semantics). 1 on success with the
// byte count in *out_len; 0 if the path is missing or not a symlink.
int nyx_fs_readlink(const char* path, char* buf, size_t bufsize, size_t* out_len) {
    return ext4_readlink(path, buf, bufsize, out_len) == EOK ? 1 : 0;
}

// type: 0 = any, otherwise an EXT4_DE_* constant (EXT4_DE_DIR = 2, EXT4_DE_REG_FILE = 1).
int nyx_fs_exists(const char* path, int type) {
    return ext4_inode_exist(path, type) == EOK ? 1 : 0;
}
// Forces the block cache to flush its journal to the physical NVMe drive
int nyx_fs_sync(const char* path) {
    if (ext4_cache_flush(path) == EOK) {
        return 1;
    }
    return 0;
}

// ==========================================
// FILESYSTEM CAPACITY (statfs)
// ==========================================
// Reports total/free bytes of the mounted ext4 partition. lwext4 already computes this in
// ext4_mount_point_stats; we just surface it. The mount point is "/mnt/" (see nyx_fs_mount above).
// Returns 0 on success, -1 on failure.
int nyx_fs_statfs(uint64_t* total_bytes, uint64_t* free_bytes, uint32_t* block_size) {
    struct ext4_mount_stats s;
    if (ext4_mount_point_stats("/mnt/", &s) != EOK) return -1;
    *total_bytes = (uint64_t)s.blocks_count * (uint64_t)s.block_size;
    *free_bytes  = (uint64_t)s.free_blocks_count * (uint64_t)s.block_size;
    *block_size  = s.block_size;
    return 0;
}