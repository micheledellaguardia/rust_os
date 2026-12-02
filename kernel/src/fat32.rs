#![allow(dead_code)]

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;

use crate::ata::{BlockDevice, SECTOR_SIZE};
use crate::vfs::{DirEntry, FileHandle, FileSystem, NodeType, OpenFlags, VfsError};

const ATTR_READ_ONLY: u8 = 0x01;
const ATTR_HIDDEN: u8 = 0x02;
const ATTR_SYSTEM: u8 = 0x04;
const ATTR_VOLUME_ID: u8 = 0x08;
const ATTR_DIRECTORY: u8 = 0x10;
const ATTR_ARCHIVE: u8 = 0x20;
const ATTR_LONG_NAME: u8 = ATTR_READ_ONLY | ATTR_HIDDEN | ATTR_SYSTEM | ATTR_VOLUME_ID;

const EOC: u32 = 0x0FFF_FFF8;

struct Fat32Inner<D: BlockDevice> {
    dev: D,
    partition_lba: u32,
    sectors_per_cluster: u32,
    fat_start_lba: u32,
    fat_size_sectors: u32,
    data_start_lba: u32,
    root_cluster: u32,
    total_clusters: u32,
}

pub struct Fat32Fs<D: BlockDevice + 'static> {
    inner: Arc<Mutex<Fat32Inner<D>>>,
}

impl<D: BlockDevice + 'static> Fat32Fs<D> {
    pub fn mount(dev: D) -> Result<Self, VfsError> {
        let mut sec0 = [0u8; SECTOR_SIZE];
        dev.read_sector(0, &mut sec0).map_err(|_| VfsError::IoError)?;

        // Check boot signature
        if sec0[510] != 0x55 || sec0[511] != 0xAA {
            return Err(VfsError::IoError);
        }

        // Detect whether sector 0 is a FAT32 VBR or an MBR with a partition table.
        let mut partition_lba = 0u32;
        let is_fat32_vbr = &sec0[82..90] == b"FAT32   ";
        if !is_fat32_vbr {
            // Try first MBR partition entry at 0x1BE
            let part_lba = u32::from_le_bytes([sec0[0x1C6], sec0[0x1C7], sec0[0x1C8], sec0[0x1C9]]);
            if part_lba == 0 {
                return Err(VfsError::IoError);
            }
            dev.read_sector(part_lba, &mut sec0)
                .map_err(|_| VfsError::IoError)?;
            if &sec0[82..90] != b"FAT32   " {
                return Err(VfsError::IoError);
            }
            partition_lba = part_lba;
        }

        let bytes_per_sector = u16::from_le_bytes([sec0[11], sec0[12]]) as u32;
        if bytes_per_sector != SECTOR_SIZE as u32 {
            return Err(VfsError::Unsupported);
        }
        let sectors_per_cluster = sec0[13] as u32;
        let reserved_sectors = u16::from_le_bytes([sec0[14], sec0[15]]) as u32;
        let num_fats = sec0[16] as u32;
        let total_sectors_32 = u32::from_le_bytes([sec0[32], sec0[33], sec0[34], sec0[35]]);
        let fat_size_sectors = u32::from_le_bytes([sec0[36], sec0[37], sec0[38], sec0[39]]);
        let root_cluster = u32::from_le_bytes([sec0[44], sec0[45], sec0[46], sec0[47]]);

        if sectors_per_cluster == 0 || num_fats == 0 || fat_size_sectors == 0 {
            return Err(VfsError::IoError);
        }

        let fat_start_lba = partition_lba + reserved_sectors;
        let data_start_lba = fat_start_lba + num_fats * fat_size_sectors;
        let data_sectors = total_sectors_32.saturating_sub(reserved_sectors + num_fats * fat_size_sectors);
        let total_clusters = data_sectors / sectors_per_cluster;

        Ok(Self {
            inner: Arc::new(Mutex::new(Fat32Inner {
                dev,
                partition_lba,
                sectors_per_cluster,
                fat_start_lba,
                fat_size_sectors,
                data_start_lba,
                root_cluster,
                total_clusters,
            })),
        })
    }
}

impl<D: BlockDevice> Fat32Inner<D> {
    fn cluster_to_lba(&self, cluster: u32) -> u32 {
        self.data_start_lba + (cluster - 2) * self.sectors_per_cluster
    }

