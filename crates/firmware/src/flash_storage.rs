//! 片上非易失 Flash 配置存储管理器 (RP2350 On-Chip Flash NV Storage)
//!
//! 在 4MB Flash 末尾保留 8 KB 双扇区 (Sector A: 0x003F_E000, Sector B: 0x003F_F000) 实现 A/B Ping-Pong 掉电原子持久化：
//! - 支持 4 个独立配置 Profile 槽位与开机自启动槽位指定，完整持久化 12 通道配置与 LabelFilter；
//! - 元数据页附带单调递增 generation 与 CRC16 校验，每次写入仅擦写非激活扇区，任何时刻掉电至少保留上一个完整有效版本；
//! - 兼容从旧单扇区固件 (0x003F_F000) 平滑迁移，并在内部独占单个 scratch 缓冲以节省 9 KB SRAM 与消除 static mut UB。

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::Mutex;

use arinc429_core::protocol::{PROFILE_MAGIC, PROFILE_RECORD_LEN, ProfileRecord, crc16_ccitt};

pub static FLASH_MGR: Mutex<CriticalSectionRawMutex, Option<FlashProfileManager>> =
    Mutex::new(None);

pub const FLASH_BASE: u32 = 0x1000_0000;
pub const FLASH_CAPACITY: usize = 4 * 1024 * 1024;
pub const SECTOR_SIZE: usize = 4096;
pub const SECTOR_A_OFFSET: u32 = (FLASH_CAPACITY - 2 * SECTOR_SIZE) as u32;
pub const SECTOR_B_OFFSET: u32 = (FLASH_CAPACITY - SECTOR_SIZE) as u32;
pub const MAX_PROFILE_SLOTS: usize = 4;
pub const SECTOR_MAGIC: u32 = 0x5345_4354; // "SECT"

const META_OFFSET: usize = MAX_PROFILE_SLOTS * PROFILE_RECORD_LEN;
const META_PAGE_LEN: usize = 256;

/// 存储扇区已使用总长度：4 个 512 字节 Profile 记录 (2048B) + 1 个 256 字节元数据页 (256B) = 2304 字节 (9 个 256B 页)
pub const SECTOR_STORAGE_LEN: usize = META_OFFSET + META_PAGE_LEN;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlashError {
    InvalidSlot(u8),
    EmptySlot,
    CrcMismatch,
}

/// RP2350 BootROM 内部常驻 Flash 驱动函数指针表 (零代码段搬运、零 Flash 占用)
#[repr(C)]
struct BootRomPointers {
    connect_internal_flash: unsafe extern "C" fn() -> (),
    flash_exit_xip: unsafe extern "C" fn() -> (),
    flash_range_erase:
        unsafe extern "C" fn(addr: u32, count: usize, block_size: u32, block_cmd: u8) -> (),
    flash_range_program: unsafe extern "C" fn(addr: u32, data: *const u8, count: usize) -> (),
    flash_flush_cache: unsafe extern "C" fn() -> (),
    flash_enter_cmd_xip: unsafe extern "C" fn() -> (),
}

impl BootRomPointers {
    #[inline(always)]
    fn get() -> Self {
        Self {
            connect_internal_flash: embassy_rp::rom_data::connect_internal_flash::ptr(),
            flash_exit_xip: embassy_rp::rom_data::flash_exit_xip::ptr(),
            flash_range_erase: embassy_rp::rom_data::flash_range_erase::ptr(),
            flash_range_program: embassy_rp::rom_data::flash_range_program::ptr(),
            flash_flush_cache: embassy_rp::rom_data::flash_flush_cache::ptr(),
            flash_enter_cmd_xip: embassy_rp::rom_data::flash_enter_cmd_xip::ptr(),
        }
    }
}

/// 放置在 SRAM (.data.ram_func) 中的安全 Flash 擦写底层执行函数
/// 保证在 XIP 关闭期间，指令完全从 SRAM 读取，绝不触发 Flash 指令取指或 panic 跨回 Flash
#[inline(never)]
#[unsafe(link_section = ".data.ram_func")]
unsafe fn write_flash_inner_rom(
    ptrs: &BootRomPointers,
    offset: u32,
    data: *const u8,
    data_len: usize,
) {
    unsafe {
        (ptrs.connect_internal_flash)();
        (ptrs.flash_exit_xip)();
        (ptrs.flash_range_erase)(offset, SECTOR_SIZE, 1 << 31, 0);
        (ptrs.flash_range_program)(offset, data, data_len);
        (ptrs.flash_flush_cache)();
        (ptrs.flash_enter_cmd_xip)();
    }
}

pub struct FlashProfileManager {
    scratch: [u8; SECTOR_STORAGE_LEN],
}

impl Default for FlashProfileManager {
    fn default() -> Self {
        Self::new()
    }
}

impl FlashProfileManager {
    pub const fn new() -> Self {
        Self {
            scratch: [0u8; SECTOR_STORAGE_LEN],
        }
    }

