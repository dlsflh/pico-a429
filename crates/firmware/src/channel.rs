//! 12 通道通用路由器、三态运行时状态、锁无关 `PASS_MASKS` 与 `CyclicTx` 静态原地表
//!
//! - 每通道独立处于 `Disabled` / `Paused` / `Active` 三态，由 `ChannelDevice` 在硬件切换后更新；
//! - `PASS_MASKS` 为 12×256-bit 原子位图（`1 = 放行`），RX 热路径零锁读取；
//! - `CYCLIC_ENTRY_COUNTS` 为 12 路周期表槽位数单一无锁真相源（`0 = FreeTx`, `>=1 = CyclicTx`）。

use core::sync::atomic::{AtomicU8, AtomicU16, AtomicU32, Ordering};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, with_deadline};

use arinc429_core::baud::ArincSpeed;
use arinc429_core::protocol::{
    BinaryFrame, CHANNEL_COUNT, MAX_CYCLIC_PER_CH, ack_status, ctrl_actions, flags, frame_types,
    pack_channel_nibble, unpack_channel_nibble,
};
use arinc429_core::word::ArincWord;

/// 通道工作方向
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "debug-rtt", derive(defmt::Format))]
pub(crate) enum ChannelDirection {
    Disabled,
    Tx,
    Rx,
}

/// 多通道控制命令完成屏障共享截止超时 (ms)
const CTRL_BARRIER_TIMEOUT_MS: u64 = 200;

/// 运行时通道紧凑原子配置与三态状态 (4-bit nibble: Enable, IsRx, HighSpeed, IsActive)
static RUNTIME_CHANNEL_CONFIG: [AtomicU8; CHANNEL_COUNT] =
    [const { AtomicU8::new(0) }; CHANNEL_COUNT];

/// 每通道 `CyclicTx` 有效槽位数单一真相源 (`0 = FreeTx`, `1..=128 = CyclicTx`)
static CYCLIC_ENTRY_COUNTS: [AtomicU8; CHANNEL_COUNT] = [const { AtomicU8::new(0) }; CHANNEL_COUNT];

/// 单份锁无关 12×256-bit `pass_mask`（上电默认全 1 放行）
static PASS_MASKS: [[AtomicU32; 8]; CHANNEL_COUNT] =
    [const { [const { AtomicU32::new(0xFFFF_FFFF) }; 8] }; CHANNEL_COUNT];

static TELEMETRY_SEQ: AtomicU16 = AtomicU16::new(0);

/// 由 `ChannelDevice` 在完成 PIO/引脚状态切换后更新运行时 nibble
#[inline]
pub(crate) fn set_channel_config(
    channel_id: u8,
    dir: ChannelDirection,
    high_speed: bool,
    is_active: bool,
) {
    if (channel_id as usize) < CHANNEL_COUNT {
        let (en, is_rx) = match dir {
            ChannelDirection::Disabled => (false, false),
            ChannelDirection::Tx => (true, false),
            ChannelDirection::Rx => (true, true),
        };
        let nibble = pack_channel_nibble(en, is_rx, high_speed, en && is_active);
        RUNTIME_CHANNEL_CONFIG[channel_id as usize].store(nibble, Ordering::Release);
    }
}

/// 查询板载通道当前配置方向
#[inline]
fn channel_direction(channel_id: u8) -> Option<ChannelDirection> {
    if (channel_id as usize) < CHANNEL_COUNT {
        let nibble = RUNTIME_CHANNEL_CONFIG[channel_id as usize].load(Ordering::Acquire);
        let (en, is_rx, _, _) = unpack_channel_nibble(nibble);
        if !en {
            Some(ChannelDirection::Disabled)
        } else if is_rx {
            Some(ChannelDirection::Rx)
        } else {
            Some(ChannelDirection::Tx)
        }
    } else {
        None
    }
}

/// 查询板载通道当前波特率是否为高速 (100k)
#[inline]
pub(crate) fn channel_is_high_speed(channel_id: u8) -> bool {
    if (channel_id as usize) < CHANNEL_COUNT {
        let nibble = RUNTIME_CHANNEL_CONFIG[channel_id as usize].load(Ordering::Acquire);
        let (_, _, high_speed, _) = unpack_channel_nibble(nibble);
        high_speed
    } else {
        true
    }
}

