use std::sync::Mutex;
use std::sync::atomic::{AtomicU16, Ordering};
use tokio::sync::Notify;

pub const CHANNEL_COUNT: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelSpeed {
    High100k,
    Low12k5,
}

impl ChannelSpeed {
    pub fn default_credit_ceiling(&self) -> u32 {
        match self {
            Self::High100k => 128,
            Self::Low12k5 => 32,
        }
    }

    pub fn line_rate_hz(&self) -> u32 {
        match self {
            Self::High100k => 2778,
            Self::Low12k5 => 347,
        }
    }
}

struct ChannelFlowState {
    speed: ChannelSpeed,
    ceiling: u32,
    baseline_consumed: u32,
    sent_count: u32,
    reported_consumed: u32,
    reported_available_slots: u32,
    aborted: bool,
    abort_epoch: u64,
}

impl Default for ChannelFlowState {
    fn default() -> Self {
        Self {
            speed: ChannelSpeed::High100k,
            ceiling: 128,
            baseline_consumed: 0,
            sent_count: 0,
            reported_consumed: 0,
            reported_available_slots: 128,
            aborted: false,
            abort_epoch: 0,
        }
    }
}

impl ChannelFlowState {
    fn usable_credit(&self) -> u32 {
        if self.aborted {
            return 0;
        }
        let rel = self.reported_consumed.wrapping_sub(self.baseline_consumed);
        let diff = self.sent_count.wrapping_sub(rel) as i32;
        let in_flight = diff.max(0) as u32;
        let headroom = self.ceiling.saturating_sub(in_flight);
        headroom.min(self.reported_available_slots)
    }
}

pub struct ChannelScheduler {
    state: Mutex<ChannelFlowState>,
    credit_notify: Notify,
}

impl Default for ChannelScheduler {
    fn default() -> Self {
        Self {
            state: Mutex::new(ChannelFlowState::default()),
            credit_notify: Notify::new(),
        }
    }
}

impl ChannelScheduler {
    pub fn speed(&self) -> ChannelSpeed {
        self.state.lock().unwrap().speed
    }

    pub fn ceiling(&self) -> u32 {
        self.state.lock().unwrap().ceiling
    }

    pub fn current_epoch(&self) -> u64 {
        self.state.lock().unwrap().abort_epoch
    }

    pub fn is_aborted(&self) -> bool {
        self.state.lock().unwrap().aborted
    }

    pub fn set_speed(&self, speed: ChannelSpeed) {
        let mut lock = self.state.lock().unwrap();
        lock.speed = speed;
        lock.ceiling = speed.default_credit_ceiling();
        lock.reported_available_slots = lock.reported_available_slots.min(lock.ceiling);
    }

    /// 显式同步权威基线（由 SYNC_CREDITS 握手调用），禁止跨通道误重置其他正在发流的通道
    pub fn sync_baseline(&self, ceiling: u32, available_slots: u32, cumulative_handled: u32) {
        let mut lock = self.state.lock().unwrap();
        let ceiling = ceiling.max(1);
        lock.speed = if ceiling >= 128 {
            ChannelSpeed::High100k
        } else {
            ChannelSpeed::Low12k5
        };
        lock.ceiling = ceiling;
        let avail = available_slots.min(ceiling);
        lock.baseline_consumed = cumulative_handled;
        lock.reported_consumed = cumulative_handled;
        lock.reported_available_slots = avail;
        lock.sent_count = ceiling.saturating_sub(avail);
        lock.aborted = false;
        let usable = lock.usable_credit();
        drop(lock);

        if usable > 0 {
            self.credit_notify.notify_waiters();
        }
    }

