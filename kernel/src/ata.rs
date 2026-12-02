#![allow(dead_code)]

use x86_64::instructions::port::{Port, PortReadOnly, PortWriteOnly};

pub const SECTOR_SIZE: usize = 512;

/// Generic 512-byte sector block device.
pub trait BlockDevice: Send + Sync {
    fn read_sector(&self, lba: u32, buf: &mut [u8; SECTOR_SIZE]) -> Result<(), &'static str>;
    fn write_sector(&self, lba: u32, buf: &[u8; SECTOR_SIZE]) -> Result<(), &'static str>;
}

/// Primary IDE channel ATA PIO (LBA28) drive.
pub struct AtaDrive {
    base: u16,
    ctrl: u16,
    slave: bool,
}

impl AtaDrive {
    pub const fn primary_master() -> Self {
        Self {
            base: 0x1F0,
            ctrl: 0x3F6,
            slave: false,
        }
    }

    pub const fn primary_slave() -> Self {
        Self {
            base: 0x1F0,
            ctrl: 0x3F6,
            slave: true,
        }
    }

    /// Probes whether an ATA drive is present and responds to IDENTIFY.
    pub fn probe(&self) -> bool {
        unsafe {
            // Disable ATA interrupts (nIEN = 1) for polling PIO mode.
            let mut ctrl = PortWriteOnly::<u8>::new(self.ctrl);
            ctrl.write(0x02);

            let mut drive_sel = Port::<u8>::new(self.base + 6);
            drive_sel.write(if self.slave { 0xB0 } else { 0xA0 });

            let mut sec_count = Port::<u8>::new(self.base + 2);
            let mut lba_lo = Port::<u8>::new(self.base + 3);
            let mut lba_mid = Port::<u8>::new(self.base + 4);
            let mut lba_hi = Port::<u8>::new(self.base + 5);
            sec_count.write(0);
            lba_lo.write(0);
            lba_mid.write(0);
            lba_hi.write(0);

            let mut cmd = PortWriteOnly::<u8>::new(self.base + 7);
            cmd.write(0xEC); // IDENTIFY

            let mut status = PortReadOnly::<u8>::new(self.base + 7);
            let st = status.read();
            if st == 0 || st == 0xFF {
                return false;
            }

            // Wait for BSY to clear
            for _ in 0..100_000 {
                let s = status.read();
                if (s & 0x80) == 0 {
                    // Check if it's ATAPI (non-zero LBA mid/hi)
                    if lba_mid.read() != 0 || lba_hi.read() != 0 {
                        return false;
                    }
                    if (s & 0x08) != 0 {
                        // Drain 256 words of IDENTIFY data
                        let mut data = PortReadOnly::<u16>::new(self.base);
                        for _ in 0..256 {
                            let _ = data.read();
                        }
                        return true;
                    }
                    if (s & 0x01) != 0 {
                        return false;
                    }
                }
            }
            false
        }
    }

    fn wait_ready(&self) -> Result<(), &'static str> {
        unsafe {
            let mut status = PortReadOnly::<u8>::new(self.base + 7);
            for _ in 0..1_000_000 {
                let s = status.read();
                if (s & 0x80) == 0 {
                    if (s & 0x01) != 0 || (s & 0x20) != 0 {
                        return Err("ATA drive error");
                    }
                    if (s & 0x08) != 0 {
                        return Ok(());
                    }
                }
            }
            Err("ATA timeout")
        }
    }

    fn select_lba28(&self, lba: u32, count: u8, command: u8) {
        unsafe {
            let mut ctrl = PortWriteOnly::<u8>::new(self.ctrl);
            ctrl.write(0x02);

            let drive_bit = if self.slave { 0xF0 } else { 0xE0 };
            let mut drive_sel = Port::<u8>::new(self.base + 6);
            drive_sel.write(drive_bit | ((lba >> 24) & 0x0F) as u8);

            let mut sec_count = Port::<u8>::new(self.base + 2);
            let mut lba_lo = Port::<u8>::new(self.base + 3);
            let mut lba_mid = Port::<u8>::new(self.base + 4);
            let mut lba_hi = Port::<u8>::new(self.base + 5);

            sec_count.write(count);
            lba_lo.write((lba & 0xFF) as u8);
            lba_mid.write(((lba >> 8) & 0xFF) as u8);
            lba_hi.write(((lba >> 16) & 0xFF) as u8);

            let mut cmd = PortWriteOnly::<u8>::new(self.base + 7);
            cmd.write(command);
        }
    }
}

impl BlockDevice for AtaDrive {
    fn read_sector(&self, lba: u32, buf: &mut [u8; SECTOR_SIZE]) -> Result<(), &'static str> {
        self.select_lba28(lba, 1, 0x20); // READ SECTORS
        self.wait_ready()?;
        unsafe {
            let mut data = PortReadOnly::<u16>::new(self.base);
            for i in 0..256 {
                let word = data.read();
                buf[i * 2] = (word & 0xFF) as u8;
                buf[i * 2 + 1] = (word >> 8) as u8;
            }
        }
        Ok(())
    }

    fn write_sector(&self, lba: u32, buf: &[u8; SECTOR_SIZE]) -> Result<(), &'static str> {
        self.select_lba28(lba, 1, 0x30); // WRITE SECTORS
        self.wait_ready()?;
        unsafe {
            let mut data = PortWriteOnly::<u16>::new(self.base);
            for i in 0..256 {
                let word = (buf[i * 2] as u16) | ((buf[i * 2 + 1] as u16) << 8);
                data.write(word);
            }
            // Flush cache
            let mut cmd = PortWriteOnly::<u8>::new(self.base + 7);
            cmd.write(0xE7);
            let mut status = PortReadOnly::<u8>::new(self.base + 7);
            for _ in 0..100_000 {
                if (status.read() & 0x80) == 0 {
                    break;
                }
            }
        }
        Ok(())
    }
}
