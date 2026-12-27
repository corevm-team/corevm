//! CMOS RTC and NVRAM emulation.
//!
//! Emulates the Motorola MC146818 (or compatible) CMOS real-time clock
//! and 128 bytes of battery-backed NVRAM found in the IBM PC/AT.
//!
//! # I/O Ports
//!
//! | Port | Description |
//! |------|-------------|
//! | 0x70 | Index register (write selects CMOS address; bit 7 controls NMI) |
//! | 0x71 | Data register (read/write the selected CMOS address) |
//!
//! # NVRAM Layout
//!
//! - `0x00-0x09`: RTC time fields
//! - `0x0A-0x0D`: Status registers A-D
//! - `0x0F`: Shutdown status
//! - `0x10`: Floppy drive types
//! - `0x14`: Equipment byte
//! - `0x15-0x16`: Base memory size (KB)
//! - `0x17-0x18`: Extended memory size above 1 MB (KB)
//! - `0x30-0x31`: Extended memory above 1 MB (KB, duplicate)
//! - `0x34-0x35`: Extended memory above 16 MB (64 KB units)

use crate::error::Result;
use crate::io::IoHandler;
#[cfg(feature = "linux")]
pub(crate) mod state;
#[cfg(feature = "host_test")]
use core::sync::atomic::{AtomicU32, Ordering};

#[cfg(feature = "host_test")]
static CMOS_LOG_BUDGET: AtomicU32 = AtomicU32::new(32);

#[cfg(feature = "host_test")]
fn cmos_log(args: core::fmt::Arguments<'_>) {
    if CMOS_LOG_BUDGET.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
        (n > 0).then_some(n - 1)
    }).is_ok() {
        eprintln!("[cmos] {args}");
    }
}

/// CMOS RTC and NVRAM controller.
#[derive(Debug)]
pub struct Cmos {
    /// Currently selected CMOS address (low 7 bits of port 0x70 write).
    pub index: u8,
    /// 128 bytes of NVRAM contents.
    pub data: [u8; 128],
    /// NMI disable flag (bit 7 of port 0x70).
    pub nmi_disabled: bool,
    /// Counter for simulating the RTC Update-In-Progress (UIP) cycle.
    /// Status A reads advance the cycle unless status B has SET asserted.
    uip_counter: u32,
    /// Accumulated 32.768 kHz RTC base ticks toward the next periodic event.
    periodic_tick_credit: u64,
    /// Whether IRQF is currently asserted until status register C is read.
    irq_latched: bool,
}