/// 更新通道 `CyclicTx` 槽位计数 (`0 = FreeTx`, `1..=128 = CyclicTx`)
#[inline]
pub(crate) fn set_channel_cyclic_count(channel_id: u8, count: u8) {
    if (channel_id as usize) < CHANNEL_COUNT {
        CYCLIC_ENTRY_COUNTS[channel_id as usize].store(count, Ordering::Release);
    }
}

/// O(1) 无锁查询单通道 `CyclicTx` 槽位数
#[inline]
pub(crate) fn channel_cyclic_count(channel_id: u8) -> u8 {
    if (channel_id as usize) < CHANNEL_COUNT {
        CYCLIC_ENTRY_COUNTS[channel_id as usize].load(Ordering::Acquire)
    } else {
        0
    }
}

/// O(1) 无锁判断通道是否处于 `CyclicTx` 模式
#[inline]
fn channel_is_cyclic(channel_id: u8) -> bool {
    channel_cyclic_count(channel_id) > 0
}

/// 生成非 `Disabled` 通道 12-bit 掩码
pub(crate) fn non_disabled_channel_mask() -> u16 {
    let mut mask = 0u16;
    for (ch, item) in RUNTIME_CHANNEL_CONFIG.iter().enumerate() {
        let (en, _, _, _) = unpack_channel_nibble(item.load(Ordering::Acquire));
        if en {
            mask |= 1u16 << ch;
        }
    }
    mask
}

/// 将 12 通道运行时配置（含 `is_active` 位）编码为两个 32 位载荷字
pub(crate) fn pack_runtime_channels() -> (u32, u32) {
    let mut p0 = 0u32;
    let mut p1 = 0u32;
    for (ch, item) in RUNTIME_CHANNEL_CONFIG.iter().enumerate().take(8) {
        let nibble = (item.load(Ordering::Acquire) & 0x0F) as u32;
        p0 |= nibble << (ch * 4);
    }
    for (ch, item) in RUNTIME_CHANNEL_CONFIG.iter().enumerate().skip(8) {
        let nibble = (item.load(Ordering::Acquire) & 0x0F) as u32;
        p1 |= nibble << ((ch - 8) * 4);
    }
    (p0, p1)
}

/// 批量提交指定通道的 256-bit `pass_mask`
#[inline]
pub(crate) fn commit_pass_mask(channel_id: u8, words: &[u32; 8]) {
    if (channel_id as usize) < CHANNEL_COUNT {
        let dst = &PASS_MASKS[channel_id as usize];
        for (i, &w) in words.iter().enumerate() {
            dst[i].store(w, Ordering::Relaxed);
        }
    }
}

/// 重置指定通道 `pass_mask` 为全放行 (`0xFFFF_FFFF`)
#[inline]
pub(crate) fn reset_pass_mask(channel_id: u8) {
    if (channel_id as usize) < CHANNEL_COUNT {
        for word in &PASS_MASKS[channel_id as usize] {
            word.store(0xFFFF_FFFF, Ordering::Relaxed);
        }
    }
}

/// 重置全部 12 路 `pass_mask` 为全放行
pub(crate) fn reset_all_pass_masks() {
    for ch in 0..CHANNEL_COUNT as u8 {
        reset_pass_mask(ch);
    }
}

/// RX 热路径 O(1) 无锁位与判断 (`label` 已转为八进制工程编号 `0..=255`)
#[inline(always)]
pub(crate) fn pass_mask_matches(channel_id: u8, label_octal: usize) -> bool {
    let word = PASS_MASKS[channel_id as usize][label_octal >> 5].load(Ordering::Relaxed);
    (word & (1u32 << (label_octal & 31))) != 0
}