    fn read_flash_bytes(flash_offset: u32, dst: &mut [u8]) {
        let flash_ptr = (FLASH_BASE + flash_offset) as *const u8;
        unsafe {
            core::ptr::copy_nonoverlapping(flash_ptr, dst.as_mut_ptr(), dst.len());
        }
    }

    fn read_sector_meta(sector_offset: u32) -> Option<(Option<u8>, u32)> {
        let mut meta = [0u8; META_PAGE_LEN];
        Self::read_flash_bytes(sector_offset + META_OFFSET as u32, &mut meta);

        let magic = u32::from_le_bytes([meta[0], meta[1], meta[2], meta[3]]);
        if magic != SECTOR_MAGIC {
            return None;
        }
        let generation = u32::from_le_bytes([meta[8], meta[9], meta[10], meta[11]]);
        if generation == 0 {
            return None;
        }
        let stored_crc = u16::from_le_bytes([meta[254], meta[255]]);
        if crc16_ccitt(&meta[..254]) != stored_crc {
            return None;
        }
        let boot_slot = if (meta[4] as usize) < MAX_PROFILE_SLOTS {
            Some(meta[4])
        } else {
            None
        };
        Some((boot_slot, generation))
    }

    /// 兼容从旧单扇区固件 (0x003F_F000, 无 generation 与 meta_crc16) 平滑读取升级
    fn check_legacy_sector_b() -> Option<Option<u8>> {
        let mut meta = [0u8; META_PAGE_LEN];
        Self::read_flash_bytes(SECTOR_B_OFFSET + META_OFFSET as u32, &mut meta);
        let magic = u32::from_le_bytes([meta[0], meta[1], meta[2], meta[3]]);
        let generation = u32::from_le_bytes([meta[8], meta[9], meta[10], meta[11]]);
        let stored_crc = u16::from_le_bytes([meta[254], meta[255]]);

        if magic == SECTOR_MAGIC && generation == 0 && stored_crc == 0 {
            let boot = if (meta[4] as usize) < MAX_PROFILE_SLOTS {
                Some(meta[4])
            } else {
                None
            };
            return Some(boot);
        }

        // 旧版 save_profile 可能仅写了 ProfileRecord 而未置位 SECTOR_MAGIC
        let mut rec_bytes = [0u8; PROFILE_RECORD_LEN];
        for slot in 0..MAX_PROFILE_SLOTS {
            Self::read_flash_bytes(
                SECTOR_B_OFFSET + (slot * PROFILE_RECORD_LEN) as u32,
                &mut rec_bytes,
            );
            if ProfileRecord::from_bytes(&rec_bytes).verify() {
                return Some(None);
            }
        }
        None
    }

    /// 选择当前有效的最新扇区 `(sector_offset, boot_slot, generation)`
    fn active_sector(&self) -> Option<(u32, Option<u8>, u32)> {
        let meta_a = Self::read_sector_meta(SECTOR_A_OFFSET);
        let meta_b = Self::read_sector_meta(SECTOR_B_OFFSET);

        match (meta_a, meta_b) {
            (Some((boot_a, gen_a)), Some((boot_b, gen_b))) => {
                if gen_a >= gen_b {
                    Some((SECTOR_A_OFFSET, boot_a, gen_a))
                } else {
                    Some((SECTOR_B_OFFSET, boot_b, gen_b))
                }
            }
            (Some((boot_a, gen_a)), None) => Some((SECTOR_A_OFFSET, boot_a, gen_a)),
            (None, Some((boot_b, gen_b))) => Some((SECTOR_B_OFFSET, boot_b, gen_b)),
            (None, None) => Self::check_legacy_sector_b().map(|boot| (SECTOR_B_OFFSET, boot, 0)),
        }
    }

    fn prepare_scratch_from_active(&mut self) -> (u32, u32, Option<u8>) {
        if let Some((active_off, boot_slot, generation)) = self.active_sector() {
            Self::read_flash_bytes(active_off, &mut self.scratch);
            let target_off = if active_off == SECTOR_A_OFFSET {
                SECTOR_B_OFFSET
            } else {
                SECTOR_A_OFFSET
            };
            let next_gen = generation.wrapping_add(1).max(1);
            (target_off, next_gen, boot_slot)
        } else {
            self.scratch.fill(0);
            self.scratch[META_OFFSET + 4] = 0xFF;
            (SECTOR_A_OFFSET, 1, None)
        }
    }

