//! 12 通道通用软件定义设备驱动 (Universal Software-Defined Channel Device)
//!
//! 维护单通道三态门控 (`Disabled` / `Paused` / `Active`)、PIO/GPIO 静默排空与 O(1) 位图过滤热路径。

use core::sync::atomic::Ordering;
use core::task::Poll;
use embassy_futures::select::{Either, select};
use embassy_rp::Peri;
use embassy_rp::clocks::clk_sys_freq;
use embassy_rp::gpio::Pull;
use embassy_rp::interrupt::typelevel as irq_typelevel;
use embassy_rp::pac;
use embassy_rp::pio::{
    Common, Direction, FifoJoin, Instance, LoadedProgram, Pin, PioPin, ShiftConfig, ShiftDirection,
    StateMachine, StateMachineRx, StateMachineTx,
};
use embassy_sync::waitqueue::AtomicWaker;
use embassy_time::{Duration, Instant, Timer};

use arinc429_core::baud::{ArincSpeed, CYCLIC_MAX_UTIL_PPM};
use arinc429_core::protocol::{MAX_CYCLIC_PER_CH, ack_status};
use arinc429_core::word::ArincWord;

use crate::channel::{
    CHANNEL_CTRL_QUEUES, CHANNEL_TX_QUEUES, CREDIT_SIGNAL, CTRL_DONE_SIGNALS,
    CUMULATIVE_CONSUMED_COUNTER, ChannelControlCmd, ChannelDirection, CtrlResult, CyclicEntry,
    CyclicTable, DROPPED_TX_WORDS, GLOBAL_RX_QUEUE, InboundArincFrame, channel_total_handled,
    check_and_mark_credit_dirty, pass_mask_matches, record_rx_drop, reset_pass_mask,
    set_channel_config, set_channel_cyclic_count,
};
use crate::driver::calculate_pio_clkdiv;

/// 规避 `embassy-rp 0.10.0` 中 `SealedInstance::wakers()` 使用默认 trait 方法共享同一全局静态
/// `WAKERS` 导致的 PIO0/PIO1/PIO2 同索引状态机唤醒覆盖缺陷：为 3 块 PIO 分别独立维护 8 槽 Waker 并绑定至 `irqs(1)`。
static PIO_WAKERS: [[AtomicWaker; 8]; 3] = [const { [const { AtomicWaker::new() }; 8] }; 3];

#[inline(always)]
fn pio_pac(pio_idx: u8) -> &'static pac::pio::Pio {
    match pio_idx {
        0 => &pac::PIO0,
        1 => &pac::PIO1,
        _ => &pac::PIO2,
    }
}

struct PioIrqGuard {
    pio: &'static pac::pio::Pio,
    mask: u32,
}

impl Drop for PioIrqGuard {
    fn drop(&mut self) {
        cortex_m::interrupt::free(|_| {
            self.pio.irqs(1).inte().modify(|m| m.0 &= !self.mask);
        });
    }
}

async fn wait_push_isolated<PIO: Instance, const SM: usize>(
    sm_tx: &mut StateMachineTx<'_, PIO, SM>,
    pio_idx: u8,
    value: u32,
) {
    let pio = pio_pac(pio_idx);
    let mask = (1u32 << 4) << SM;
    let _guard = PioIrqGuard { pio, mask };
    core::future::poll_fn(|cx| {
        if sm_tx.try_push(value) {
            Poll::Ready(())
        } else {
            PIO_WAKERS[pio_idx as usize][4 + SM].register(cx.waker());
            cortex_m::interrupt::free(|_| {
                pio.irqs(1).inte().modify(|m| m.0 |= mask);
            });
            if sm_tx.try_push(value) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        }
    })
    .await;
}

async fn wait_pull_isolated<PIO: Instance, const SM: usize>(
    sm_rx: &mut StateMachineRx<'_, PIO, SM>,
    pio_idx: u8,
) -> u32 {
    let pio = pio_pac(pio_idx);
    let mask = 1u32 << SM;
    let _guard = PioIrqGuard { pio, mask };
    core::future::poll_fn(|cx| {
        if let Some(v) = sm_rx.try_pull() {
            Poll::Ready(v)
        } else {
            PIO_WAKERS[pio_idx as usize][SM].register(cx.waker());
            cortex_m::interrupt::free(|_| {
                pio.irqs(1).inte().modify(|m| m.0 |= mask);
            });
            if let Some(v) = sm_rx.try_pull() {
                Poll::Ready(v)
            } else {
                Poll::Pending
            }
        }
    })
    .await
}

