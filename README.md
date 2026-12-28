# fuseman68k

FUSE filesystem for Sharp X68000 Human68k SCSI/SASI disk images (`.hda` / `.hdf`, including BlueSCSI 256/512/1024-byte sector images and raw `.xdf` images).

## Features
- Parses `X68SCSI1` header and `X68K` partition table (256/512/1024-byte sectors, plus raw single-partition images).
- Preserves disk headers, IPL, partition tables, and vendor `.SCHDISK` device drivers untouched when writing files.
- Full read/write Human68k FAT12/FAT16 support:
  - Big-endian BPB and FAT (keeps FAT1 and FAT2 synchronized)
  - Little-endian directory entry cluster/size
  - Human68k 18.3 filenames (`name1[8] + name2[10] + '.' + ext[3]`)
  - Shift-JIS (CP932) ↔ UTF-8 filename conversion
  - `read`, `write`, `create`, `truncate`, `unlink`, `mkdir`, `rmdir`, `rename`, `statfs`
- Read-only mount mode (`-r` / `--read-only`) for safely inspecting real disk images.
- Pure-Rust `fuser` + `fusermount3` (no `libfuse-dev` required).

## Filename Rules & `TwentyOne.x` Compatibility

Human68k natively stores extended **18.3** filenames in each 32-byte directory entry (`name1[8]` + `name2[10]` for up to 18 Shift-JIS bytes of stem, plus `ext[3]` for up to 3 Shift-JIS bytes of extension). `fuseman68k` supports `TwentyOne.x +P +S +T` semantics by default:

| Feature | Behavior in `fuseman68k` | Notes |
| --- | --- | --- |
| **18.3 length** | Up to 18 bytes stem + 3 bytes extension (in Shift-JIS) | Longer names return `ENAMETOOLONG`. |
| **`+T` (Case-sensitive)** | **Enabled by default.** Case is preserved on disk and distinguished on lookup (e.g. `Makefile` and `makefile` can coexist). | Pass `-i` / `--case-insensitive` if mounting for a standard Human68k environment without `TwentyOne +T`. |
| **`+P` (Multiple periods)** | **Supported.** Only the last `.` (when followed by 1–3 bytes) is split into `ext[3]`; earlier dots remain in the 18-byte stem (e.g. `foo.bar.txt`). Leading-dot dotfiles (e.g. `.mint`) are stored in the stem with an empty extension. | Without `TwentyOne +P` on X68000, multi-dot names may not be accessible from standard commands. |
| **`+S` (Spaces)** | **Supported.** Embedded spaces inside filenames are preserved. | Without `TwentyOne +S` on X68000, names containing spaces may not be accessible. |
| **Forbidden characters** | `\`, `:`, `*`, `?`, `"`, `<`, `>`, `\|`, `/` and control characters (`< 0x20`) are rejected with `EINVAL`. | Prevents creating entries unreadable on Human68k. |

## Usage

```bash
# List partitions in a disk image
fuseman68k --list-partitions HD1_1024.hda

# Mount partition 0 read-only
fuseman68k -r HD1_1024.hda /tmp/x68hd

# Mount partition 0 read-write (TwentyOne +P +S +T compatible, case-sensitive)
fuseman68k HD5_1024.hda /tmp/x68hd

# Mount read-write in case-insensitive mode (standard Human68k without TwentyOne +T)
fuseman68k -i HD5_1024.hda /tmp/x68hd

# Unmount
fusermount3 -u /tmp/x68hd
```
