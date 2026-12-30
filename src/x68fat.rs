use encoding_rs::SHIFT_JIS;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const ATTR_READONLY: u8 = 0x01;
#[allow(dead_code)]
pub const ATTR_HIDDEN: u8 = 0x02;
#[allow(dead_code)]
pub const ATTR_SYSTEM: u8 = 0x04;
pub const ATTR_VOLUME: u8 = 0x08;
pub const ATTR_DIR: u8 = 0x10;
pub const ATTR_ARCHIVE: u8 = 0x20;

#[derive(Debug, Clone)]
pub struct PartitionInfo {
    pub index: usize,
    pub name: String,
    pub flags: u8,
    pub start_offset: u64,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FatKind {
    Fat12,
    Fat16,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Bpb {
    pub oem: String,
    pub bytes_per_sector: u32,
    pub sectors_per_cluster: u32,
    pub num_fats: u32,
    pub reserved_sectors: u32,
    pub root_entries: u32,
    pub total_sectors: u32,
    pub media: u8,
    pub sectors_per_fat: u32,
    pub fat_kind: FatKind,
    pub fat_offset: u64,
    pub root_offset: u64,
    pub root_bytes: u32,
    pub data_offset: u64,
    pub total_clusters: u32,
}

impl Bpb {
    pub fn cluster_bytes(&self) -> u32 {
        self.bytes_per_sector * self.sectors_per_cluster
    }

    pub fn cluster_offset(&self, cluster: u16) -> u64 {
        self.data_offset + ((cluster as u64 - 2) * self.cluster_bytes() as u64)
    }

    pub fn eoc_threshold(&self) -> u16 {
        match self.fat_kind {
            FatKind::Fat12 => 0x0FF8,
            FatKind::Fat16 => 0xFFF8,
        }
    }

    pub fn eoc_value(&self) -> u16 {
        match self.fat_kind {
            FatKind::Fat12 => 0x0FFF,
            FatKind::Fat16 => 0xFFFF,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DirEntry {
    /// Index of this 32-byte entry within the directory's logical byte stream.
    pub slot_index: usize,
    pub name: String,
    pub attr: u8,
    pub time: u16,
    pub date: u16,
    pub start_cluster: u16,
    pub size: u32,
}

impl DirEntry {
    pub fn is_dir(&self) -> bool {
        (self.attr & ATTR_DIR) != 0
    }

    pub fn mtime(&self) -> SystemTime {
        dos_datetime_to_system_time(self.date, self.time)
    }
}

pub fn list_partitions<P: AsRef<Path>>(path: P) -> io::Result<Vec<PartitionInfo>> {
    let mut f = File::open(path)?;
    let file_len = f.metadata()?.len();
    let mut head = [0u8; 16];
    f.read_exact(&mut head)?;

    let mut parts = Vec::new();
    if &head[0..8] == b"X68SCSI1" && file_len >= 0x0C00 {
        f.seek(SeekFrom::Start(0x0800))?;
        let mut pt = [0u8; 512];
        f.read_exact(&mut pt)?;
        if &pt[0..4] == b"X68K" {
            for i in 0..15 {
                let ent = &pt[16 + i * 16..32 + i * 16];
                let raw_start = u32::from_be_bytes(ent[8..12].try_into().unwrap());
                let raw_size = u32::from_be_bytes(ent[12..16].try_into().unwrap());
                if raw_start == 0 && raw_size == 0 {
                    continue;
                }
                let flags = (raw_start >> 24) as u8;
                let start_rec = (raw_start & 0x00FF_FFFF) as u64;
                let size_rec = raw_size as u64;
                let name = String::from_utf8_lossy(&ent[0..8])
                    .trim_end_matches(|c| c == '\0' || c == ' ')
                    .to_string();
                let start_offset = start_rec * 1024;
                let size_bytes = size_rec * 1024;
                if start_offset < file_len {
                    parts.push(PartitionInfo {
                        index: i,
                        name,
                        flags,
                        start_offset,
                        size_bytes,
                    });
                }
            }
            if !parts.is_empty() {
                return Ok(parts);
            }
        }
    }

    // Fallback: raw single-partition image (e.g. .xdf or partition dump)
    parts.push(PartitionInfo {
        index: 0,
        name: "RAW".to_string(),
        flags: 0,
        start_offset: 0,
        size_bytes: file_len,
    });
    Ok(parts)
}

pub struct X68Volume {
    file: File,
    pub read_only: bool,
    pub case_sensitive: bool,
    pub partition: PartitionInfo,
    pub bpb: Bpb,
    fat: Vec<u8>,
}

impl X68Volume {
    pub fn open<P: AsRef<Path>>(
        path: P,
        partition_index: usize,
        read_only: bool,
    ) -> io::Result<Self> {
        Self::open_with_options(path, partition_index, read_only, true)
    }

    pub fn open_with_options<P: AsRef<Path>>(
        path: P,
        partition_index: usize,
        read_only: bool,
        case_sensitive: bool,
    ) -> io::Result<Self> {
        let parts = list_partitions(&path)?;
        let partition = parts
            .into_iter()
            .find(|p| p.index == partition_index)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("partition {partition_index} not found"),
                )
            })?;

        let mut file = OpenOptions::new()
            .read(true)
            .write(!read_only)
            .open(&path)?;

        let bpb = Self::read_bpb(&mut file, partition.start_offset, partition.size_bytes)?;
        let fat_len = (bpb.sectors_per_fat * bpb.bytes_per_sector) as usize;
        let mut fat = vec![0u8; fat_len];
        file.seek(SeekFrom::Start(bpb.fat_offset))?;
        file.read_exact(&mut fat)?;

        Ok(Self {
            file,
            read_only,
            case_sensitive,
            partition,
            bpb,
            fat,
        })
    }

    fn build_bpb(
        part_off: u64,
        oem: String,
        bytes_per_sector: u32,
        sectors_per_cluster: u32,
        num_fats: u32,
        reserved_sectors: u32,
        root_entries: u32,
        total_sectors: u32,
        media: u8,
        sectors_per_fat: u32,
    ) -> Option<Bpb> {
        if !matches!(bytes_per_sector, 256 | 512 | 1024 | 2048)
            || sectors_per_cluster == 0
            || !sectors_per_cluster.is_power_of_two()
            || num_fats == 0
            || num_fats > 4
            || reserved_sectors == 0
            || root_entries == 0
            || sectors_per_fat == 0
            || total_sectors == 0
        {
            return None;
        }

        let fat_offset = part_off + (reserved_sectors as u64 * bytes_per_sector as u64);
        let root_offset =
            fat_offset + (num_fats as u64 * sectors_per_fat as u64 * bytes_per_sector as u64);
        let root_bytes = root_entries * 32;
        let root_sectors = (root_bytes + bytes_per_sector - 1) / bytes_per_sector;
        let data_offset = root_offset + (root_sectors as u64 * bytes_per_sector as u64);
        let data_start_sec = reserved_sectors + num_fats * sectors_per_fat + root_sectors;
        if total_sectors <= data_start_sec {
            return None;
        }
        let data_sectors = total_sectors - data_start_sec;
        let total_clusters = data_sectors / sectors_per_cluster;
        if total_clusters == 0 {
            return None;
        }

        // Determine FAT12 vs FAT16 by cluster count and FAT table capacity
        let fat_bytes = sectors_per_fat * bytes_per_sector;
        let fat_kind = if total_clusters < 4085 && (total_clusters + 2) * 2 > fat_bytes {
            FatKind::Fat12
        } else if total_clusters < 4085 && media == 0xFE {
            FatKind::Fat12
        } else {
            FatKind::Fat16
        };

        Some(Bpb {
            oem,
            bytes_per_sector,
            sectors_per_cluster,
            num_fats,
            reserved_sectors,
            root_entries,
            total_sectors,
            media,
            sectors_per_fat,
            fat_kind,
            fat_offset,
            root_offset,
            root_bytes,
            data_offset,
            total_clusters,
        })
    }

    fn read_bpb(file: &mut File, part_off: u64, part_size: u64) -> io::Result<Bpb> {
        file.seek(SeekFrom::Start(part_off))?;
        let mut sec = [0u8; 64];
        file.read_exact(&mut sec)?;

        // 1. Human68k HD BPB (big-endian at offset 0x12)
        let be_oem = String::from_utf8_lossy(&sec[0x02..0x12])
            .trim_end_matches(|c| c == '\0' || c == ' ')
            .to_string();
        let be_bps = u16::from_be_bytes([sec[0x12], sec[0x13]]) as u32;
        let be_spc = sec[0x14] as u32;
        let be_num_fats = sec[0x15] as u32;
        let be_reserved = u16::from_be_bytes([sec[0x16], sec[0x17]]) as u32;
        let be_root_entries = u16::from_be_bytes([sec[0x18], sec[0x19]]) as u32;
        let be_tot16 = u16::from_be_bytes([sec[0x1A], sec[0x1B]]) as u32;
        let be_media = sec[0x1C];
        let be_spf = sec[0x1D] as u32;
        let be_tot32 = u32::from_be_bytes([sec[0x1E], sec[0x1F], sec[0x20], sec[0x21]]);
        let be_total_sectors = if be_tot16 != 0 { be_tot16 } else { be_tot32 };

        if let Some(bpb) = Self::build_bpb(
            part_off,
            be_oem,
            be_bps,
            be_spc,
            be_num_fats,
            be_reserved,
            be_root_entries,
            be_total_sectors,
            be_media,
            be_spf,
        ) {
            return Ok(bpb);
        }

        // 2. DOS-compatible BPB (little-endian at offset 0x0B, used by X68000 .XDF / .2hd floppies)
        let le_oem = String::from_utf8_lossy(&sec[0x03..0x0B])
            .trim_end_matches(|c| c == '\0' || c == ' ')
            .to_string();
        let le_bps = u16::from_le_bytes([sec[0x0B], sec[0x0C]]) as u32;
        let le_spc = sec[0x0D] as u32;
        let le_reserved = u16::from_le_bytes([sec[0x0E], sec[0x0F]]) as u32;
        let le_num_fats = sec[0x10] as u32;
        let le_root_entries = u16::from_le_bytes([sec[0x11], sec[0x12]]) as u32;
        let le_tot16 = u16::from_le_bytes([sec[0x13], sec[0x14]]) as u32;
        let le_media = sec[0x15];
        let le_spf = u16::from_le_bytes([sec[0x16], sec[0x17]]) as u32;
        let le_tot32 = u32::from_le_bytes([sec[0x20], sec[0x21], sec[0x22], sec[0x23]]);
        let le_total_sectors = if le_tot16 != 0 { le_tot16 } else { le_tot32 };

        if let Some(bpb) = Self::build_bpb(
            part_off,
            le_oem,
            le_bps,
            le_spc,
            le_num_fats,
            le_reserved,
            le_root_entries,
            le_total_sectors,
            le_media,
            le_spf,
        ) {
            return Ok(bpb);
        }

        // 3. Fallback for headerless/non-standard 2HD .xdf floppy images (1,261,568 bytes)
        const XDF_2HD_SIZE: u64 = 77 * 2 * 8 * 1024;
        if part_off == 0 && part_size == XDF_2HD_SIZE {
            let mut fat_sig = [0u8; 3];
            if file.seek(SeekFrom::Start(1024)).is_ok() && file.read_exact(&mut fat_sig).is_ok() {
                if fat_sig == [0xFE, 0xFF, 0xFF] {
                    if let Some(bpb) = Self::build_bpb(
                        0,
                        "X68-2HD".to_string(),
                        1024,
                        1,
                        2,
                        1,
                        192,
                        1232,
                        0xFE,
                        2,
                    ) {
                        return Ok(bpb);
                    }
                }
            }
        }

        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "invalid Human68k/DOS BPB at 0x{part_off:x}: be(bps={be_bps}, spc={be_spc}, fats={be_num_fats}, spf={be_spf}), le(bps={le_bps}, spc={le_spc}, fats={le_num_fats}, spf={le_spf})"
            ),
        ))
    }

    fn max_cluster(&self) -> u16 {
        let max_by_data = (self.bpb.total_clusters + 1).min(0xFFEF) as u16;
        let max_by_fat = match self.bpb.fat_kind {
            FatKind::Fat16 => ((self.fat.len() / 2).saturating_sub(1)).min(0xFFEF) as u16,
            FatKind::Fat12 => (((self.fat.len() * 2) / 3).saturating_sub(1)).min(0x0FEF) as u16,
        };
        max_by_data.min(max_by_fat)
    }

    pub fn get_fat(&self, cluster: u16) -> u16 {
        match self.bpb.fat_kind {
            FatKind::Fat16 => {
                let off = (cluster as usize) * 2;
                if off + 2 > self.fat.len() {
                    return 0xFFFF;
                }
                u16::from_be_bytes([self.fat[off], self.fat[off + 1]])
            }
            FatKind::Fat12 => {
                let off = (cluster as usize * 3) / 2;
                if off + 2 > self.fat.len() {
                    return 0x0FFF;
                }
                let v = (self.fat[off] as u16) | ((self.fat[off + 1] as u16) << 8);
                if (cluster & 1) != 0 {
                    v >> 4
                } else {
                    v & 0x0FFF
                }
            }
        }
    }

    fn set_fat(&mut self, cluster: u16, val: u16) -> io::Result<()> {
        if self.read_only {
            return Err(io::Error::from_raw_os_error(libc::EROFS));
        }
        match self.bpb.fat_kind {
            FatKind::Fat16 => {
                let off = (cluster as usize) * 2;
                if off + 2 > self.fat.len() {
                    return Err(io::Error::new(io::ErrorKind::InvalidInput, "FAT index OOB"));
                }
                let b = val.to_be_bytes();
                self.fat[off] = b[0];
                self.fat[off + 1] = b[1];
            }
            FatKind::Fat12 => {
                let off = (cluster as usize * 3) / 2;
                if off + 2 > self.fat.len() {
                    return Err(io::Error::new(io::ErrorKind::InvalidInput, "FAT index OOB"));
                }
                let v = val & 0x0FFF;
                if (cluster & 1) != 0 {
                    self.fat[off] = (self.fat[off] & 0x0F) | ((v & 0x0F) << 4) as u8;
                    self.fat[off + 1] = (v >> 4) as u8;
                } else {
                    self.fat[off] = (v & 0xFF) as u8;
                    self.fat[off + 1] = (self.fat[off + 1] & 0xF0) | ((v >> 8) as u8);
                }
            }
        }
        Ok(())
    }

    pub fn flush_fat(&mut self) -> io::Result<()> {
        if self.read_only {
            return Ok(());
        }
        let fat_len = self.fat.len() as u64;
        for i in 0..self.bpb.num_fats as u64 {
            self.file.seek(SeekFrom::Start(self.bpb.fat_offset + i * fat_len))?;
            self.file.write_all(&self.fat)?;
        }
        self.file.flush()?;
        Ok(())
    }

    pub fn free_clusters(&self) -> u32 {
        let max_c = self.max_cluster();
        let mut free = 0u32;
        for c in 2..=max_c {
            if self.get_fat(c) == 0 {
                free += 1;
            }
        }
        free
    }

    fn alloc_cluster(&mut self) -> io::Result<u16> {
        if self.read_only {
            return Err(io::Error::from_raw_os_error(libc::EROFS));
        }
        let max_c = self.max_cluster();
        for c in 2..=max_c {
            if self.get_fat(c) == 0 {
                let eoc = self.bpb.eoc_value();
                self.set_fat(c, eoc)?;
                // Zero-initialize newly allocated cluster
                let zeros = vec![0u8; self.bpb.cluster_bytes() as usize];
                self.file.seek(SeekFrom::Start(self.bpb.cluster_offset(c)))?;
                self.file.write_all(&zeros)?;
                return Ok(c);
            }
        }
        Err(io::Error::from_raw_os_error(libc::ENOSPC))
    }

    fn free_chain(&mut self, start_cluster: u16) -> io::Result<()> {
        if start_cluster < 2 {
            return Ok(());
        }
        let chain = self.cluster_chain(start_cluster);
        for c in chain {
            self.set_fat(c, 0)?;
        }
        Ok(())
    }

    pub fn cluster_chain(&self, start_cluster: u16) -> Vec<u16> {
        let mut chain = Vec::new();
        if start_cluster < 2 {
            return chain;
        }
        let eoc = self.bpb.eoc_threshold();
        let max_c = self.max_cluster();
        let mut cur = start_cluster;
        let limit = (self.bpb.total_clusters as usize).min(65536);
        while cur >= 2 && cur <= max_c && chain.len() < limit {
            chain.push(cur);
            let next = self.get_fat(cur);
            if next >= eoc || next < 2 {
                break;
            }
            cur = next;
        }
        chain
    }

    fn read_dir_raw(&mut self, dir_cluster: u16) -> io::Result<Vec<u8>> {
        if dir_cluster == 0 {
            let mut buf = vec![0u8; self.bpb.root_bytes as usize];
            self.file.seek(SeekFrom::Start(self.bpb.root_offset))?;
            self.file.read_exact(&mut buf)?;
            Ok(buf)
        } else {
            let chain = self.cluster_chain(dir_cluster);
            let cb = self.bpb.cluster_bytes() as usize;
            let mut buf = vec![0u8; chain.len() * cb];
            for (i, &c) in chain.iter().enumerate() {
                self.file.seek(SeekFrom::Start(self.bpb.cluster_offset(c)))?;
                self.file.read_exact(&mut buf[i * cb..(i + 1) * cb])?;
            }
            Ok(buf)
        }
    }

    fn write_dir_slot(&mut self, dir_cluster: u16, slot_index: usize, raw32: &[u8; 32]) -> io::Result<()> {
        if self.read_only {
            return Err(io::Error::from_raw_os_error(libc::EROFS));
        }
        let byte_off = slot_index * 32;
        if dir_cluster == 0 {
            if byte_off + 32 > self.bpb.root_bytes as usize {
                return Err(io::Error::from_raw_os_error(libc::ENOSPC));
            }
            self.file.seek(SeekFrom::Start(self.bpb.root_offset + byte_off as u64))?;
            self.file.write_all(raw32)?;
            self.file.flush()?;
            Ok(())
        } else {
            let cb = self.bpb.cluster_bytes() as usize;
            let chain = self.cluster_chain(dir_cluster);
            let cl_idx = byte_off / cb;
            let in_cl = byte_off % cb;
            if cl_idx >= chain.len() {
                return Err(io::Error::from_raw_os_error(libc::ENOSPC));
            }
            let off = self.bpb.cluster_offset(chain[cl_idx]) + in_cl as u64;
            self.file.seek(SeekFrom::Start(off))?;
            self.file.write_all(raw32)?;
            self.file.flush()?;
            Ok(())
        }
    }

    pub fn read_dir(&mut self, dir_cluster: u16) -> io::Result<Vec<DirEntry>> {
        let raw = self.read_dir_raw(dir_cluster)?;
        let mut out = Vec::new();
        for (slot_index, chunk) in raw.chunks_exact(32).enumerate() {
            let first = chunk[0];
            if first == 0x00 {
                break;
            }
            if first == 0xE5 {
                continue;
            }
            let attr = chunk[11];
            if (attr & ATTR_VOLUME) != 0 {
                continue;
            }
            let name = decode_human68k_name(chunk);
            let time = u16::from_le_bytes([chunk[22], chunk[23]]);
            let date = u16::from_le_bytes([chunk[24], chunk[25]]);
            let start_cluster = u16::from_le_bytes([chunk[26], chunk[27]]);
            let size = u32::from_le_bytes([chunk[28], chunk[29], chunk[30], chunk[31]]);
            out.push(DirEntry {
                slot_index,
                name,
                attr,
                time,
                date,
                start_cluster,
                size,
            });
        }
        Ok(out)
    }

    pub fn find_entry(&mut self, dir_cluster: u16, name: &str) -> io::Result<Option<DirEntry>> {
        let entries = self.read_dir(dir_cluster)?;
        // Exact match first (TwentyOne +T case-sensitive mode)
        if let Some(e) = entries.iter().find(|e| e.name == name) {
            return Ok(Some(e.clone()));
        }
        if self.case_sensitive {
            return Ok(None);
        }
        let lower = name.to_ascii_lowercase();
        Ok(entries.into_iter().find(|e| e.name.to_ascii_lowercase() == lower))
    }

    pub fn read_file(
        &mut self,
        start_cluster: u16,
        file_size: u32,
        offset: u64,
        len: usize,
    ) -> io::Result<Vec<u8>> {
        if offset >= file_size as u64 || len == 0 || start_cluster < 2 {
            return Ok(Vec::new());
        }
        let to_read = (len as u64).min(file_size as u64 - offset) as usize;
        let chain = self.cluster_chain(start_cluster);
        let cb = self.bpb.cluster_bytes() as usize;
        let mut out = Vec::with_capacity(to_read);
        let mut rem = to_read;
        let mut pos = offset as usize;

        while rem > 0 {
            let cl_idx = pos / cb;
            let in_cl = pos % cb;
            if cl_idx >= chain.len() {
                break;
            }
            let n = rem.min(cb - in_cl);
            let off = self.bpb.cluster_offset(chain[cl_idx]) + in_cl as u64;
            self.file.seek(SeekFrom::Start(off))?;
            let start_len = out.len();
            out.resize(start_len + n, 0);
            self.file.read_exact(&mut out[start_len..])?;
            pos += n;
            rem -= n;
        }
        Ok(out)
    }

    fn ensure_clusters(&mut self, start_cluster: u16, needed_bytes: u64) -> io::Result<u16> {
        let cb = self.bpb.cluster_bytes() as u64;
        let needed_clusters = if needed_bytes == 0 {
            0
        } else {
            ((needed_bytes + cb - 1) / cb) as usize
        };
        if needed_clusters == 0 {
            return Ok(start_cluster);
        }
        let mut chain = self.cluster_chain(start_cluster);
        let mut head = start_cluster;
        while chain.len() < needed_clusters {
            let nc = self.alloc_cluster()?;
            if let Some(&last) = chain.last() {
                self.set_fat(last, nc)?;
            } else {
                head = nc;
            }
            chain.push(nc);
        }
        Ok(head)
    }

    pub fn write_file(
        &mut self,
        dir_cluster: u16,
        entry: &mut DirEntry,
        offset: u64,
        data: &[u8],
    ) -> io::Result<usize> {
        if self.read_only {
            return Err(io::Error::from_raw_os_error(libc::EROFS));
        }
        if data.is_empty() {
            return Ok(0);
        }
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EFBIG))?;
        if end > u32::MAX as u64 {
            return Err(io::Error::from_raw_os_error(libc::EFBIG));
        }

        let new_head = self.ensure_clusters(entry.start_cluster, end)?;
        entry.start_cluster = new_head;
        let chain = self.cluster_chain(entry.start_cluster);
        let cb = self.bpb.cluster_bytes() as usize;

        let mut written = 0usize;
        let mut pos = offset as usize;
        while written < data.len() {
            let cl_idx = pos / cb;
            let in_cl = pos % cb;
            let n = (data.len() - written).min(cb - in_cl);
            let off = self.bpb.cluster_offset(chain[cl_idx]) + in_cl as u64;
            self.file.seek(SeekFrom::Start(off))?;
            self.file.write_all(&data[written..written + n])?;
            written += n;
            pos += n;
        }

        if end as u32 > entry.size {
            entry.size = end as u32;
        }
        let (date, time) = now_dos_datetime();
        entry.date = date;
        entry.time = time;

        self.flush_fat()?;
        let raw32 = encode_dir_entry(entry)?;
        self.write_dir_slot(dir_cluster, entry.slot_index, &raw32)?;
        Ok(written)
    }

    pub fn truncate_file(
        &mut self,
        dir_cluster: u16,
        entry: &mut DirEntry,
        new_size: u64,
    ) -> io::Result<()> {
        if self.read_only {
            return Err(io::Error::from_raw_os_error(libc::EROFS));
        }
        if new_size > u32::MAX as u64 {
            return Err(io::Error::from_raw_os_error(libc::EFBIG));
        }
        let cb = self.bpb.cluster_bytes() as u64;
        let needed_clusters = if new_size == 0 {
            0
        } else {
            ((new_size + cb - 1) / cb) as usize
        };

        let chain = self.cluster_chain(entry.start_cluster);
        if needed_clusters == 0 {
            self.free_chain(entry.start_cluster)?;
            entry.start_cluster = 0;
        } else if needed_clusters < chain.len() {
            let eoc = self.bpb.eoc_value();
            self.set_fat(chain[needed_clusters - 1], eoc)?;
            for &c in &chain[needed_clusters..] {
                self.set_fat(c, 0)?;
            }
        } else if needed_clusters > chain.len() {
            let head = self.ensure_clusters(entry.start_cluster, new_size)?;
            entry.start_cluster = head;
        }

        entry.size = new_size as u32;
        let (date, time) = now_dos_datetime();
        entry.date = date;
        entry.time = time;
        self.flush_fat()?;
        let raw32 = encode_dir_entry(entry)?;
        self.write_dir_slot(dir_cluster, entry.slot_index, &raw32)?;
        Ok(())
    }

    pub fn update_mtime(
        &mut self,
        dir_cluster: u16,
        entry: &mut DirEntry,
        mtime: SystemTime,
    ) -> io::Result<()> {
        if self.read_only {
            return Err(io::Error::from_raw_os_error(libc::EROFS));
        }
        let (date, time) = system_time_to_dos_datetime(mtime);
        entry.date = date;
        entry.time = time;
        let raw32 = encode_dir_entry(entry)?;
        self.write_dir_slot(dir_cluster, entry.slot_index, &raw32)?;
        Ok(())
    }

    fn alloc_dir_slot(&mut self, dir_cluster: u16) -> io::Result<usize> {
        let raw = self.read_dir_raw(dir_cluster)?;
        let total_slots = raw.len() / 32;
        for idx in 0..total_slots {
            let first = raw[idx * 32];
            if first == 0x00 || first == 0xE5 {
                return Ok(idx);
            }
        }
        if dir_cluster == 0 {
            return Err(io::Error::from_raw_os_error(libc::ENOSPC));
        }
        // Extend subdirectory with one new zeroed cluster
        let chain = self.cluster_chain(dir_cluster);
        let nc = self.alloc_cluster()?;
        if let Some(&last) = chain.last() {
            self.set_fat(last, nc)?;
        }
        self.flush_fat()?;
        Ok(total_slots)
    }

    pub fn create_file(&mut self, dir_cluster: u16, name: &str, attr: u8) -> io::Result<DirEntry> {
        if self.read_only {
            return Err(io::Error::from_raw_os_error(libc::EROFS));
        }
        if self.find_entry(dir_cluster, name)?.is_some() {
            return Err(io::Error::from_raw_os_error(libc::EEXIST));
        }
        let slot_index = self.alloc_dir_slot(dir_cluster)?;
        let (date, time) = now_dos_datetime();
        let entry = DirEntry {
            slot_index,
            name: name.to_string(),
            attr,
            time,
            date,
            start_cluster: 0,
            size: 0,
        };
        let raw32 = encode_dir_entry(&entry)?;
        self.write_dir_slot(dir_cluster, slot_index, &raw32)?;
        Ok(entry)
    }

    pub fn mkdir(&mut self, dir_cluster: u16, name: &str) -> io::Result<DirEntry> {
        if self.read_only {
            return Err(io::Error::from_raw_os_error(libc::EROFS));
        }
        if self.find_entry(dir_cluster, name)?.is_some() {
            return Err(io::Error::from_raw_os_error(libc::EEXIST));
        }
        let slot_index = self.alloc_dir_slot(dir_cluster)?;
        let new_cl = self.alloc_cluster()?;
        let (date, time) = now_dos_datetime();

        // Write '.' and '..' entries into the new directory cluster
        let dot = DirEntry {
            slot_index: 0,
            name: ".".to_string(),
            attr: ATTR_DIR,
            time,
            date,
            start_cluster: new_cl,
            size: 0,
        };
        let dotdot = DirEntry {
            slot_index: 1,
            name: "..".to_string(),
            attr: ATTR_DIR,
            time,
            date,
            start_cluster: dir_cluster,
            size: 0,
        };
        let dot_raw = encode_dot_entry(".", &dot);
        let dotdot_raw = encode_dot_entry("..", &dotdot);
        self.write_dir_slot(new_cl, 0, &dot_raw)?;
        self.write_dir_slot(new_cl, 1, &dotdot_raw)?;

        let entry = DirEntry {
            slot_index,
            name: name.to_string(),
            attr: ATTR_DIR,
            time,
            date,
            start_cluster: new_cl,
            size: 0,
        };
        let raw32 = encode_dir_entry(&entry)?;
        self.flush_fat()?;
        self.write_dir_slot(dir_cluster, slot_index, &raw32)?;
        Ok(entry)
    }

    pub fn unlink(&mut self, dir_cluster: u16, name: &str) -> io::Result<()> {
        if self.read_only {
            return Err(io::Error::from_raw_os_error(libc::EROFS));
        }
        let entry = self
            .find_entry(dir_cluster, name)?
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOENT))?;
        if entry.is_dir() {
            return Err(io::Error::from_raw_os_error(libc::EISDIR));
        }
        self.free_chain(entry.start_cluster)?;
        self.flush_fat()?;
        let mut del = [0u8; 32];
        del[0] = 0xE5;
        self.write_dir_slot(dir_cluster, entry.slot_index, &del)?;
        Ok(())
    }

    pub fn rmdir(&mut self, dir_cluster: u16, name: &str) -> io::Result<()> {
        if self.read_only {
            return Err(io::Error::from_raw_os_error(libc::EROFS));
        }
        let entry = self
            .find_entry(dir_cluster, name)?
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOENT))?;
        if !entry.is_dir() {
            return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
        }
        let children = self.read_dir(entry.start_cluster)?;
        if children.iter().any(|c| c.name != "." && c.name != "..") {
            return Err(io::Error::from_raw_os_error(libc::ENOTEMPTY));
        }
        self.free_chain(entry.start_cluster)?;
        self.flush_fat()?;
        let mut del = [0u8; 32];
        del[0] = 0xE5;
        self.write_dir_slot(dir_cluster, entry.slot_index, &del)?;
        Ok(())
    }

    pub fn rename(
        &mut self,
        old_dir: u16,
        old_name: &str,
        new_dir: u16,
        new_name: &str,
    ) -> io::Result<()> {
        if self.read_only {
            return Err(io::Error::from_raw_os_error(libc::EROFS));
        }
        let mut entry = self
            .find_entry(old_dir, old_name)?
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOENT))?;

        // If target exists and is not the exact same slot, remove it
        if let Some(existing) = self.find_entry(new_dir, new_name)? {
            if !(old_dir == new_dir && existing.slot_index == entry.slot_index) {
                if existing.is_dir() {
                    self.rmdir(new_dir, &existing.name)?;
                } else {
                    self.unlink(new_dir, &existing.name)?;
                }
            }
        }

        if old_dir == new_dir {
            entry.name = new_name.to_string();
            let raw32 = encode_dir_entry(&entry)?;
            self.write_dir_slot(old_dir, entry.slot_index, &raw32)?;
        } else {
            let old_slot = entry.slot_index;
            let new_slot = self.alloc_dir_slot(new_dir)?;
            entry.slot_index = new_slot;
            entry.name = new_name.to_string();
            let raw32 = encode_dir_entry(&entry)?;
            self.write_dir_slot(new_dir, new_slot, &raw32)?;
            let mut del = [0u8; 32];
            del[0] = 0xE5;
            self.write_dir_slot(old_dir, old_slot, &del)?;

            // Update '..' if moving a directory
            if entry.is_dir() && entry.start_cluster >= 2 {
                if let Some(mut dotdot) = self.find_entry(entry.start_cluster, "..")? {
                    dotdot.start_cluster = new_dir;
                    let dd_raw = encode_dot_entry("..", &dotdot);
                    self.write_dir_slot(entry.start_cluster, dotdot.slot_index, &dd_raw)?;
                }
            }
        }
        Ok(())
    }
}