    fn read_fat(&self, cluster: u32) -> Result<u32, VfsError> {
        let fat_offset = cluster * 4;
        let fat_sector = self.fat_start_lba + (fat_offset / SECTOR_SIZE as u32);
        let ent_offset = (fat_offset % SECTOR_SIZE as u32) as usize;
        let mut buf = [0u8; SECTOR_SIZE];
        self.dev
            .read_sector(fat_sector, &mut buf)
            .map_err(|_| VfsError::IoError)?;
        let val = u32::from_le_bytes([
            buf[ent_offset],
            buf[ent_offset + 1],
            buf[ent_offset + 2],
            buf[ent_offset + 3],
        ]) & 0x0FFF_FFFF;
        Ok(val)
    }

    fn write_fat(&self, cluster: u32, value: u32) -> Result<(), VfsError> {
        let fat_offset = cluster * 4;
        let fat_sector = self.fat_start_lba + (fat_offset / SECTOR_SIZE as u32);
        let ent_offset = (fat_offset % SECTOR_SIZE as u32) as usize;
        let mut buf = [0u8; SECTOR_SIZE];
        self.dev
            .read_sector(fat_sector, &mut buf)
            .map_err(|_| VfsError::IoError)?;
        let existing = u32::from_le_bytes([
            buf[ent_offset],
            buf[ent_offset + 1],
            buf[ent_offset + 2],
            buf[ent_offset + 3],
        ]);
        let new_val = (existing & 0xF000_0000) | (value & 0x0FFF_FFFF);
        let bytes = new_val.to_le_bytes();
        buf[ent_offset..ent_offset + 4].copy_from_slice(&bytes);
        self.dev
            .write_sector(fat_sector, &buf)
            .map_err(|_| VfsError::IoError)?;
        Ok(())
    }

    fn alloc_cluster(&self) -> Result<u32, VfsError> {
        for c in 2..(self.total_clusters + 2) {
            if self.read_fat(c)? == 0 {
                self.write_fat(c, 0x0FFF_FFFF)?;
                // Zero out the newly allocated cluster
                let zero = [0u8; SECTOR_SIZE];
                let lba = self.cluster_to_lba(c);
                for s in 0..self.sectors_per_cluster {
                    self.dev
                        .write_sector(lba + s, &zero)
                        .map_err(|_| VfsError::IoError)?;
                }
                return Ok(c);
            }
        }
        Err(VfsError::IoError)
    }

    fn free_chain(&self, start_cluster: u32) -> Result<(), VfsError> {
        let mut cur = start_cluster;
        while cur >= 2 && cur < EOC {
            let next = self.read_fat(cur)?;
            self.write_fat(cur, 0)?;
            cur = next;
        }
        Ok(())
    }

    fn read_dir_entries(&self, dir_cluster: u32) -> Result<Vec<(DirEntry, u32, u32, usize)>, VfsError> {
        // Returns (DirEntry, first_cluster, entry_lba, entry_offset)
        let mut out = Vec::new();
        let mut cur = dir_cluster;
        let mut buf = [0u8; SECTOR_SIZE];

        while cur >= 2 && cur < EOC {
            let base_lba = self.cluster_to_lba(cur);
            for s in 0..self.sectors_per_cluster {
                let lba = base_lba + s;
                self.dev.read_sector(lba, &mut buf).map_err(|_| VfsError::IoError)?;
                for off in (0..SECTOR_SIZE).step_by(32) {
                    let first = buf[off];
                    if first == 0x00 {
                        return Ok(out);
                    }
                    if first == 0xE5 {
                        continue;
                    }
                    let attr = buf[off + 11];
                    if (attr & ATTR_LONG_NAME) == ATTR_LONG_NAME || (attr & ATTR_VOLUME_ID) != 0 {
                        continue;
                    }
                    let name = parse_83_name(&buf[off..off + 11]);
                    if name == "." || name == ".." {
                        continue;
                    }
                    let hi = u16::from_le_bytes([buf[off + 20], buf[off + 21]]) as u32;
                    let lo = u16::from_le_bytes([buf[off + 26], buf[off + 27]]) as u32;
                    let cluster = (hi << 16) | lo;
                    let size = u32::from_le_bytes([
                        buf[off + 28],
                        buf[off + 29],
                        buf[off + 30],
                        buf[off + 31],
                    ]) as usize;
                    let node_type = if (attr & ATTR_DIRECTORY) != 0 {
                        NodeType::Directory
                    } else {
                        NodeType::File
                    };
                    out.push((
                        DirEntry {
                            name,
                            node_type,
                            size,
                        },
                        cluster,
                        lba,
                        off,
                    ));
                }
            }
            cur = self.read_fat(cur)?;
        }
        Ok(out)
    }