/// 计算 `QUERY_STATUS` `p1[16..28]` 12-bit 扩展状态掩码：
/// - RX 通道：`1` 表示配置了非默认 `pass_mask` (`is_masked`)
/// - TX 通道：`1` 表示当前处于 `CyclicTx` 模式 (`is_cyclic`)
pub(crate) fn channel_status_flags_mask() -> u16 {
    let mut mask = 0u16;
    for (ch, words) in PASS_MASKS.iter().enumerate() {
        match channel_direction(ch as u8) {
            Some(ChannelDirection::Rx) => {
                let mut is_default = true;
                for w in words {
                    if w.load(Ordering::Relaxed) != 0xFFFF_FFFF {
                        is_default = false;
                        break;
                    }
                }
                if !is_default {
                    mask |= 1u16 << ch;
                }
            }
            Some(ChannelDirection::Tx) if channel_is_cyclic(ch as u8) => {
                mask |= 1u16 << ch;
            }
            _ => {}
        }
    }
    mask
}

/// 通道操作错误枚举
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "debug-rtt", derive(defmt::Format))]
pub(crate) enum ChannelError {
    ChannelOutOfRange,
    NotTxChannel,
    QueueFull,
    NotActive,
    CyclicModeActive,
}

impl ChannelError {
    #[inline]
    pub(crate) const fn to_ack_status(self) -> u8 {
        match self {
            Self::CyclicModeActive => ack_status::ERR_CYCLIC_MODE,
            Self::NotActive => ack_status::ERR_MODE_CONFLICT,
            Self::NotTxChannel | Self::ChannelOutOfRange => ack_status::ERR_INVALID_PARAM,
            Self::QueueFull => ack_status::ERR_BUFFER_FULL,
        }
    }
}

/// 周期发送表条目 (16 B 自然对齐)
#[derive(Debug, Clone, Copy)]
pub(crate) struct CyclicEntry {
    pub(crate) raw_word: u32,
    pub(crate) period_us: u32,
    pub(crate) next_due_ticks: u64,
}

impl CyclicEntry {
    const EMPTY: Self = Self {
        raw_word: 0,
        period_us: 0,
        next_due_ticks: 0,
    };
}

/// 单通道 `.bss` 原地静态周期表与 `O(log N)` 索引最小堆 (`2,176 B/通道`)
pub(crate) struct CyclicTable {
    pub(crate) entries: [CyclicEntry; MAX_CYCLIC_PER_CH],
    /// 二叉最小堆存放槽位下标 `0..cyclic_len`；`entries` 下标保持 TOML 声明顺序永不搬移，保证 `UpdateCyclicWord` 为 O(1)
    pub(crate) heap: [u8; MAX_CYCLIC_PER_CH],
}

impl CyclicTable {
    pub(crate) const fn new() -> Self {
        Self {
            entries: [CyclicEntry::EMPTY; MAX_CYCLIC_PER_CH],
            heap: [0u8; MAX_CYCLIC_PER_CH],
        }
    }

    #[inline]
    fn is_slot_earlier(&self, slot_a: u8, slot_b: u8) -> bool {
        let a = &self.entries[slot_a as usize];
        let b = &self.entries[slot_b as usize];
        if a.next_due_ticks != b.next_due_ticks {
            a.next_due_ticks < b.next_due_ticks
        } else if a.period_us != b.period_us {
            a.period_us < b.period_us
        } else {
            slot_a < slot_b
        }
    }

    /// 堆顶下沉调整（非泛型单份编译，`bool` 直比消除三态 `Ordering` 开销）
    #[inline(never)]
    pub(crate) fn sift_down(&mut self, len: usize, mut pos: usize) {
        loop {
            let left = pos * 2 + 1;
            if left >= len {
                break;
            }
            let right = left + 1;
            let mut smallest = left;
            if right < len && self.is_slot_earlier(self.heap[right], self.heap[left]) {
                smallest = right;
            }
            if self.is_slot_earlier(self.heap[smallest], self.heap[pos]) {
                self.heap.swap(pos, smallest);
                pos = smallest;
            } else {
                break;
            }
        }
    }