pub fn decode_human68k_name(raw32: &[u8]) -> String {
    let mut n1 = [0u8; 8];
    n1.copy_from_slice(&raw32[0..8]);
    if n1[0] == 0x05 {
        n1[0] = 0xE5;
    }
    let ext = &raw32[8..11];
    let n2 = &raw32[12..22];

    let stem_bytes: Vec<u8> = if n2[0] == 0 {
        let end = n1
            .iter()
            .rposition(|&b| b != b' ' && b != 0)
            .map(|i| i + 1)
            .unwrap_or(0);
        n1[..end].to_vec()
    } else {
        let mut combined = Vec::with_capacity(18);
        combined.extend_from_slice(&n1);
        combined.extend_from_slice(n2);
        let nul = combined.iter().position(|&b| b == 0).unwrap_or(combined.len());
        combined.truncate(nul);
        while combined.last() == Some(&b' ') {
            combined.pop();
        }
        combined
    };

    let ext_end = ext
        .iter()
        .rposition(|&b| b != b' ' && b != 0)
        .map(|i| i + 1)
        .unwrap_or(0);
    let (stem, _, _) = SHIFT_JIS.decode(&stem_bytes);
    let (ext_s, _, _) = SHIFT_JIS.decode(&ext[..ext_end]);
    if ext_s.is_empty() {
        stem.into_owned()
    } else {
        format!("{stem}.{ext_s}")
    }
}