    fn resolve_dir(&self, parts: &[&str]) -> Result<u32, VfsError> {
        let mut cur = self.root_cluster;
        for &part in parts {
            let entries = self.read_dir_entries(cur)?;
            let found = entries
                .into_iter()
                .find(|(e, _, _, _)| e.name.eq_ignore_ascii_case(part));
            match found {
                Some((e, cluster, _, _)) => {
                    if e.node_type != NodeType::Directory {
                        return Err(VfsError::NotADirectory);
                    }
                    cur = if cluster == 0 { self.root_cluster } else { cluster };
                }
                None => return Err(VfsError::NotFound),
            }
        }
        Ok(cur)
    }

    fn create_dir_entry(
        &self,
        dir_cluster: u32,
        name: &str,
        attr: u8,
        first_cluster: u32,
        size: u32,
    ) -> Result<(u32, usize), VfsError> {
        let short = encode_83_name(name).ok_or(VfsError::InvalidPath)?;
        let mut cur = dir_cluster;
        let mut buf = [0u8; SECTOR_SIZE];

        loop {
            let base_lba = self.cluster_to_lba(cur);
            for s in 0..self.sectors_per_cluster {
                let lba = base_lba + s;
                self.dev.read_sector(lba, &mut buf).map_err(|_| VfsError::IoError)?;
                for off in (0..SECTOR_SIZE).step_by(32) {
                    if buf[off] == 0x00 || buf[off] == 0xE5 {
                        buf[off..off + 11].copy_from_slice(&short);
                        buf[off + 11] = attr;
                        buf[off + 12..off + 20].fill(0);
                        let hi = ((first_cluster >> 16) as u16).to_le_bytes();
                        let lo = ((first_cluster & 0xFFFF) as u16).to_le_bytes();
                        buf[off + 20..off + 22].copy_from_slice(&hi);
                        buf[off + 22..off + 26].fill(0);
                        buf[off + 26..off + 28].copy_from_slice(&lo);
                        buf[off + 28..off + 32].copy_from_slice(&size.to_le_bytes());
                        self.dev.write_sector(lba, &buf).map_err(|_| VfsError::IoError)?;
                        return Ok((lba, off));
                    }
                }
            }
            let next = self.read_fat(cur)?;
            if next >= EOC {
                let new_c = self.alloc_cluster()?;
                self.write_fat(cur, new_c)?;
                cur = new_c;
            } else {
                cur = next;
            }
        }
    }

    fn update_dir_entry(&self, lba: u32, off: usize, first_cluster: u32, size: u32) -> Result<(), VfsError> {
        let mut buf = [0u8; SECTOR_SIZE];
        self.dev.read_sector(lba, &mut buf).map_err(|_| VfsError::IoError)?;
        let hi = ((first_cluster >> 16) as u16).to_le_bytes();
        let lo = ((first_cluster & 0xFFFF) as u16).to_le_bytes();
        buf[off + 20..off + 22].copy_from_slice(&hi);
        buf[off + 26..off + 28].copy_from_slice(&lo);
        buf[off + 28..off + 32].copy_from_slice(&size.to_le_bytes());
        self.dev.write_sector(lba, &buf).map_err(|_| VfsError::IoError)?;
        Ok(())
    }
}

struct Fat32FileHandle<D: BlockDevice + 'static> {
    inner: Arc<Mutex<Fat32Inner<D>>>,
    first_cluster: u32,
    size: usize,
    offset: usize,
    entry_lba: u32,
    entry_off: usize,
    can_read: bool,
    can_write: bool,
}