/// 每块 PIO 独立的 `IRQ_1` 中断处理器，彻底隔离 PIO0 / PIO1 / PIO2 FIFO 唤醒。
pub(crate) struct PioIrq1Handler<const PIO_IDX: usize>;

#[inline(always)]
unsafe fn dispatch_pio_irq1(pio_idx: usize) {
    let pio = pio_pac(pio_idx as u8);
    let ints = pio.irqs(1).ints().read().0 & 0xFF;
    if ints != 0 {
        for (bit, waker) in PIO_WAKERS[pio_idx].iter().enumerate() {
            if (ints & (1 << bit)) != 0 {
                waker.wake();
            }
        }
        pio.irqs(1).inte().modify(|m| m.0 &= !ints);
    }
}

impl irq_typelevel::Handler<irq_typelevel::PIO0_IRQ_1> for PioIrq1Handler<0> {
    unsafe fn on_interrupt() {
        unsafe { dispatch_pio_irq1(0) };
    }
}

impl irq_typelevel::Handler<irq_typelevel::PIO1_IRQ_1> for PioIrq1Handler<1> {
    unsafe fn on_interrupt() {
        unsafe { dispatch_pio_irq1(1) };
    }
}

impl irq_typelevel::Handler<irq_typelevel::PIO2_IRQ_1> for PioIrq1Handler<2> {
    unsafe fn on_interrupt() {
        unsafe { dispatch_pio_irq1(2) };
    }
}

pub(crate) struct ChannelDevice<'d, T: Instance, const SM: usize> {
    channel_id: u8,
    sm: StateMachine<'d, T, SM>,
    pin_a: Pin<'d, T>,
    pin_b: Pin<'d, T>,
    tx_prog: &'d LoadedProgram<'d, T>,
    rx_prog: &'d LoadedProgram<'d, T>,
    direction: ChannelDirection,
    speed: ArincSpeed,
    active: bool,
    cyclic: &'static mut CyclicTable,
    cyclic_len: usize,
    cyclic_util_ppm: u64,
    next_wire_free_ticks: u64,
}