    fn commit_scratch(
        &mut self,
        target_offset: u32,
        next_gen: u32,
        boot_slot: Option<u8>,
    ) -> Result<(), FlashError> {
        let meta = &mut self.scratch[META_OFFSET..SECTOR_STORAGE_LEN];
        meta[0..4].copy_from_slice(&SECTOR_MAGIC.to_le_bytes());
        meta[4] = boot_slot.unwrap_or(0xFF);
        meta[5..8].fill(0);
        meta[8..12].copy_from_slice(&next_gen.to_le_bytes());
        meta[12..254].fill(0);
        let crc = crc16_ccitt(&meta[..254]);
        meta[254..256].copy_from_slice(&crc.to_le_bytes());

        let ptrs = BootRomPointers::get();
        let data_ptr = self.scratch.as_ptr();
        cortex_m::interrupt::free(|_| unsafe {
            write_flash_inner_rom(&ptrs, target_offset, data_ptr, SECTOR_STORAGE_LEN);
        });
        Ok(())
    }

    /// 零拷贝直接从当前激活扇区读取单槽位 ProfileRecord (仅消耗 512B 局部栈空间)
    pub fn load_profile(&mut self, slot: u8) -> Result<ProfileRecord, FlashError> {
        if slot as usize >= MAX_PROFILE_SLOTS {
            return Err(FlashError::InvalidSlot(slot));
        }

        let Some((active_off, _, _)) = self.active_sector() else {
            return Err(FlashError::EmptySlot);
        };

        let offset = (slot as usize) * PROFILE_RECORD_LEN;
        let mut rec_bytes = [0u8; PROFILE_RECORD_LEN];
        Self::read_flash_bytes(active_off + offset as u32, &mut rec_bytes);
        let record = ProfileRecord::from_bytes(&rec_bytes);

        if !record.verify() {
            return Err(FlashError::EmptySlot);
        }
        Ok(record)
    }

    /// 完整保存包含 12 通道方向、速率与 LabelFilter 规则的 Profile (写入非激活扇区)
    pub fn save_profile(
        &mut self,
        slot: u8,
        name: &[u8; 32],
        directions: &[u8; 12],
        speeds: &[u8; 12],
        filter_modes: &[u8; 12],
        filter_bitmaps: &[[u32; 8]; 12],
    ) -> Result<(), FlashError> {
        if slot as usize >= MAX_PROFILE_SLOTS {
            return Err(FlashError::InvalidSlot(slot));
        }

        let (target_off, next_gen, boot_slot) = self.prepare_scratch_from_active();

        let mut rec = ProfileRecord {
            magic: PROFILE_MAGIC,
            slot,
            is_valid: 1,
            name: *name,
            directions: *directions,
            speeds: *speeds,
            filter_modes: *filter_modes,
            filter_bitmaps: *filter_bitmaps,
            crc16: 0,
        };
        rec.crc16 = rec.compute_crc();

        let offset = (slot as usize) * PROFILE_RECORD_LEN;
        self.scratch[offset..offset + PROFILE_RECORD_LEN].copy_from_slice(&rec.to_bytes());

        self.commit_scratch(target_off, next_gen, boot_slot)
    }

    pub fn set_boot_slot(&mut self, slot: u8) -> Result<(), FlashError> {
        if slot as usize >= MAX_PROFILE_SLOTS {
            return Err(FlashError::InvalidSlot(slot));
        }

        // 严格前置校验：必须确认目标槽位包含有效配置且通过 CRC16 校验，严禁将空槽位设为自启
        self.load_profile(slot)?;

        let (target_off, next_gen, _) = self.prepare_scratch_from_active();
        self.commit_scratch(target_off, next_gen, Some(slot))
    }

    /// 清空开机自启动设置 (写入有效空头并递增 generation，避免重启后旧扇区复活)
    pub fn clear_boot_slot(&mut self) -> Result<(), FlashError> {
        let (target_off, next_gen, _) = self.prepare_scratch_from_active();
        self.commit_scratch(target_off, next_gen, None)
    }

    /// 清空指定槽位的配置 Profile (将其完全归零并清除 CRC)
    pub fn clear_slot(&mut self, slot: u8) -> Result<(), FlashError> {
        if slot as usize >= MAX_PROFILE_SLOTS {
            return Err(FlashError::InvalidSlot(slot));
        }

        let (target_off, next_gen, mut boot_slot) = self.prepare_scratch_from_active();
        let offset = (slot as usize) * PROFILE_RECORD_LEN;
        self.scratch[offset..offset + PROFILE_RECORD_LEN].fill(0);

        if boot_slot == Some(slot) {
            boot_slot = None;
        }

        self.commit_scratch(target_off, next_gen, boot_slot)
    }

    /// 清空所有 4 个槽位与自启动元数据 (写入带递增 generation 的有效空扇区，防止旧扇区复活)
    pub fn clear_all(&mut self) -> Result<(), FlashError> {
        let (target_off, next_gen, _) = self.prepare_scratch_from_active();
        self.scratch.fill(0);
        self.commit_scratch(target_off, next_gen, None)
    }

    /// 读取当前激活扇区的自启动槽位
    pub fn get_boot_slot(&self) -> Option<u8> {
        self.active_sector().and_then(|(_, boot_slot, _)| boot_slot)
    }
}