impl<D: BlockDevice + 'static> FileHandle for Fat32FileHandle<D> {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, VfsError> {
        if !self.can_read {
            return Err(VfsError::PermissionDenied);
        }
        if self.offset >= self.size || self.first_cluster < 2 {
            return Ok(0);
        }
        let inner = self.inner.lock();
        let cluster_bytes = inner.sectors_per_cluster as usize * SECTOR_SIZE;
        let to_read = core::cmp::min(buf.len(), self.size - self.offset);
        let mut read_total = 0usize;

        while read_total < to_read {
            let pos = self.offset + read_total;
            let cluster_idx = pos / cluster_bytes;
            let in_cluster = pos % cluster_bytes;

            let mut cur = self.first_cluster;
            for _ in 0..cluster_idx {
                cur = inner.read_fat(cur)?;
                if cur >= EOC {
                    return Ok(read_total);
                }
            }

            let sec_in_cluster = in_cluster / SECTOR_SIZE;
            let in_sec = in_cluster % SECTOR_SIZE;
            let lba = inner.cluster_to_lba(cur) + sec_in_cluster as u32;

            let mut sec_buf = [0u8; SECTOR_SIZE];
            inner.dev.read_sector(lba, &mut sec_buf).map_err(|_| VfsError::IoError)?;

            let chunk = core::cmp::min(to_read - read_total, SECTOR_SIZE - in_sec);
            buf[read_total..read_total + chunk].copy_from_slice(&sec_buf[in_sec..in_sec + chunk]);
            read_total += chunk;
        }

        self.offset += read_total;
        Ok(read_total)
    }

    fn write(&mut self, buf: &[u8]) -> Result<usize, VfsError> {
        if !self.can_write {
            return Err(VfsError::PermissionDenied);
        }
        if buf.is_empty() {
            return Ok(0);
        }
        let inner = self.inner.lock();
        let cluster_bytes = inner.sectors_per_cluster as usize * SECTOR_SIZE;

        if self.first_cluster < 2 {
            self.first_cluster = inner.alloc_cluster()?;
        }

        let mut written = 0usize;
        while written < buf.len() {
            let pos = self.offset + written;
            let cluster_idx = pos / cluster_bytes;
            let in_cluster = pos % cluster_bytes;

            let mut cur = self.first_cluster;
            for _ in 0..cluster_idx {
                let next = inner.read_fat(cur)?;
                if next >= EOC {
                    let new_c = inner.alloc_cluster()?;
                    inner.write_fat(cur, new_c)?;
                    cur = new_c;
                } else {
                    cur = next;
                }
            }

            let sec_in_cluster = in_cluster / SECTOR_SIZE;
            let in_sec = in_cluster % SECTOR_SIZE;
            let lba = inner.cluster_to_lba(cur) + sec_in_cluster as u32;

            let mut sec_buf = [0u8; SECTOR_SIZE];
            let chunk = core::cmp::min(buf.len() - written, SECTOR_SIZE - in_sec);
            if in_sec != 0 || chunk < SECTOR_SIZE {
                inner.dev.read_sector(lba, &mut sec_buf).map_err(|_| VfsError::IoError)?;
            }
            sec_buf[in_sec..in_sec + chunk].copy_from_slice(&buf[written..written + chunk]);
            inner.dev.write_sector(lba, &sec_buf).map_err(|_| VfsError::IoError)?;
            written += chunk;
        }

        self.offset += written;
        if self.offset > self.size {
            self.size = self.offset;
        }
        inner.update_dir_entry(self.entry_lba, self.entry_off, self.first_cluster, self.size as u32)?;
        Ok(written)
    }

    fn size(&self) -> usize {
        self.size
    }
}