impl<'d, T: Instance, const SM: usize> ChannelDevice<'d, T, SM> {
    /// 构造通道硬件设备并初始化为静默状态
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        channel_id: u8,
        common: &mut Common<'d, T>,
        sm: StateMachine<'d, T, SM>,
        pin_a: Peri<'d, impl PioPin>,
        pin_b: Peri<'d, impl PioPin>,
        tx_prog: &'d LoadedProgram<'d, T>,
        rx_prog: &'d LoadedProgram<'d, T>,
        initial_dir: ChannelDirection,
        initial_speed: ArincSpeed,
        cyclic: &'static mut CyclicTable,
    ) -> Self {
        let pin_a = common.make_pio_pin(pin_a);
        let pin_b = common.make_pio_pin(pin_b);

        let mut dev = Self {
            channel_id,
            sm,
            pin_a,
            pin_b,
            tx_prog,
            rx_prog,
            direction: ChannelDirection::Disabled,
            speed: initial_speed,
            active: false,
            cyclic,
            cyclic_len: 0,
            cyclic_util_ppm: 0,
            next_wire_free_ticks: 0,
        };

        let _ = dev.reconfigure(initial_dir, initial_speed, false);
        dev
    }

    fn drain_tx_queue(ch: usize) -> u32 {
        let mut drained = 0u32;
        while CHANNEL_TX_QUEUES[ch].try_receive().is_ok() {
            drained += 1;
        }
        if drained > 0 {
            DROPPED_TX_WORDS[ch].fetch_add(drained, Ordering::Relaxed);
        }
        drained
    }

    /// 停用状态机、将物理引脚设为高阻弱下拉、清空硬件 FIFO 与软件发送队列并同步流控水位
    fn halt_and_purge(&mut self) -> (u32, u32) {
        self.sm.set_enable(false);
        self.sm.clear_fifos();
        self.sm.restart();
        self.active = false;

        self.pin_a.set_pull(Pull::Down);
        self.pin_b.set_pull(Pull::Down);
        self.sm
            .set_pin_dirs(Direction::In, &[&self.pin_a, &self.pin_b]);

        let drained = Self::drain_tx_queue(self.channel_id as usize);
        check_and_mark_credit_dirty(self.channel_id);
        (drained, channel_total_handled(self.channel_id))
    }

    #[inline]
    fn clear_cyclic_table(&mut self) {
        self.cyclic_len = 0;
        self.cyclic_util_ppm = 0;
        self.next_wire_free_ticks = 0;
        set_channel_cyclic_count(self.channel_id, 0);
    }

    #[inline]
    fn sync_runtime_config(&self) {
        set_channel_config(
            self.channel_id,
            self.direction,
            self.speed == ArincSpeed::High100k,
            self.active,
        );
    }

    #[inline]
    fn enable_sm_hardware(&mut self) {
        if self.direction == ChannelDirection::Tx {
            self.pin_a.set_pull(Pull::None);
            self.pin_b.set_pull(Pull::None);
            self.sm
                .set_pin_dirs(Direction::Out, &[&self.pin_a, &self.pin_b]);
        }
        self.sm.restart();
        self.sm.set_enable(true);
        self.active = true;
    }

    /// 配置通道方向与速率，清空周期表并按 `auto_run` 决定进入 `Paused` 或 `Active`
    fn reconfigure(
        &mut self,
        dir: ChannelDirection,
        speed: ArincSpeed,
        auto_run: bool,
    ) -> (u32, u32) {
        let stats = self.halt_and_purge();
        self.clear_cyclic_table();
        if dir != ChannelDirection::Rx {
            reset_pass_mask(self.channel_id);
        }
        self.direction = dir;
        self.speed = speed;

        let sys_clk = clk_sys_freq();
        let clkdiv = calculate_pio_clkdiv(sys_clk, speed);

        match dir {
            ChannelDirection::Tx => {
                let mut cfg = embassy_rp::pio::Config::default();
                cfg.use_program(self.tx_prog, &[]);
                cfg.set_set_pins(&[&self.pin_a, &self.pin_b]);
                cfg.set_out_pins(&[&self.pin_a, &self.pin_b]);
                cfg.shift_out = ShiftConfig {
                    auto_fill: false,
                    direction: ShiftDirection::Right,
                    threshold: 32,
                };
                cfg.clock_divider = clkdiv;
                cfg.fifo_join = FifoJoin::TxOnly;
                self.sm.set_config(&cfg);

                if auto_run {
                    self.enable_sm_hardware();
                }
            }
            ChannelDirection::Rx => {
                let mut cfg = embassy_rp::pio::Config::default();
                cfg.use_program(self.rx_prog, &[]);
                cfg.set_in_pins(&[&self.pin_a, &self.pin_b]);
                cfg.shift_in = ShiftConfig {
                    auto_fill: true,
                    direction: ShiftDirection::Right,
                    threshold: 32,
                };
                cfg.shift_out = ShiftConfig {
                    auto_fill: false,
                    direction: ShiftDirection::Right,
                    threshold: 32,
                };
                cfg.clock_divider = clkdiv;
                cfg.fifo_join = FifoJoin::RxOnly;
                self.sm.set_config(&cfg);

                if auto_run {
                    self.enable_sm_hardware();
                }
            }
            ChannelDirection::Disabled => {
                let mut cfg = embassy_rp::pio::Config::default();
                cfg.fifo_join = FifoJoin::Duplex;
                self.sm.set_config(&cfg);
                self.active = false;
            }
        }
        self.sync_runtime_config();
        stats
    }

    /// 激活通道运行（已 `Active` 则幂等不打断且不重置周期相位；`Disabled` 保持不变）
    fn start_channel(&mut self) {
        if self.active || self.direction == ChannelDirection::Disabled {
            return;
        }
        if self.direction == ChannelDirection::Tx && self.cyclic_len > 0 {
            let start_now = Instant::now().as_ticks();
            self.cyclic
                .init_schedule(self.cyclic_len, start_now, self.speed.word_time_us() as u64);
            self.next_wire_free_ticks = start_now;
        }
        self.enable_sm_hardware();
        self.sync_runtime_config();
    }

    /// 暂停通道并立即排空普通发送队列（保留已加载周期表；已 `Paused` / `Disabled` 则幂等）
    fn stop_channel(&mut self) -> (u32, u32) {
        if !self.active {
            return (0, channel_total_handled(self.channel_id));
        }
        let stats = self.halt_and_purge();
        self.sync_runtime_config();
        stats
    }

    /// 清空通道配置、周期表与发送队列并恢复 `Disabled` + 全放行掩码
    fn reset_channel(&mut self) -> (u32, u32) {
        self.reconfigure(ChannelDirection::Disabled, ArincSpeed::High100k, false)
    }

    /// 处理单条控制命令并触发完成屏障信号
    fn handle_cmd(&mut self, cmd: ChannelControlCmd) {
        let ch = self.channel_id as usize;
        let done_payload = match cmd {
            ChannelControlCmd::Configure {
                direction,
                high_speed,
                auto_run,
            } => {
                self.reconfigure(direction, ArincSpeed::from_high_speed(high_speed), auto_run);
                CtrlResult::ok(0, channel_total_handled(self.channel_id))
            }
            ChannelControlCmd::Run => {
                self.start_channel();
                CtrlResult::ok(0, channel_total_handled(self.channel_id))
            }
            ChannelControlCmd::Stop => {
                let (drained, handled) = self.stop_channel();
                CtrlResult::ok(drained, handled)
            }
            ChannelControlCmd::Reset => {
                let (drained, handled) = self.reset_channel();
                CtrlResult::ok(drained, handled)
            }
            ChannelControlCmd::PurgeTx => {
                if self.cyclic_len > 0 {
                    CtrlResult::err(ack_status::ERR_CYCLIC_MODE)
                } else {
                    // 保留物理运行态但清空软件发送队列与硬件 FIFO（用于 ABORT_TX 中止发流）
                    let drained = Self::drain_tx_queue(ch);
                    self.sm.clear_fifos();
                    check_and_mark_credit_dirty(self.channel_id);
                    CREDIT_SIGNAL.signal(());
                    CtrlResult::ok(drained, channel_total_handled(self.channel_id))
                }
            }
            ChannelControlCmd::AddCyclicTx {
                period_us,
                raw_word,
            } => {
                if self.active || self.direction != ChannelDirection::Tx {
                    CtrlResult::err(ack_status::ERR_MODE_CONFLICT)
                } else if self.cyclic_len >= MAX_CYCLIC_PER_CH {
                    CtrlResult::err(ack_status::ERR_BUFFER_FULL)
                } else if period_us < self.speed.word_time_us() {
                    CtrlResult::err(ack_status::ERR_INVALID_PARAM)
                } else {
                    let entry_ppm = self.speed.cyclic_entry_util_ppm(period_us);
                    let next_util = self.cyclic_util_ppm.saturating_add(entry_ppm);
                    if next_util > CYCLIC_MAX_UTIL_PPM {
                        CtrlResult::err(ack_status::ERR_INVALID_PARAM)
                    } else {
                        let slot = self.cyclic_len;
                        self.cyclic.entries[slot] = CyclicEntry {
                            raw_word,
                            period_us,
                            next_due_ticks: 0,
                        };
                        self.cyclic_len += 1;
                        self.cyclic_util_ppm = next_util;
                        set_channel_cyclic_count(self.channel_id, self.cyclic_len as u8);
                        CtrlResult::ok(slot as u32, self.cyclic_len as u32)
                    }
                }
            }
            ChannelControlCmd::UpdateCyclicWord { slot_idx, raw_word } => {
                if self.direction != ChannelDirection::Tx {
                    CtrlResult::err(ack_status::ERR_MODE_CONFLICT)
                } else if self.cyclic_len == 0 {
                    CtrlResult::err(ack_status::ERR_CYCLIC_MODE)
                } else if (slot_idx as usize) >= self.cyclic_len {
                    CtrlResult::err(ack_status::ERR_INVALID_PARAM)
                } else {
                    let idx = slot_idx as usize;
                    let old_word = self.cyclic.entries[idx].raw_word;
                    self.cyclic.entries[idx].raw_word = raw_word;
                    CtrlResult::ok(slot_idx as u32, old_word)
                }
            }
        };
        CTRL_DONE_SIGNALS[ch].signal(done_payload);
    }

    /// 通道异步主循环：仅在 `Active` 状态执行 TX (`CyclicTx`/`FreeTx`) 或 RX 数据路径
    pub(crate) async fn run(&mut self) -> ! {
        let ch = self.channel_id as usize;

        loop {
            while let Ok(cmd) = CHANNEL_CTRL_QUEUES[ch].try_receive() {
                self.handle_cmd(cmd);
            }

            if !self.active || self.direction == ChannelDirection::Disabled {
                let cmd = CHANNEL_CTRL_QUEUES[ch].receive().await;
                self.handle_cmd(cmd);
            } else if self.direction == ChannelDirection::Tx && self.cyclic_len > 0 {
                let pio_idx = self.channel_id / 4;
                let now = Instant::now().as_ticks();

                // 合并物理线空闲门控与最小堆堆顶到期等待，单轮 `select` 消除冗余状态机臂
                let best_idx = self.cyclic.heap[0] as usize;
                let wait_until = self
                    .next_wire_free_ticks
                    .max(self.cyclic.entries[best_idx].next_due_ticks);
                if wait_until > now {
                    match select(
                        Timer::at(Instant::from_ticks(wait_until)),
                        CHANNEL_CTRL_QUEUES[ch].receive(),
                    )
                    .await
                    {
                        Either::First(()) => {}
                        Either::Second(cmd) => {
                            self.handle_cmd(cmd);
                        }
                    }
                    continue;
                }

                // 推送 PIO、更新物理线窗与 O(log N) 堆下沉 (严禁修改 FreeTx 流控计数器)
                let raw_word = self.cyclic.entries[best_idx].raw_word;
                match select(
                    wait_push_isolated(self.sm.tx(), pio_idx, raw_word),
                    CHANNEL_CTRL_QUEUES[ch].receive(),
                )
                .await
                {
                    Either::First(()) => {
                        let push_now = Instant::now().as_ticks();
                        let word_ticks =
                            Duration::from_micros(self.speed.word_time_us() as u64).as_ticks();
                        self.next_wire_free_ticks = push_now + word_ticks;

                        let period_ticks =
                            Duration::from_micros(self.cyclic.entries[best_idx].period_us as u64)
                                .as_ticks();
                        let mut next = self.cyclic.entries[best_idx].next_due_ticks + period_ticks;
                        if next <= push_now {
                            next = push_now + period_ticks;
                        }
                        self.cyclic.entries[best_idx].next_due_ticks = next;
                        self.cyclic.sift_down(self.cyclic_len, 0);
                    }
                    Either::Second(cmd) => {
                        self.handle_cmd(cmd);
                    }
                }
            } else if self.direction == ChannelDirection::Tx {
                let pio_idx = self.channel_id / 4;
                match select(
                    CHANNEL_TX_QUEUES[ch].receive(),
                    CHANNEL_CTRL_QUEUES[ch].receive(),
                )
                .await
                {
                    Either::First(raw_word) => {
                        wait_push_isolated(self.sm.tx(), pio_idx, raw_word).await;
                        CUMULATIVE_CONSUMED_COUNTER[ch].fetch_add(1, Ordering::Relaxed);
                        check_and_mark_credit_dirty(self.channel_id);
                    }
                    Either::Second(cmd) => {
                        self.handle_cmd(cmd);
                    }
                }
            } else {
                let pio_idx = self.channel_id / 4;
                match select(
                    wait_pull_isolated(self.sm.rx(), pio_idx),
                    CHANNEL_CTRL_QUEUES[ch].receive(),
                )
                .await
                {
                    Either::First(raw) => {
                        // ARINC 429 物理线 LSB 先入低字节，必须位翻转为八进制工程 Label 索引 PASS_MASKS
                        let label = ((raw & 0xFF) as u8).reverse_bits() as usize;
                        if pass_mask_matches(self.channel_id, label) {
                            let word = ArincWord::from_raw(raw);
                            let parity_ok = word.is_parity_valid();
                            let now_us = Instant::now().as_micros() as u32;
                            let frame = InboundArincFrame {
                                channel_id: self.channel_id,
                                timestamp_us: now_us,
                                word,
                                parity_ok,
                                high_speed: self.speed == ArincSpeed::High100k,
                            };
                            if GLOBAL_RX_QUEUE.try_send(frame).is_err() {
                                record_rx_drop(self.channel_id);
                            }
                        }
                    }
                    Either::Second(cmd) => {
                        self.handle_cmd(cmd);
                    }
                }
            }
        }
    }
}