impl Cmos {
    /// Create a new CMOS device pre-populated with memory size information.
    ///
    /// `ram_size_bytes` is the total guest RAM size. CMOS reports only the
    /// portion below the PCI hole (3.5 GB). RAM above that is relocated
    /// above 4 GB and reported via fw_cfg/e820 instead.
    pub fn new(ram_size_bytes: usize) -> Self {
        const PCI_HOLE_START: usize = 0xE000_0000; // 3.5 GB
        const PCI_HOLE_END: usize   = 0x1_0000_0000; // 4 GB

        // RAM below PCI hole (for below-4G CMOS fields).
        let ram_below = if ram_size_bytes > PCI_HOLE_START { PCI_HOLE_START } else { ram_size_bytes };
        // RAM above 4 GB (relocated from the PCI hole region).
        let ram_above_4g: usize = if ram_size_bytes > PCI_HOLE_START { ram_size_bytes - PCI_HOLE_START } else { 0 };

        let mut data = [0u8; 128];

        // Status Register A: divider = 010 (32.768 kHz), rate = 0110 (1024 Hz).
        data[0x0A] = 0x26;
        // Status Register B: 24-hour mode, BCD format, no interrupts.
        // BCD is the standard for PC-compatible RTC and is what SeaBIOS
        // and Linux expect by default.
        data[0x0B] = 0x02; // bit 1 = 24h, bit 2 = 0 → BCD mode
        // Status Register C: no interrupt flags pending.
        data[0x0C] = 0x00;
        // Status Register D: RTC valid (battery OK).
        data[0x0D] = 0x80;

        // Shutdown status: normal POST.
        data[0x0F] = 0x00;

        // Floppy drive types: none installed.
        data[0x10] = 0x00;

        // Equipment byte: bit 1 = math coprocessor present.
        data[0x14] = 0x02;

        // Base memory: 640 KB (0x0280).
        data[0x15] = 0x80; // low byte
        data[0x16] = 0x02; // high byte

        // Extended memory from 1 MB to 16 MB (in KB).
        // Registers 0x17/0x18 and 0x30/0x31 represent only the 1MB-16MB range,
        // capped at 15360 KB (= 15 MB = 16 MB - 1 MB). Memory above 16 MB is
        // reported separately in registers 0x34/0x35.
        let extended_kb = if ram_below > 1024 * 1024 {
            let ext = (ram_below - 1024 * 1024) / 1024;
            // Cap at 15360 KB (the 1MB-16MB range).
            if ext > 15360 { 15360u16 } else { ext as u16 }
        } else {
            0
        };
        data[0x17] = extended_kb as u8;
        data[0x18] = (extended_kb >> 8) as u8;
        data[0x30] = extended_kb as u8;
        data[0x31] = (extended_kb >> 8) as u8;

        // Extended memory above 16 MB (in 64 KB units), below PCI hole only.
        let above_16mb = if ram_below > 16 * 1024 * 1024 {
            let units = (ram_below - 16 * 1024 * 1024) / (64 * 1024);
            if units > 0xFFFF { 0xFFFF } else { units as u16 }
        } else {
            0
        };
        data[0x34] = above_16mb as u8;
        data[0x35] = (above_16mb >> 8) as u8;

        // Boot device priority (SeaBIOS reads CMOS 0x38 for boot order).
        // High nibble = first boot device, low nibble = second boot device.
        // Values: 0=none, 1=floppy, 2=hard disk, 3=CD-ROM, 4=network (BEV).
        // Default: HDD first, CD second (0x23). Can be overridden via
        // fw_cfg "bootorder" file if the VM daemon provides one.
        data[0x38] = 0x23; // first=HDD, second=CD
        data[0x3D] = 0x00; // third=none

        // Memory above 4 GB in 64KB units (CMOS registers 0x5B-0x5D, 3 bytes).
        // SeaBIOS reads these for RamSizeOver4G.
        if ram_above_4g > 0 {
            let units_64k = ram_above_4g / (64 * 1024);
            data[0x5B] = units_64k as u8;
            data[0x5C] = (units_64k >> 8) as u8;
            data[0x5D] = (units_64k >> 16) as u8;
        }

        // Initialize RTC time from host clock (UTC).
        // Register B bit 2 = binary mode, bit 1 = 24h mode.
        #[cfg(feature = "std")]
        {
            let secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            // BCD encoding helper
            let bin2bcd = |v: u8| -> u8 { ((v / 10) << 4) | (v % 10) };
            // Convert Unix timestamp to broken-down time (UTC).
            let days = secs / 86400;
            let day_secs = secs % 86400;
            let sec = (day_secs % 60) as u8;
            let min = ((day_secs / 60) % 60) as u8;
            let hour = (day_secs / 3600) as u8;
            data[0x00] = bin2bcd(sec);
            data[0x02] = bin2bcd(min);
            data[0x04] = bin2bcd(hour);
            // Day-of-week: 1970-01-01 was Thursday (day_of_week=4).
            data[0x06] = ((days + 4) % 7 + 1) as u8;    // 1=Sun..7=Sat (not BCD)
            // Year/month/day from days since 1970-01-01.
            let (y, m, d) = {
                let mut y = 1970u32;
                let mut rem = days;
                loop {
                    let ydays = if y % 4 == 0 && (y % 100 != 0 || y % 400 == 0) { 366u64 } else { 365 };
                    if rem < ydays { break; }
                    rem -= ydays;
                    y += 1;
                }
                let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
                let mdays: [u8; 12] = [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
                let mut m = 0u32;
                for md in &mdays {
                    if rem < *md as u64 { break; }
                    rem -= *md as u64;
                    m += 1;
                }
                (y, m + 1, rem as u32 + 1)
            };
            data[0x07] = bin2bcd(d as u8);
            data[0x08] = bin2bcd(m as u8);
            data[0x09] = bin2bcd((y % 100) as u8);
            data[0x32] = bin2bcd((y / 100) as u8);       // century (BCD)
        }
        #[cfg(not(feature = "std"))]
        {
            // Century register: BCD 0x20 for year 20xx.
            data[0x32] = 0x20;
        }

        Cmos {
            index: 0,
            data,
            nmi_disabled: false,
            uip_counter: 0,
            periodic_tick_credit: 0,
            irq_latched: false,
        }
    }

    /// One completed UIP cycle. Decode only fields reached by the carry.
    fn tick_second(&mut self) {
        let binary = self.data[0x0b] & 0x04 != 0;
        let decode = |v: u8| if binary { v } else { (v >> 4) * 10 + (v & 15) };
        let encode = |v: u8| if binary { v } else { ((v / 10) << 4) | (v % 10) };

        for reg in [0x00, 0x02] {
            let value = decode(self.data[reg]);
            if value < 59 {
                self.data[reg] = encode(value + 1);
                return;
            }
            self.data[reg] = 0;
        }

        // In 12-hour mode bit 7 denotes PM. Convert to 0..23 so that
        // midnight, but never noon, carries into the calendar.
        let mode_24h = self.data[0x0b] & 0x02 != 0;
        let raw = self.data[0x04];
        let hour = if mode_24h {
            decode(raw)
        } else {
            decode(raw & 0x7f) % 12 + if raw & 0x80 != 0 { 12 } else { 0 }
        };
        let next = if hour >= 23 { 0 } else { hour + 1 };
        self.data[0x04] = if mode_24h {
            encode(next)
        } else {
            let face = if next % 12 == 0 { 12 } else { next % 12 };
            encode(face) | if next >= 12 { 0x80 } else { 0 }
        };
        if next != 0 {
            return;
        }

        self.data[0x06] = self.data[0x06] % 7 + 1;
        let day = decode(self.data[0x07]);
        let month = decode(self.data[0x08]);
        let year = u32::from(decode(self.data[0x32])) * 100 + u32::from(decode(self.data[0x09]));
        let last = match month {
            2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
            2 => 28,
            4 | 6 | 9 | 11 => 30,
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            _ => return, // Calendar not initialized.
        };
        if day < last {
            self.data[0x07] = encode(day + 1);
            return;
        }
        self.data[0x07] = 1;
        if month < 12 {
            self.data[0x08] = encode(month + 1);
            return;
        }
        self.data[0x08] = 1;
        self.data[0x09] = encode(((year + 1) % 100) as u8);
        self.data[0x32] = encode((((year + 1) / 100) % 100) as u8);
    }

    fn periodic_rate_select(&self) -> u8 {
        self.data[0x0A] & 0x0F
    }

    fn periodic_interval_ticks(&self) -> Option<u64> {
        let rate = self.periodic_rate_select();
        if !(3..=15).contains(&rate) {
            return None;
        }
        Some(1u64 << (rate - 1))
    }

    /// Set boot device priority in CMOS 0x38.
    /// `first` and `second`: 0=none, 1=floppy, 2=HDD, 3=CD-ROM, 4=BEV/network.
    pub fn set_boot_order(&mut self, first: u8, second: u8) {
        self.data[0x38] = (first << 4) | (second & 0x0F);
    }

    fn periodic_irq_enabled(&self) -> bool {
        (self.data[0x0B] & 0x40) != 0
    }

    /// Whether RTC periodic mode is currently configured and can raise IRQ8.
    pub fn periodic_irq_armed(&self) -> bool {
        self.periodic_irq_enabled() && self.periodic_interval_ticks().is_some()
    }

    /// Advance the RTC base clock by `ticks_32768` ticks.
    ///
    /// Returns `true` when a new IRQ8 edge should be raised.
    pub fn advance(&mut self, ticks_32768: u64) -> bool {
        let Some(interval) = self.periodic_interval_ticks() else {
            return false;
        };
        self.periodic_tick_credit = self.periodic_tick_credit.saturating_add(ticks_32768);
        if self.periodic_tick_credit < interval {
            return false;
        }

        // Consume all accumulated intervals (avoid IRQ starvation when
        // advance() is called infrequently relative to the periodic rate).
        self.periodic_tick_credit %= interval;
        if !self.periodic_irq_enabled() {
            return false;
        }

        self.data[0x0C] |= 0x40 | 0x80; // PF | IRQF
        if self.irq_latched {
            return false;
        }
        self.irq_latched = true;
        #[cfg(feature = "host_test")]
        cmos_log(format_args!(
            "periodic irq rate_sel={:X} statusC={:02X}",
            self.periodic_rate_select(),
            self.data[0x0C]
        ));
        true
    }
}

impl IoHandler for Cmos {
    /// Read from CMOS ports.
    ///
    /// - Port 0x70: returns last written index | NMI-disable bit.
    /// - Port 0x71: returns the NVRAM byte at the currently selected index.
    ///   Reading status register C (0x0C) clears all interrupt flags.
    fn read(&mut self, port: u16, _size: u8) -> Result<u32> {
        let val = match port {
            0x70 => {
                // Return the last written value (index + NMI bit).
                // Windows 10 bootmgr reads this to check NMI status.
                self.index | if self.nmi_disabled { 0x80 } else { 0x00 }
            }
            0x71 => {
                let idx = (self.index & 0x7F) as usize;
                let mut v = self.data[idx];
                if idx == 0x0A {
                    // SET inhibits calendar updates. UIP is read-only even when
                    // the guest writes bit 7 while adjusting the divider.
                    if self.data[0x0B] & 0x80 != 0 {
                        return Ok(u32::from(v & 0x7F));
                    }
                    // Simulate UIP (Update In Progress) toggle in Status Register A.
                    // Real MC146818 sets bit 7 for ~244µs once per second during the
                    // time update. The Windows HAL polls this in a tight loop to
                    // calibrate timing. Toggle UIP every 512 reads to simulate the
                    // update cycle boundary.
                    let prev_phase = (self.uip_counter / 512) & 1;
                    self.uip_counter = self.uip_counter.wrapping_add(1);
                    let new_phase = (self.uip_counter / 512) & 1;
                    if new_phase != 0 {
                        v |= 0x80; // UIP set
                    } else {
                        v &= !0x80; // UIP clear
                    }
                    if prev_phase != 0 && new_phase == 0 {
                        self.tick_second();
                    }
                }
                // Reading status register C clears all interrupt flags.
                if idx == 0x0C {
                    self.data[0x0C] = 0x00;
                    self.irq_latched = false;
                }
                v
            }
            _ => 0xFF,
        };
        Ok(val as u32)
    }

