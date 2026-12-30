mod fuse_fs;
mod x68fat;

use crate::fuse_fs::FuseManFs;
use crate::x68fat::{list_partitions, X68Volume};
use fuser::MountOption;
use std::path::PathBuf;
use std::process::ExitCode;

fn print_usage() {
    eprintln!(
        "Usage:
  fuseman68k --list-partitions <image.hda|.xdf>
  fuseman68k [-r|--read-only] [-i|--case-insensitive] [-p|--partition <N>] <image.hda|.xdf> <mountpoint>

Options:
  -r, --read-only         Mount read-only
  -i, --case-insensitive  Case-insensitive filename lookup (standard Human68k without TwentyOne +T)
  -p, --partition <N>     Partition index to mount (default: 0)
  --list-partitions       List partitions in the image and exit
  -h, --help              Show this help"
    );
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        print_usage();
        return ExitCode::SUCCESS;
    }

    let mut read_only = false;
    let mut case_sensitive = true;
    let mut partition: usize = 0;
    let mut list_only = false;
    let mut positional: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-r" | "--read-only" => {
                read_only = true;
                i += 1;
            }
            "-i" | "--case-insensitive" => {
                case_sensitive = false;
                i += 1;
            }
            "--list-partitions" => {
                list_only = true;
                i += 1;
            }
            "-p" | "--partition" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --partition requires a number");
                    return ExitCode::FAILURE;
                };
                match val.parse::<usize>() {
                    Ok(n) => partition = n,
                    Err(_) => {
                        eprintln!("error: invalid partition index: {val}");
                        return ExitCode::FAILURE;
                    }
                }
                i += 2;
            }
            other if other.starts_with('-') => {
                eprintln!("error: unknown option: {other}");
                print_usage();
                return ExitCode::FAILURE;
            }
            _ => {
                positional.push(args[i].clone());
                i += 1;
            }
        }
    }

    if list_only {
        let Some(img) = positional.first() else {
            eprintln!("error: --list-partitions requires an image path");
            return ExitCode::FAILURE;
        };
        match list_partitions(img) {
            Ok(parts) => {
                for p in parts {
                    println!(
                        "part {}: name={:?} flags=0x{:02x} offset=0x{:x} size={} MB",
                        p.index,
                        p.name,
                        p.flags,
                        p.start_offset,
                        p.size_bytes / (1024 * 1024)
                    );
                }
                return ExitCode::SUCCESS;
            }
            Err(e) => {
                eprintln!("error: {e}");
                return ExitCode::FAILURE;
            }
        }
    }

    if positional.len() != 2 {
        eprintln!("error: expected <image.hda|.xdf> <mountpoint>");
        print_usage();
        return ExitCode::FAILURE;
    }

    let img_path = PathBuf::from(&positional[0]);
    let mountpoint = PathBuf::from(&positional[1]);

    let vol = match X68Volume::open_with_options(&img_path, partition, read_only, case_sensitive) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error opening {}: {e}", img_path.display());
            return ExitCode::FAILURE;
        }
    };

    eprintln!(
        "fuseman68k: mounting {} (part {} {:?}, OEM={:?}, {:?}, {}B/sec x {} sec/cl, {} free clusters, {}) at {}",
        img_path.display(),
        vol.partition.index,
        vol.partition.name,
        vol.bpb.oem,
        vol.bpb.fat_kind,
        vol.bpb.bytes_per_sector,
        vol.bpb.sectors_per_cluster,
        vol.free_clusters(),
        if read_only { "ro" } else { "rw" },
        mountpoint.display()
    );

    let mut options = vec![
        MountOption::FSName(format!("fuseman68k:{}", img_path.display())),
        MountOption::NoDev,
        MountOption::NoSuid,
    ];
    if read_only {
        options.push(MountOption::RO);
    } else {
        options.push(MountOption::RW);
    }

    let fs = FuseManFs::new(vol);
    if let Err(e) = fuser::mount2(fs, &mountpoint, &options) {
        eprintln!("error mounting FUSE filesystem: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::x68fat::*;
    use std::path::Path;

    #[test]
    fn roundtrip_on_scsiformat_image_copy() {
        let src = Path::new("/home/toyoshim/Work/RinGoTo/disks/HD5_1024.scsiformat.hda");
        if !src.exists() {
            return;
        }
        let tmp = std::env::temp_dir().join("fuseman68k_test_hd5.hda");
        std::fs::copy(src, &tmp).expect("copy test image");

        // Record header/driver/BPB before any writes (0x0000..0x8400)
        let orig_head = &std::fs::read(&tmp).unwrap()[..0x8400];

        {
            let mut vol = X68Volume::open(&tmp, 0, false).expect("open rw");
            assert_eq!(vol.bpb.bytes_per_sector, 1024);
            assert_eq!(vol.bpb.sectors_per_cluster, 1);
            assert_eq!(vol.bpb.fat_kind, FatKind::Fat16);

            let entries = vol.read_dir(0).expect("read root");
            assert!(entries.iter().any(|e| e.name.eq_ignore_ascii_case("HUMAN.SYS")));

            // Create and write a multi-cluster file (35KB)
            let mut e = vol.create_file(0, "RINGOTO.X", ATTR_ARCHIVE).expect("create");
            let payload: Vec<u8> = (0..35152usize).map(|i| (i * 37 + 13) as u8).collect();
            let n = vol.write_file(0, &mut e, 0, &payload).expect("write");
            assert_eq!(n, payload.len());

            // Create subdir and nested file
            let dir = vol.mkdir(0, "TESTDIR").expect("mkdir");
            let mut sub = vol.create_file(dir.start_cluster, "hello_longname.txt", ATTR_ARCHIVE).expect("create sub");
            vol.write_file(dir.start_cluster, &mut sub, 0, b"Hello X68000!").expect("write sub");
            vol.flush_fat().expect("flush");
        }

        // Verify 0x0000..0x8400 was NOT touched by a single byte!
        let after = std::fs::read(&tmp).unwrap();
        assert_eq!(&after[..0x8400], orig_head, "header/driver/BPB must remain untouched");

        // Verify FAT1 and FAT2 are byte-for-byte identical
        let fat1 = &after[0x8400..0x10400];
        let fat2 = &after[0x10400..0x18400];
        assert_eq!(fat1, fat2, "FAT1 and FAT2 must stay synchronized");

        // Reopen read-only and verify contents
        {
            let mut vol = X68Volume::open(&tmp, 0, true).expect("open ro");
            let e = vol.find_entry(0, "RINGOTO.X").unwrap().expect("RINGOTO.X");
            assert_eq!(e.size, 35152);
            let read_back = vol.read_file(e.start_cluster, e.size, 0, e.size as usize).unwrap();
            let expected: Vec<u8> = (0..35152usize).map(|i| (i * 37 + 13) as u8).collect();
            assert_eq!(read_back, expected);

            let dir = vol.find_entry(0, "TESTDIR").unwrap().expect("TESTDIR");
            let sub = vol.find_entry(dir.start_cluster, "hello_longname.txt").unwrap().expect("sub");
            let sub_data = vol.read_file(sub.start_cluster, sub.size, 0, 64).unwrap();
            assert_eq!(sub_data, b"Hello X68000!");
        }

            // Cleanup unlink / rmdir test
        {
            let mut vol = X68Volume::open(&tmp, 0, false).expect("open rw2");
            let dir = vol.find_entry(0, "TESTDIR").unwrap().unwrap();
            vol.unlink(dir.start_cluster, "hello_longname.txt").expect("unlink sub");
            vol.rmdir(0, "TESTDIR").expect("rmdir");
            vol.unlink(0, "RINGOTO.X").expect("unlink");
        }

        // TwentyOne +P +S +T compatibility & validation tests
        {
            let mut vol = X68Volume::open_with_options(&tmp, 0, false, true).expect("open cs");
            // +T: case-sensitive coexistence
            let mut m1 = vol.create_file(0, "Makefile", ATTR_ARCHIVE).expect("Makefile");
            vol.write_file(0, &mut m1, 0, b"UPPER").unwrap();
            let mut m2 = vol.create_file(0, "makefile", ATTR_ARCHIVE).expect("makefile");
            vol.write_file(0, &mut m2, 0, b"lower").unwrap();
            // +P: multiple periods
            let mut p1 = vol.create_file(0, "foo.bar.txt", ATTR_ARCHIVE).expect("multi-dot");
            vol.write_file(0, &mut p1, 0, b"dots").unwrap();
            // +S: embedded spaces
            let mut s1 = vol.create_file(0, "my file.txt", ATTR_ARCHIVE).expect("space");
            vol.write_file(0, &mut s1, 0, b"space").unwrap();
            // Invalid characters -> EINVAL
            let err = vol.create_file(0, "bad:name.txt", ATTR_ARCHIVE).unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
            // Exceeding 18.3 -> ENAMETOOLONG
            let err2 = vol.create_file(0, "1234567890123456789.txt", ATTR_ARCHIVE).unwrap_err();
            assert_eq!(err2.raw_os_error(), Some(libc::ENAMETOOLONG));

            // Verify case-sensitive readback
            let e1 = vol.find_entry(0, "Makefile").unwrap().unwrap();
            let e2 = vol.find_entry(0, "makefile").unwrap().unwrap();
            assert_eq!(vol.read_file(e1.start_cluster, e1.size, 0, 16).unwrap(), b"UPPER");
            assert_eq!(vol.read_file(e2.start_cluster, e2.size, 0, 16).unwrap(), b"lower");
        }

        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn roundtrip_on_human302_xdf_copy() {
        let src = Path::new("/home/toyoshim/Work/msx68k/disks/HUMAN302.XDF");
        if !src.exists() {
            return;
        }
        let tmp = std::env::temp_dir().join("fuseman68k_test_human302.xdf");
        std::fs::copy(src, &tmp).expect("copy xdf test image");

        // Record IPL (sector 0) before any writes
        let orig_ipl = std::fs::read(&tmp).unwrap()[..1024].to_vec();

        {
            let mut vol = X68Volume::open(&tmp, 0, false).expect("open xdf rw");
            assert_eq!(vol.bpb.oem, "X68IPL30");
            assert_eq!(vol.bpb.bytes_per_sector, 1024);
            assert_eq!(vol.bpb.sectors_per_cluster, 1);
            assert_eq!(vol.bpb.num_fats, 2);
            assert_eq!(vol.bpb.reserved_sectors, 1);
            assert_eq!(vol.bpb.root_entries, 192);
            assert_eq!(vol.bpb.total_sectors, 1232);
            assert_eq!(vol.bpb.media, 0xFE);
            assert_eq!(vol.bpb.sectors_per_fat, 2);
            assert_eq!(vol.bpb.fat_kind, FatKind::Fat12);

            let entries = vol.read_dir(0).expect("read xdf root");
            assert!(entries.iter().any(|e| e.name.eq_ignore_ascii_case("HUMAN.SYS")));

            // Create and write a multi-cluster file (spans both even and odd FAT12 entries)
            let mut e = vol.create_file(0, "FAT12TST.BIN", ATTR_ARCHIVE).expect("create");
            let payload: Vec<u8> = (0..5500usize).map(|i| (i * 29 + 7) as u8).collect();
            let n = vol.write_file(0, &mut e, 0, &payload).expect("write");
            assert_eq!(n, payload.len());
            vol.flush_fat().expect("flush");
        }

        let after = std::fs::read(&tmp).unwrap();
        assert_eq!(&after[..1024], &orig_ipl[..], "IPL must remain untouched");
        // FAT1 (0x0400..0x0C00) and FAT2 (0x0C00..0x1400) must stay identical
        assert_eq!(&after[0x0400..0x0C00], &after[0x0C00..0x1400], "FAT1 and FAT2 must stay synchronized");

        {
            let mut vol = X68Volume::open(&tmp, 0, true).expect("open xdf ro");
            let e = vol.find_entry(0, "FAT12TST.BIN").unwrap().expect("FAT12TST.BIN");
            assert_eq!(e.size, 5500);
            let read_back = vol.read_file(e.start_cluster, e.size, 0, e.size as usize).unwrap();
            let expected: Vec<u8> = (0..5500usize).map(|i| (i * 29 + 7) as u8).collect();
            assert_eq!(read_back, expected);
        }

        {
            let mut vol = X68Volume::open(&tmp, 0, false).expect("open xdf rw cleanup");
            vol.unlink(0, "FAT12TST.BIN").expect("unlink");
            vol.flush_fat().expect("flush");
        }

        let _ = std::fs::remove_file(&tmp);
    }
}