    pub fn on_credit_update(&self, available_slots: u32, cumulative_handled: u32) {
        let mut lock = self.state.lock().unwrap();
        // 单调性校验：丢弃乱序晚到的旧 STREAM_CREDIT 帧，严防回绕下溢
        if (cumulative_handled.wrapping_sub(lock.reported_consumed) as i32) < 0 {
            return;
        }
        lock.reported_consumed = cumulative_handled;
        lock.reported_available_slots = available_slots.min(lock.ceiling);

        // 若因固件 wait_push 挂起窗口出现 1 字快照偏移，顺移 baseline 自愈对齐
        let rel = lock.reported_consumed.wrapping_sub(lock.baseline_consumed);
        let diff = lock.sent_count.wrapping_sub(rel) as i32;
        if diff < 0 {
            lock.baseline_consumed = lock.baseline_consumed.wrapping_add((-diff) as u32);
        }

        let usable = lock.usable_credit();
        drop(lock);

        if usable > 0 {
            self.credit_notify.notify_waiters();
        }
    }

    pub async fn acquire_credit(&self) -> Result<u64, &'static str> {
        loop {
            {
                let mut lock = self.state.lock().unwrap();
                if lock.aborted {
                    return Err("Channel streaming was aborted");
                }
                if lock.usable_credit() > 0 {
                    lock.sent_count = lock.sent_count.wrapping_add(1);
                    return Ok(lock.abort_epoch);
                }
            }
            self.credit_notify.notified().await;
        }
    }

    /// 单字发送预占计数（在发送 TX_RAW_WORD 前调用，消除 CMD_ACK 与 STREAM_CREDIT 竞态）
    pub fn reserve_raw_tx(&self) -> u64 {
        let mut lock = self.state.lock().unwrap();
        lock.sent_count = lock.sent_count.wrapping_add(1);
        lock.abort_epoch
    }

    /// 若 TX_RAW_WORD 被固件明确拒绝且期间未发生中止/重同步，安全回滚 1 次计数
    pub fn rollback_raw_tx(&self, epoch: u64) {
        let mut lock = self.state.lock().unwrap();
        if lock.abort_epoch == epoch && lock.sent_count > 0 {
            lock.sent_count = lock.sent_count.wrapping_sub(1);
        }
    }

    pub fn abort(&self) -> u64 {
        let mut lock = self.state.lock().unwrap();
        lock.aborted = true;
        lock.abort_epoch = lock.abort_epoch.wrapping_add(1);
        let epoch = lock.abort_epoch;
        drop(lock);
        self.credit_notify.notify_waiters();
        epoch
    }

    pub fn reset_after_abort(&self, available_slots: u32, new_total_handled: u32) {
        let mut lock = self.state.lock().unwrap();
        lock.sent_count = 0;
        lock.baseline_consumed = new_total_handled;
        lock.reported_consumed = new_total_handled;
        lock.reported_available_slots = available_slots.min(lock.ceiling);
        lock.aborted = false;
        drop(lock);
        self.credit_notify.notify_waiters();
    }

    pub fn snapshot(&self) -> (u32, u32, u32) {
        let lock = self.state.lock().unwrap();
        (
            lock.usable_credit(),
            lock.sent_count,
            lock.reported_consumed,
        )
    }
}

pub struct StreamScheduler {
    channels: [ChannelScheduler; CHANNEL_COUNT],
    seq_counter: AtomicU16,
}

impl Default for StreamScheduler {
    fn default() -> Self {
        Self {
            channels: std::array::from_fn(|_| ChannelScheduler::default()),
            seq_counter: AtomicU16::new(0),
        }
    }
}

impl StreamScheduler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn next_seq(&self) -> u16 {
        self.seq_counter.fetch_add(1, Ordering::Relaxed)
    }

    pub fn channel(&self, ch: u8) -> Option<&ChannelScheduler> {
        self.channels.get(ch as usize)
    }

    pub fn on_credit_frame(&self, ch: u8, available_slots: u32, cumulative_handled: u32) {
        if let Some(c) = self.channel(ch) {
            c.on_credit_update(available_slots, cumulative_handled);
        }
    }

    pub fn abort_channel(&self, ch: u8) -> Option<u64> {
        self.channel(ch).map(|c| c.abort())
    }
}