    /// Write to CMOS ports.
    ///
    /// - Port 0x70: selects the CMOS address (bits 0-6) and NMI disable
    ///   flag (bit 7).
    /// - Port 0x71: writes a byte to the NVRAM at the currently selected
    ///   index. Status registers C and D are read-only and writes are
    ///   ignored.
    fn write(&mut self, port: u16, _size: u8, val: u32) -> Result<()> {
        let byte = val as u8;
        match port {
            0x70 => {
                self.index = byte & 0x7F;
                self.nmi_disabled = byte & 0x80 != 0;
            }
            0x71 => {
                let idx = (self.index & 0x7F) as usize;
                // Status register C (0x0C) and D (0x0D) are read-only.
                if idx != 0x0C && idx != 0x0D {
                    #[cfg(feature = "host_test")]
                    if idx == 0x0A || idx == 0x0B {
                        cmos_log(format_args!("write reg {:02X} = {:02X}", idx, byte));
                    }
                    if idx == 0x0B && byte & 0x80 != 0 {
                        // Cancel any pending update even if the guest never
                        // polls status A before releasing SET.
                        self.uip_counter = 0;
                    }
                    self.data[idx] = byte;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod calendar_tests {
    use super::*;

    // Raw hardware bytes in order: second, minute, hour, weekday, day,
    // month, year and century. The three alarm bytes must never change.
    const FIELDS: [usize; 8] = [0, 2, 4, 6, 7, 8, 9, 0x32];

    fn check(mode: u8, before: [u8; 8], after: [u8; 8]) {
        let mut c = Cmos::new(16 << 20);
        c.data[0x0b] = mode;
        for reg in [1, 3, 5] {
            c.data[reg] = 0xc0 | reg as u8;
        }
        for (reg, byte) in FIELDS.into_iter().zip(before) {
            c.data[reg] = byte;
        }
        let mut expected = c.data;
        c.write(0x70, 1, 0x8a).unwrap();
        for n in 1..1024 {
            let status = c.read(0x71, 1).unwrap();
            assert_eq!(status & 0x80 != 0, n >= 512);
        }
        assert_eq!(c.data, expected);
        assert_eq!(c.read(0x71, 1).unwrap() & 0x80, 0);
        for (reg, byte) in FIELDS.into_iter().zip(after) {
            expected[reg] = byte;
            c.write(0x70, 1, reg as u32).unwrap();
            assert_eq!(c.read(0x71, 1).unwrap(), u32::from(byte), "CMOS {reg:#x}");
        }
        assert_eq!(c.data, expected);
    }

    #[test]
    fn bcd_minute_hour_and_month() {
        check(
            2,
            [0x59, 0x09, 0x12, 4, 0x30, 4, 0x25, 0x20],
            [0, 0x10, 0x12, 4, 0x30, 4, 0x25, 0x20],
        );
        check(
            2,
            [0x59, 0x59, 0x19, 4, 0x30, 4, 0x25, 0x20],
            [0, 0, 0x20, 4, 0x30, 4, 0x25, 0x20],
        );
        check(
            2,
            [0x59, 0x59, 0x23, 4, 0x30, 4, 0x25, 0x20],
            [0, 0, 0, 5, 1, 5, 0x25, 0x20],
        );
    }

    #[test]
    fn binary_year_and_weekday() {
        check(
            6,
            [59, 9, 12, 1, 31, 12, 23, 20],
            [0, 10, 12, 1, 31, 12, 23, 20],
        );
        check(
            6,
            [59, 59, 23, 7, 31, 12, 22, 20],
            [0, 0, 0, 1, 1, 1, 23, 20],
        );
        check(
            6,
            [59, 59, 23, 5, 31, 12, 99, 20],
            [0, 0, 0, 6, 1, 1, 0, 21],
        );
        check(
            2,
            [0x59, 0x59, 0x23, 6, 0x31, 0x12, 0x99, 0x19],
            [0, 0, 0, 7, 1, 1, 0, 0x20],
        );
    }

    #[test]
    fn gregorian_february_in_both_formats() {
        check(
            2,
            [0x59, 0x59, 0x23, 4, 0x28, 2, 0x24, 0x20],
            [0, 0, 0, 5, 0x29, 2, 0x24, 0x20],
        );
        check(
            2,
            [0x59, 0x59, 0x23, 5, 0x29, 2, 0x24, 0x20],
            [0, 0, 0, 6, 1, 3, 0x24, 0x20],
        );
        check(
            6,
            [59, 59, 23, 3, 28, 2, 23, 20],
            [0, 0, 0, 4, 1, 3, 23, 20],
        );
        check(6, [59, 59, 23, 2, 28, 2, 0, 20], [0, 0, 0, 3, 29, 2, 0, 20]);
        check(
            2,
            [0x59, 0x59, 0x23, 1, 0x28, 2, 0, 0x21],
            [0, 0, 0, 2, 1, 3, 0, 0x21],
        );
    }

    #[test]
    fn twelve_hour_noon_and_midnight() {
        check(
            0,
            [0x59, 0x59, 0x11, 1, 1, 1, 0x23, 0x20],
            [0, 0, 0x92, 1, 1, 1, 0x23, 0x20],
        );
        check(
            4,
            [59, 59, 0x80 | 11, 1, 1, 1, 23, 20],
            [0, 0, 12, 2, 2, 1, 23, 20],
        );
        check(4, [59, 59, 12, 2, 2, 1, 23, 20], [0, 0, 1, 2, 2, 1, 23, 20]);
    }

    fn write_reg(c: &mut Cmos, reg: usize, value: u8) {
        c.write(0x70, 1, reg as u32 | 0x80).unwrap();
        c.write(0x71, 1, value.into()).unwrap();
    }

    fn read_reg(c: &mut Cmos, reg: usize) -> u8 {
        c.write(0x70, 1, reg as u32 | 0x80).unwrap();
        c.read(0x71, 1).unwrap() as u8
    }

    #[test]
    fn set_clears_active_uip_and_preserves_rate() {
        let mut c = Cmos::new(16 << 20);
        for _ in 0..512 {
            read_reg(&mut c, 0x0a);
        }
        assert_eq!(read_reg(&mut c, 0x0a), 0xa6);
        write_reg(&mut c, 0x0b, 0xc2);
        assert_eq!(read_reg(&mut c, 0x0b), 0xc2);
        assert_eq!(read_reg(&mut c, 0x0a), 0x26);
        write_reg(&mut c, 0x0a, 0xa7);
        for _ in 0..2048 {
            assert_eq!(read_reg(&mut c, 0x0a), 0x27);
        }
    }

    #[test]
    fn set_blocks_carry_during_calendar_programming() {
        let mut c = Cmos::new(16 << 20);
        write_reg(&mut c, 0x0b, 0x82);
        let date = [0x59, 0x59, 0x23, 4, 0x28, 2, 0x24, 0x20];
        for (reg, byte) in FIELDS.into_iter().zip(date) {
            write_reg(&mut c, reg, byte);
            for _ in 0..1024 {
                read_reg(&mut c, 0x0a);
            }
        }
        for _ in 0..2048 {
            read_reg(&mut c, 0x0a);
        }
        assert_eq!(FIELDS.map(|reg| read_reg(&mut c, reg)), date);
        write_reg(&mut c, 0x0b, 2);
        for _ in 0..1024 {
            read_reg(&mut c, 0x0a);
        }
        assert_eq!(
            FIELDS.map(|reg| read_reg(&mut c, reg)),
            [0, 0, 0, 5, 0x29, 2, 0x24, 0x20]
        );
    }

    #[test]
    fn set_aborts_pending_update_and_restarts_one_full_cycle() {
        let mut c = Cmos::new(16 << 20);
        for _ in 0..1023 {
            read_reg(&mut c, 0x0a);
        }
        write_reg(&mut c, 0x0b, 0x86);
        for (reg, byte) in FIELDS.into_iter().zip([59, 59, 23, 7, 31, 12, 99, 20]) {
            write_reg(&mut c, reg, byte);
        }
        // No status A read between setting and clearing SET.
        write_reg(&mut c, 0x0b, 6);
        for n in 1..1024 {
            assert_eq!(read_reg(&mut c, 0x0a) & 0x80 != 0, n >= 512);
            assert_eq!(read_reg(&mut c, 0), 59);
        }
        assert_eq!(read_reg(&mut c, 0x0a) & 0x80, 0);
        assert_eq!(
            FIELDS.map(|reg| read_reg(&mut c, reg)),
            [0, 0, 0, 1, 1, 1, 0, 21]
        );
    }
}