    /// 激活时刻按 `(period_us 升序, slot_idx 升序)` 计算零黑屏错峰偏移并 O(N) Floyd 建堆
    #[inline(never)]
    pub(crate) fn init_schedule(&mut self, len: usize, start_now: u64, word_time_us: u64) {
        if len == 0 {
            return;
        }
        for (i, slot_ref) in self.heap.iter_mut().enumerate().take(len) {
            *slot_ref = i as u8;
        }
        for i in 1..len {
            let key = self.heap[i];
            let key_period = self.entries[key as usize].period_us;
            let mut j = i;
            while j > 0 {
                let prev = self.heap[j - 1];
                let prev_period = self.entries[prev as usize].period_us;
                if prev_period > key_period || (prev_period == key_period && prev > key) {
                    self.heap[j] = prev;
                    j -= 1;
                } else {
                    break;
                }
            }
            self.heap[j] = key;
        }

        for rank in 0..len {
            let slot = self.heap[rank] as usize;
            let offset_ticks = Duration::from_micros((rank as u64) * word_time_us).as_ticks();
            self.entries[slot].next_due_ticks = start_now + offset_ticks;
        }

        for i in (0..(len / 2)).rev() {
            self.sift_down(len, i);
        }
    }
}

/// 控制命令完成屏障结果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CtrlResult {
    pub(crate) status: u8,
    pub(crate) p0: u32,
    pub(crate) p1: u32,
}

impl CtrlResult {
    #[inline]
    pub(crate) const fn ok(p0: u32, p1: u32) -> Self {
        Self {
            status: ack_status::OK,
            p0,
            p1,
        }
    }

    #[inline]
    pub(crate) const fn err(status: u8) -> Self {
        Self {
            status,
            p0: 0,
            p1: 0,
        }
    }
}

/// 接收到的单帧消息包
#[derive(Debug, Clone, Copy)]
pub(crate) struct InboundArincFrame {
    pub(crate) channel_id: u8,
    pub(crate) timestamp_us: u32,
    pub(crate) word: ArincWord,
    pub(crate) parity_ok: bool,
    pub(crate) high_speed: bool,
}

impl InboundArincFrame {
    /// 转换为上位机通信所需的标准 16 字节二进制遥测帧
    pub(crate) fn to_binary_frame(self) -> BinaryFrame {
        let mut f = 0u8;
        if !self.parity_ok {
            f |= flags::PARITY_ERROR;
        }
        if self.high_speed {
            f |= flags::SPEED_100K;
        }
        let seq = TELEMETRY_SEQ.fetch_add(1, Ordering::Relaxed);

        BinaryFrame::new_full(
            frame_types::ARINC_DATA,
            self.channel_id,
            f,
            seq,
            self.timestamp_us,
            self.word.to_raw(),
        )
    }
}

/// 通道动态配置与控制命令
#[derive(Debug, Clone, Copy)]
pub(crate) enum ChannelControlCmd {
    Configure {
        direction: ChannelDirection,
        high_speed: bool,
        auto_run: bool,
    },
    Run,
    Stop,
    Reset,
    PurgeTx,
    AddCyclicTx {
        period_us: u32,
        raw_word: u32,
    },
    UpdateCyclicWord {
        slot_idx: u8,
        raw_word: u32,
    },
}

pub(crate) static CHANNEL_TX_QUEUES: [Channel<CriticalSectionRawMutex, u32, 256>; CHANNEL_COUNT] =
    [const { Channel::new() }; CHANNEL_COUNT];

pub(crate) static CHANNEL_CTRL_QUEUES: [Channel<CriticalSectionRawMutex, ChannelControlCmd, 4>;
    CHANNEL_COUNT] = [const { Channel::new() }; CHANNEL_COUNT];

/// 控制与排空完成屏障信号
pub(crate) static CTRL_DONE_SIGNALS: [Signal<CriticalSectionRawMutex, CtrlResult>; CHANNEL_COUNT] =
    [const { Signal::new() }; CHANNEL_COUNT];

pub(crate) static GLOBAL_RX_QUEUE: Channel<CriticalSectionRawMutex, InboundArincFrame, 4096> =
    Channel::new();

pub(crate) static CUMULATIVE_CONSUMED_COUNTER: [AtomicU32; CHANNEL_COUNT] =
    [const { AtomicU32::new(0) }; CHANNEL_COUNT];

pub(crate) static DROPPED_TX_WORDS: [AtomicU32; CHANNEL_COUNT] =
    [const { AtomicU32::new(0) }; CHANNEL_COUNT];