pub fn validate_human68k_name(name: &str) -> io::Result<()> {
    if name.is_empty() || name == "." || name == ".." {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    for ch in name.chars() {
        if (ch as u32) < 0x20 || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
    }
    Ok(())
}

pub fn encode_dir_entry(entry: &DirEntry) -> io::Result<[u8; 32]> {
    validate_human68k_name(&entry.name)?;
    let mut raw = [0u8; 32];
    let (stem_str, ext_str) = split_human68k_name(&entry.name);
    let (stem_sjis, _, _) = SHIFT_JIS.encode(stem_str);
    let (ext_sjis, _, _) = SHIFT_JIS.encode(ext_str);

    if stem_sjis.is_empty() || stem_sjis.len() > 18 || ext_sjis.len() > 3 {
        return Err(io::Error::from_raw_os_error(libc::ENAMETOOLONG));
    }

    if stem_sjis.len() <= 8 {
        raw[0..8].fill(b' ');
        raw[0..stem_sjis.len()].copy_from_slice(&stem_sjis);
        raw[12..22].fill(0);
    } else {
        raw[0..8].copy_from_slice(&stem_sjis[0..8]);
        raw[12..22].fill(0);
        let rem = stem_sjis.len() - 8;
        raw[12..12 + rem].copy_from_slice(&stem_sjis[8..]);
    }
    if raw[0] == 0xE5 {
        raw[0] = 0x05;
    }

    raw[8..11].fill(b' ');
    raw[8..8 + ext_sjis.len()].copy_from_slice(&ext_sjis);

    raw[11] = entry.attr;
    raw[22..24].copy_from_slice(&entry.time.to_le_bytes());
    raw[24..26].copy_from_slice(&entry.date.to_le_bytes());
    raw[26..28].copy_from_slice(&entry.start_cluster.to_le_bytes());
    raw[28..32].copy_from_slice(&entry.size.to_le_bytes());
    Ok(raw)
}

fn encode_dot_entry(dot_name: &str, entry: &DirEntry) -> [u8; 32] {
    let mut raw = [0u8; 32];
    raw[0..11].fill(b' ');
    raw[0..dot_name.len()].copy_from_slice(dot_name.as_bytes());
    raw[11] = entry.attr;
    raw[22..24].copy_from_slice(&entry.time.to_le_bytes());
    raw[24..26].copy_from_slice(&entry.date.to_le_bytes());
    raw[26..28].copy_from_slice(&entry.start_cluster.to_le_bytes());
    raw[28..32].copy_from_slice(&entry.size.to_le_bytes());
    raw
}

fn split_human68k_name(name: &str) -> (&str, &str) {
    // Leading dot (e.g. ".mint") has no extension unless there's another dot
    if let Some(pos) = name.rfind('.') {
        if pos > 0 && name.len() - pos - 1 <= 3 {
            return (&name[..pos], &name[pos + 1..]);
        }
    }
    (name, "")
}

pub fn dos_datetime_to_system_time(date: u16, time: u16) -> SystemTime {
    let year = ((date >> 9) & 0x7F) as i32 + 1980;
    let month = ((date >> 5) & 0x0F).clamp(1, 12) as i32;
    let day = (date & 0x1F).clamp(1, 31) as i32;
    let hour = ((time >> 11) & 0x1F).min(23) as i32;
    let min = ((time >> 5) & 0x3F).min(59) as i32;
    let sec = ((time & 0x1F) * 2).min(59) as i32;

    // Human68k / DOS FAT stores wall-clock local time (X68000 RTC).
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = year - 1900;
    tm.tm_mon = month - 1;
    tm.tm_mday = day;
    tm.tm_hour = hour;
    tm.tm_min = min;
    tm.tm_sec = sec;
    tm.tm_isdst = -1;
    let epoch = unsafe { libc::mktime(&mut tm) };
    if epoch >= 0 {
        return UNIX_EPOCH + Duration::from_secs(epoch as u64);
    }

    let days = days_from_civil(year as i64, month as i64, day as i64) - days_from_civil(1970, 1, 1);
    let secs = (days * 86400 + hour as i64 * 3600 + min as i64 * 60 + sec as i64).max(0) as u64;
    UNIX_EPOCH + Duration::from_secs(secs)
}

pub fn system_time_to_dos_datetime(st: SystemTime) -> (u16, u16) {
    let secs = st
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ok = unsafe { !libc::localtime_r(&secs, &mut tm).is_null() };
    if ok {
        let year = (tm.tm_year + 1900).clamp(1980, 2107) as u16;
        let month = (tm.tm_mon + 1).clamp(1, 12) as u16;
        let day = tm.tm_mday.clamp(1, 31) as u16;
        let hour = tm.tm_hour.clamp(0, 23) as u16;
        let min = tm.tm_min.clamp(0, 59) as u16;
        let sec = (tm.tm_sec.clamp(0, 59) / 2) as u16;
        let date = ((year - 1980) << 9) | (month << 5) | day;
        let time = (hour << 11) | (min << 5) | sec;
        return (date, time);
    }

    let s = secs as i64;
    let days = s.div_euclid(86400);
    let rem = s.rem_euclid(86400);
    let (year, month, day) = civil_from_days(days + days_from_civil(1970, 1, 1));
    let hour = (rem / 3600) as u16;
    let min = ((rem % 3600) / 60) as u16;
    let sec = ((rem % 60) / 2) as u16;
    let y = (year - 1980).clamp(0, 127) as u16;
    let date = (y << 9) | ((month as u16) << 5) | (day as u16);
    let time = (hour << 11) | (min << 5) | sec;
    (date, time)
}

pub fn now_dos_datetime() -> (u16, u16) {
    system_time_to_dos_datetime(SystemTime::now())
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}