impl<D: BlockDevice + 'static> FileSystem for Fat32Fs<D> {
    fn open(&self, path: &str, flags: OpenFlags) -> Result<Box<dyn FileHandle>, VfsError> {
        let trimmed = path.trim_start_matches('/');
        if trimmed.is_empty() {
            return Err(VfsError::IsADirectory);
        }
        let mut parts: Vec<&str> = trimmed.split('/').collect();
        let name = parts.pop().ok_or(VfsError::InvalidPath)?;

        let inner = self.inner.lock();
        let dir_cluster = inner.resolve_dir(&parts)?;
        let entries = inner.read_dir_entries(dir_cluster)?;

        if let Some((entry, mut first_cluster, entry_lba, entry_off)) = entries
            .into_iter()
            .find(|(e, _, _, _)| e.name.eq_ignore_ascii_case(name))
        {
            if entry.node_type == NodeType::Directory {
                return Err(VfsError::IsADirectory);
            }
            let mut size = entry.size;
            if flags.truncate && flags.write {
                if first_cluster >= 2 {
                    inner.free_chain(first_cluster)?;
                }
                first_cluster = 0;
                size = 0;
                inner.update_dir_entry(entry_lba, entry_off, 0, 0)?;
            }
            return Ok(Box::new(Fat32FileHandle {
                inner: Arc::clone(&self.inner),
                first_cluster,
                size,
                offset: 0,
                entry_lba,
                entry_off,
                can_read: flags.read,
                can_write: flags.write,
            }));
        }

        if !flags.create {
            return Err(VfsError::NotFound);
        }

        let (entry_lba, entry_off) =
            inner.create_dir_entry(dir_cluster, name, ATTR_ARCHIVE, 0, 0)?;
        Ok(Box::new(Fat32FileHandle {
            inner: Arc::clone(&self.inner),
            first_cluster: 0,
            size: 0,
            offset: 0,
            entry_lba,
            entry_off,
            can_read: flags.read,
            can_write: flags.write,
        }))
    }

    fn readdir(&self, path: &str) -> Result<Vec<DirEntry>, VfsError> {
        let trimmed = path.trim_start_matches('/');
        let parts: Vec<&str> = if trimmed.is_empty() {
            Vec::new()
        } else {
            trimmed.split('/').collect()
        };
        let inner = self.inner.lock();
        let dir_cluster = inner.resolve_dir(&parts)?;
        let entries = inner.read_dir_entries(dir_cluster)?;
        Ok(entries.into_iter().map(|(e, _, _, _)| e).collect())
    }

    fn mkdir(&self, path: &str) -> Result<(), VfsError> {
        let trimmed = path.trim_start_matches('/');
        if trimmed.is_empty() {
            return Err(VfsError::AlreadyExists);
        }
        let mut parts: Vec<&str> = trimmed.split('/').collect();
        let name = parts.pop().ok_or(VfsError::InvalidPath)?;

        let inner = self.inner.lock();
        let parent_cluster = inner.resolve_dir(&parts)?;
        let entries = inner.read_dir_entries(parent_cluster)?;
        if entries.iter().any(|(e, _, _, _)| e.name.eq_ignore_ascii_case(name)) {
            return Err(VfsError::AlreadyExists);
        }

        let new_cluster = inner.alloc_cluster()?;
        inner.create_dir_entry(parent_cluster, name, ATTR_DIRECTORY, new_cluster, 0)?;

        // Initialize "." and ".." entries in the new directory cluster
        let lba = inner.cluster_to_lba(new_cluster);
        let mut buf = [0u8; SECTOR_SIZE];
        // "."
        buf[0..11].copy_from_slice(b".          ");
        buf[11] = ATTR_DIRECTORY;
        let hi = ((new_cluster >> 16) as u16).to_le_bytes();
        let lo = ((new_cluster & 0xFFFF) as u16).to_le_bytes();
        buf[20..22].copy_from_slice(&hi);
        buf[26..28].copy_from_slice(&lo);
        // ".."
        buf[32..43].copy_from_slice(b"..         ");
        buf[43] = ATTR_DIRECTORY;
        let p_c = if parent_cluster == inner.root_cluster { 0 } else { parent_cluster };
        let phi = ((p_c >> 16) as u16).to_le_bytes();
        let plo = ((p_c & 0xFFFF) as u16).to_le_bytes();
        buf[52..54].copy_from_slice(&phi);
        buf[58..60].copy_from_slice(&plo);

        inner.dev.write_sector(lba, &buf).map_err(|_| VfsError::IoError)?;
        Ok(())
    }
}

fn parse_83_name(raw: &[u8]) -> String {
    let base = core::str::from_utf8(&raw[0..8]).unwrap_or("").trim_end();
    let ext = core::str::from_utf8(&raw[8..11]).unwrap_or("").trim_end();
    if ext.is_empty() {
        base.to_ascii_lowercase()
    } else {
        alloc::format!("{}.{}", base.to_ascii_lowercase(), ext.to_ascii_lowercase())
    }
}

fn encode_83_name(name: &str) -> Option<[u8; 11]> {
    if name.is_empty() || name == "." || name == ".." {
        return None;
    }
    let mut out = [b' '; 11];
    let (base, ext) = match name.split_once('.') {
        Some((b, e)) => (b, e),
        None => (name, ""),
    };
    if base.is_empty() || base.len() > 8 || ext.len() > 3 {
        return None;
    }
    for (i, b) in base.bytes().enumerate() {
        out[i] = b.to_ascii_uppercase();
    }
    for (i, b) in ext.bytes().enumerate() {
        out[8 + i] = b.to_ascii_uppercase();
    }
    Some(out)
}