pub(crate) static DROPPED_RX_FRAMES: [AtomicU32; CHANNEL_COUNT] =
    [const { AtomicU32::new(0) }; CHANNEL_COUNT];

pub(crate) static LAST_REPORTED_HANDLED: [AtomicU32; CHANNEL_COUNT] =
    [const { AtomicU32::new(0) }; CHANNEL_COUNT];

pub(crate) static CREDIT_DIRTY_MASK: AtomicU16 = AtomicU16::new(0);
pub(crate) static RX_OVERFLOW_DIRTY_MASK: AtomicU16 = AtomicU16::new(0);
pub(crate) static CREDIT_SIGNAL: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// 记录 RX 共享队列满溢丢帧并唤醒 USB 发送任务节流告警（开机单调累计）
#[inline]
pub(crate) fn record_rx_drop(channel_id: u8) {
    if (channel_id as usize) >= CHANNEL_COUNT {
        return;
    }
    DROPPED_RX_FRAMES[channel_id as usize].fetch_add(1, Ordering::Relaxed);
    RX_OVERFLOW_DIRTY_MASK.fetch_or(1u16 << channel_id, Ordering::Release);
    CREDIT_SIGNAL.signal(());
}

#[inline]
pub(crate) fn channel_total_handled(channel_id: u8) -> u32 {
    if (channel_id as usize) >= CHANNEL_COUNT {
        return 0;
    }
    let ch = channel_id as usize;
    let consumed = CUMULATIVE_CONSUMED_COUNTER[ch].load(Ordering::Relaxed);
    let dropped = DROPPED_TX_WORDS[ch].load(Ordering::Relaxed);
    consumed.wrapping_add(dropped)
}

/// 查询通道当前流量控制窗口快照 `(ceiling, free_slots, total_handled)`
#[inline]
pub(crate) fn channel_credit_snapshot(channel_id: u8) -> (u32, u32, u32) {
    if (channel_id as usize) >= CHANNEL_COUNT {
        return (0, 0, 0);
    }
    let ceiling =
        ArincSpeed::from_high_speed(channel_is_high_speed(channel_id)).tx_credit_ceiling();
    let queued = CHANNEL_TX_QUEUES[channel_id as usize].len() as u32;
    let free_slots = ceiling.saturating_sub(queued);
    let total_handled = channel_total_handled(channel_id);
    (ceiling, free_slots, total_handled)
}

/// 触发通道流量控制检查并按需标记脏位与唤醒 USB 发送任务
pub(crate) fn check_and_mark_credit_dirty(channel_id: u8) {
    if (channel_id as usize) >= CHANNEL_COUNT {
        return;
    }
    let ch = channel_id as usize;
    let total_handled = channel_total_handled(channel_id);
    let last = LAST_REPORTED_HANDLED[ch].load(Ordering::Relaxed);
    let delta = total_handled.wrapping_sub(last);

    let threshold = if channel_is_high_speed(channel_id) {
        64
    } else {
        8
    };

    if delta >= threshold || (CHANNEL_TX_QUEUES[ch].is_empty() && delta > 0) {
        CREDIT_DIRTY_MASK.fetch_or(1 << channel_id, Ordering::Release);
        CREDIT_SIGNAL.signal(());
    }
}

/// 向指定通道投递发送数据帧 (非阻塞 Fail-Fast：仅 `Active + Tx` 通道可入队；被拒帧按需计入丢弃统计)
pub(crate) fn send_to_channel_tx(
    channel_id: u8,
    raw_word: u32,
    count_drop_on_reject: bool,
) -> Result<(), ChannelError> {
    if (channel_id as usize) >= CHANNEL_COUNT {
        return Err(ChannelError::ChannelOutOfRange);
    }
    let nibble = RUNTIME_CHANNEL_CONFIG[channel_id as usize].load(Ordering::Acquire);
    let (en, is_rx, _, is_active) = unpack_channel_nibble(nibble);
    if !en || !is_active {
        return Err(ChannelError::NotActive);
    }
    if is_rx {
        return Err(ChannelError::NotTxChannel);
    }
    if channel_is_cyclic(channel_id) {
        return Err(ChannelError::CyclicModeActive);
    }

    if CHANNEL_TX_QUEUES[channel_id as usize]
        .try_send(raw_word)
        .is_err()
    {
        if count_drop_on_reject {
            DROPPED_TX_WORDS[channel_id as usize].fetch_add(1, Ordering::Relaxed);
            check_and_mark_credit_dirty(channel_id);
        }
        Err(ChannelError::QueueFull)
    } else {
        Ok(())
    }
}

/// 向单通道派发控制命令并等待结构化结果
pub(crate) async fn dispatch_single_cmd(channel: u8, cmd: ChannelControlCmd) -> Option<CtrlResult> {
    if (channel as usize) >= CHANNEL_COUNT {
        return None;
    }
    let ch = channel as usize;
    CTRL_DONE_SIGNALS[ch].reset();
    CHANNEL_CTRL_QUEUES[ch].send(cmd).await;
    with_deadline(
        Instant::now() + Duration::from_millis(CTRL_BARRIER_TIMEOUT_MS),
        CTRL_DONE_SIGNALS[ch].wait(),
    )
    .await
    .ok()
}

/// 批量向目标通道掩码派发控制命令，并共享总计 200ms 截止时间等待全部通道状态切换完成
async fn dispatch_mask_barrier<F>(mask: u16, make_cmd: F) -> bool
where
    F: Fn(usize) -> ChannelControlCmd,
{
    let mask = mask & 0x0FFF;
    if mask == 0 {
        return true;
    }

    for (ch, sig) in CTRL_DONE_SIGNALS.iter().enumerate() {
        if (mask & (1u16 << ch)) != 0 {
            sig.reset();
        }
    }
    for (ch, queue) in CHANNEL_CTRL_QUEUES.iter().enumerate() {
        if (mask & (1u16 << ch)) != 0 {
            queue.send(make_cmd(ch)).await;
        }
    }

    let deadline = Instant::now() + Duration::from_millis(CTRL_BARRIER_TIMEOUT_MS);
    let mut all_ok = true;
    for (ch, sig) in CTRL_DONE_SIGNALS.iter().enumerate() {
        if (mask & (1u16 << ch)) != 0 {
            match with_deadline(deadline, sig.wait()).await {
                Ok(res) if res.status == ack_status::OK => {}
                _ => all_ok = false,
            }
        }
    }
    all_ok
}

/// 按 12-bit 掩码执行 `Stop` / `Run` / `Reset` 并等待完成屏障
pub(crate) async fn dispatch_ctrl_channels(mask: u16, action: u32) -> bool {
    let cmd = match action {
        ctrl_actions::STOP => ChannelControlCmd::Stop,
        ctrl_actions::RUN => ChannelControlCmd::Run,
        _ => ChannelControlCmd::Reset,
    };
    dispatch_mask_barrier(mask, |_| cmd).await
}

/// 配置单通道方向与速率，并按 `auto_run` 进入 `Paused` 或 `Active`（带完成屏障）
pub(crate) async fn apply_channel_config(
    channel: u8,
    dir: ChannelDirection,
    high_speed: bool,
    auto_run: bool,
) -> bool {
    if (channel as usize) >= CHANNEL_COUNT {
        return false;
    }
    dispatch_mask_barrier(1u16 << channel, |_| ChannelControlCmd::Configure {
        direction: dir,
        high_speed,
        auto_run,
    })
    .await
}

/// 批量应用 12 通道配置（每通道按 `is_active` 进入 `Paused` 或 `Active`，共享 200ms 完成屏障）
pub(crate) async fn apply_all_channels_batch(
    channels: &[(bool, bool, bool, bool); CHANNEL_COUNT],
) -> bool {
    dispatch_mask_barrier(0x0FFF, |ch| {
        let (enable, is_rx, high_speed, is_active) = channels[ch];
        let dir = if !enable {
            ChannelDirection::Disabled
        } else if is_rx {
            ChannelDirection::Rx
        } else {
            ChannelDirection::Tx
        };
        ChannelControlCmd::Configure {
            direction: dir,
            high_speed,
            auto_run: enable && is_active,
        }
    })
    .await
}
