//! USB CDC-ACM 全二进制通信服务 (no_std)
//!
//! 实现扁平通道控制、4 帧分块 `pass_mask` 上传、`CyclicTx` 周期配置/热更新与 TX 激活门禁。

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use embassy_futures::select::{Either4, select4};
use embassy_rp::peripherals::USB;
use embassy_rp::usb::Driver;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use embassy_usb::class::cdc_acm::{ControlChanged, Receiver, Sender};

use arinc429_core::baud::ArincSpeed;
use arinc429_core::protocol::{
    ALL_CHANNELS_ID, BINARY_FRAME_LEN, BinaryFrame, CHANNEL_COUNT, ack_status, ctrl_actions,
    find_frame_in_stream, frame_types, opcodes, unpack_12_channels, unpack_channel_nibble,
};

use crate::channel::{
    CREDIT_DIRTY_MASK, CREDIT_SIGNAL, ChannelControlCmd, ChannelDirection, ChannelError,
    DROPPED_RX_FRAMES, GLOBAL_RX_QUEUE, LAST_REPORTED_HANDLED, RX_OVERFLOW_DIRTY_MASK,
    apply_all_channels_batch, apply_channel_config, channel_credit_snapshot, channel_cyclic_count,
    channel_is_high_speed, channel_status_flags_mask, commit_pass_mask, dispatch_ctrl_channels,
    dispatch_single_cmd, non_disabled_channel_mask, pack_runtime_channels, reset_all_pass_masks,
    reset_pass_mask, send_to_channel_tx,
};

/// 向上位机发送控制命令回执与异步事件的专用队列
static USB_CMD_RESP_QUEUE: Channel<CriticalSectionRawMutex, BinaryFrame, 32> = Channel::new();

/// 控制命令异步解耦队列
static USB_CMD_REQ_QUEUE: Channel<CriticalSectionRawMutex, BinaryFrame, 16> = Channel::new();

/// 4 帧分块上传 256-bit `pass_mask` 暂存器（仅由单实例 `cmd_dispatch_task` 持有）
struct PassMaskStager {
    staged_ch: Option<u8>,
    chunk_mask: u8,
    words: [u32; 8],
}

impl PassMaskStager {
    const fn new() -> Self {
        Self {
            staged_ch: None,
            chunk_mask: 0,
            words: [0xFFFF_FFFF; 8],
        }
    }

    fn push_chunk(&mut self, ch: u8, chunk_idx: usize, w0: u32, w1: u32) -> bool {
        if chunk_idx == 0 || self.staged_ch != Some(ch) {
            self.staged_ch = Some(ch);
            self.chunk_mask = 0;
            self.words = [0xFFFF_FFFF; 8];
        }
        self.words[chunk_idx * 2] = w0;
        self.words[chunk_idx * 2 + 1] = w1;
        self.chunk_mask |= 1u8 << chunk_idx;
        if self.chunk_mask == 0b1111 {
            commit_pass_mask(ch, &self.words);
            self.staged_ch = None;
            self.chunk_mask = 0;
            true
        } else {
            false
        }
    }
}

#[embassy_executor::task]
pub(crate) async fn usb_task(
    mut usb_device: embassy_usb::UsbDevice<'static, Driver<'static, USB>>,
) {
    usb_device.run().await;
}

/// 内联节流上报 `STREAM_TX_DATA` 拒收事件（保留队列半数空间给 `CMD_ACK`，200 ms 冷却）
#[inline]
fn try_emit_tx_stream_err(ch: u8, status: u8, seq_num: u16) {
    static LAST_EMIT_MS: AtomicU32 = AtomicU32::new(0);
    static EMIT_INIT: AtomicBool = AtomicBool::new(false);

    if USB_CMD_RESP_QUEUE.len() >= 16 {
        return;
    }
    let now_ms = embassy_time::Instant::now().as_millis() as u32;
    if EMIT_INIT.load(Ordering::Relaxed)
        && now_ms.wrapping_sub(LAST_EMIT_MS.load(Ordering::Relaxed)) < 200
    {
        return;
    }
    let evt = BinaryFrame::new_full(frame_types::ASYNC_EVENT, ch, status, seq_num, 0, 0);
    if USB_CMD_RESP_QUEUE.try_send(evt).is_ok() {
        LAST_EMIT_MS.store(now_ms, Ordering::Relaxed);
        EMIT_INIT.store(true, Ordering::Relaxed);
    }
}

/// 独立的 USB CDC 接收任务
#[embassy_executor::task]
pub(crate) async fn usb_cdc_rx_task(mut receiver: Receiver<'static, Driver<'static, USB>>) {
    #[repr(align(4))]
    struct AlignedRxPacket([u8; 64]);
    #[repr(align(4))]
    struct AlignedStreamBuf([u8; 2048]);

    let mut rx_packet = AlignedRxPacket([0u8; 64]);
    let mut stream_buf = AlignedStreamBuf([0u8; 2048]);
    let mut stream_len = 0usize;

    receiver.wait_connection().await;

    loop {
        match receiver.read_packet(&mut rx_packet.0).await {
            Ok(0) => {}
            Ok(n) => {
                if stream_len + n > stream_buf.0.len() {
                    stream_len = 0;
                }
                stream_buf.0[stream_len..stream_len + n].copy_from_slice(&rx_packet.0[..n]);
                stream_len += n;

                let mut cursor = 0usize;
                while let Some((frame, consumed)) =
                    find_frame_in_stream(&stream_buf.0[cursor..stream_len])
                {
                    if frame.frame_type == frame_types::CMD_REQ {
                        if USB_CMD_REQ_QUEUE.try_send(frame).is_err() {
                            let ack = BinaryFrame::new_cmd_ack(
                                frame.channel,
                                ack_status::ERR_BUFFER_FULL,
                                frame.seq_num,
                                0,
                                0,
                            );
                            let _ = USB_CMD_RESP_QUEUE.try_send(ack);
                        }
                    } else if frame.frame_type == frame_types::STREAM_TX_DATA
                        && let Err(
                            err @ (ChannelError::CyclicModeActive
                            | ChannelError::NotActive
                            | ChannelError::NotTxChannel),
                        ) = send_to_channel_tx(frame.channel, frame.stream_word(), true)
                    {
                        try_emit_tx_stream_err(frame.channel, err.to_ack_status(), frame.seq_num);
                    }
                    cursor += consumed;
                }

                if cursor == stream_len {
                    stream_len = 0;
                } else if cursor > 0 {
                    stream_buf.0.copy_within(cursor..stream_len, 0);
                    stream_len -= cursor;
                }

                if stream_len > BINARY_FRAME_LEN * 2 {
                    let keep = BINARY_FRAME_LEN - 1;
                    let start = stream_len - keep;
                    stream_buf.0.copy_within(start..stream_len, 0);
                    stream_len = keep;
                }
            }
            Err(_) => {
                stream_len = 0;
                receiver.wait_connection().await;
            }
        }
    }
}

/// 独立的控制命令异步派发任务
#[embassy_executor::task]
pub(crate) async fn cmd_dispatch_task() {
    let mut pass_stager = PassMaskStager::new();
    loop {
        let frame = USB_CMD_REQ_QUEUE.receive().await;
        execute_binary_command(frame, &mut pass_stager).await;
    }
}

async fn broadcast_initial_credits(sender: &mut Sender<'static, Driver<'static, USB>>) {
    let mut buf = [0u8; 192];
    let mut offset = 0;
    for ch in 0..CHANNEL_COUNT as u8 {
        let (_, free_slots, total_handled) = channel_credit_snapshot(ch);
        let frame = BinaryFrame::new_stream_credit(ch, 0, free_slots, total_handled);
        frame.encode_to_slice(&mut buf[offset..offset + BINARY_FRAME_LEN]);
        offset += BINARY_FRAME_LEN;
    }
    if offset > 0 {
        let _ = cdc_sender_write_all(sender, &buf[..offset]).await;
    }
}

async fn flush_dirty_credits(sender: &mut Sender<'static, Driver<'static, USB>>) {
    if !sender.dtr() {
        CREDIT_DIRTY_MASK.store(0, Ordering::Release);
        return;
    }
    let mask = CREDIT_DIRTY_MASK.swap(0, Ordering::AcqRel);
    if mask == 0 {
        return;
    }
    let mut buf = [0u8; 192];
    let mut offset = 0usize;
    let mut chunk_channels = [0u8; CHANNEL_COUNT];
    let mut chunk_handled = [0u32; CHANNEL_COUNT];
    let mut chunk_len = 0usize;

    for ch in 0..CHANNEL_COUNT as u8 {
        if (mask & (1 << ch)) != 0 {
            let (_, free_slots, total_handled) = channel_credit_snapshot(ch);
            let frame = BinaryFrame::new_stream_credit(ch, 0, free_slots, total_handled);
            frame.encode_to_slice(&mut buf[offset..offset + BINARY_FRAME_LEN]);
            chunk_channels[chunk_len] = ch;
            chunk_handled[chunk_len] = total_handled;
            chunk_len += 1;
            offset += BINARY_FRAME_LEN;
        }
    }
    if offset > 0 {
        if cdc_sender_write_all(sender, &buf[..offset]).await.is_ok() {
            for (&c, &handled) in chunk_channels[..chunk_len]
                .iter()
                .zip(&chunk_handled[..chunk_len])
            {
                LAST_REPORTED_HANDLED[c as usize].store(handled, Ordering::Relaxed);
            }
        } else {
            CREDIT_DIRTY_MASK.fetch_or(mask, Ordering::Release);
        }
    }
}

/// 独立节流上报 RX 共享队列满溢事件（最小冷却 200 ms，避免持续满溢淹没上行通道）
async fn flush_rx_overflows(sender: &mut Sender<'static, Driver<'static, USB>>) {
    static LAST_OVERFLOW_FLUSH_MS: AtomicU32 = AtomicU32::new(0);
    static OVERFLOW_FLUSH_INITIALIZED: AtomicBool = AtomicBool::new(false);

    if !sender.dtr() {
        RX_OVERFLOW_DIRTY_MASK.store(0, Ordering::Release);
        return;
    }
    if RX_OVERFLOW_DIRTY_MASK.load(Ordering::Acquire) == 0 {
        return;
    }

    let now_ms = embassy_time::Instant::now().as_millis() as u32;
    if OVERFLOW_FLUSH_INITIALIZED.load(Ordering::Relaxed)
        && now_ms.wrapping_sub(LAST_OVERFLOW_FLUSH_MS.load(Ordering::Relaxed)) < 200
    {
        return;
    }

    let mask = RX_OVERFLOW_DIRTY_MASK.swap(0, Ordering::AcqRel);
    if mask == 0 {
        return;
    }

    let mut buf = [0u8; 192];
    let mut offset = 0usize;
    for ch in 0..CHANNEL_COUNT as u8 {
        if (mask & (1 << ch)) != 0 {
            let total_dropped = DROPPED_RX_FRAMES[ch as usize].load(Ordering::Relaxed);
            let evt = BinaryFrame::new_full(
                frame_types::ASYNC_EVENT,
                ch,
                ack_status::ERR_BUFFER_FULL,
                0,
                total_dropped,
                0,
            );
            evt.encode_to_slice(&mut buf[offset..offset + BINARY_FRAME_LEN]);
            offset += BINARY_FRAME_LEN;
        }
    }

    if offset > 0 {
        if cdc_sender_write_all(sender, &buf[..offset]).await.is_ok() {
            LAST_OVERFLOW_FLUSH_MS.store(now_ms, Ordering::Relaxed);
            OVERFLOW_FLUSH_INITIALIZED.store(true, Ordering::Relaxed);
        } else {
            RX_OVERFLOW_DIRTY_MASK.fetch_or(mask, Ordering::Release);
        }
    }
}

/// 独立的 USB CDC 发送任务
#[embassy_executor::task]
pub(crate) async fn usb_cdc_tx_task(
    mut sender: Sender<'static, Driver<'static, USB>>,
    control: ControlChanged<'static>,
) {
    #[repr(align(4))]
    struct AlignedBatchBuffer([u8; 1024]);

    let mut bin_batch_buf = AlignedBatchBuffer([0u8; 1024]);

    sender.wait_connection().await;
    let mut last_dtr = false;

    loop {
        let dtr = sender.dtr();
        if dtr && !last_dtr {
            broadcast_initial_credits(&mut sender).await;
        }
        last_dtr = dtr;

        flush_dirty_credits(&mut sender).await;
        flush_rx_overflows(&mut sender).await;

        match select4(
            USB_CMD_RESP_QUEUE.receive(),
            CREDIT_SIGNAL.wait(),
            control.control_changed(),
            GLOBAL_RX_QUEUE.receive(),
        )
        .await
        {
            Either4::First(ack_frame) => {
                let mut single_buf = [0u8; BINARY_FRAME_LEN];
                ack_frame.encode_to_slice(&mut single_buf);
                if cdc_sender_write_all(&mut sender, &single_buf)
                    .await
                    .is_err()
                {
                    sender.wait_connection().await;
                    last_dtr = false;
                }
            }
            Either4::Second(()) => {
                flush_dirty_credits(&mut sender).await;
                flush_rx_overflows(&mut sender).await;
            }
            Either4::Third(()) => {}
            Either4::Fourth(first_frame) => {
                if !sender.dtr() {
                    continue;
                }

                let mut offset = 0;
                let bin = first_frame.to_binary_frame();
                bin.encode_to_slice(&mut bin_batch_buf.0[offset..offset + BINARY_FRAME_LEN]);
                offset += BINARY_FRAME_LEN;

                while offset + BINARY_FRAME_LEN <= bin_batch_buf.0.len() {
                    if let Ok(next_frame) = GLOBAL_RX_QUEUE.try_receive() {
                        let next_bin = next_frame.to_binary_frame();
                        next_bin.encode_to_slice(
                            &mut bin_batch_buf.0[offset..offset + BINARY_FRAME_LEN],
                        );
                        offset += BINARY_FRAME_LEN;
                    } else {
                        break;
                    }
                }

                if cdc_sender_write_all(&mut sender, &bin_batch_buf.0[..offset])
                    .await
                    .is_err()
                {
                    sender.wait_connection().await;
                    last_dtr = false;
                }
            }
        }
    }
}

async fn cdc_sender_write_all(
    sender: &mut Sender<'static, Driver<'static, USB>>,
    data: &[u8],
) -> Result<(), embassy_usb::driver::EndpointError> {
    if data.is_empty() {
        return Ok(());
    }
    for chunk in data.chunks(64) {
        if embassy_time::with_timeout(
            embassy_time::Duration::from_millis(300),
            sender.write_packet(chunk),
        )
        .await
        .is_err()
        {
            return Err(embassy_usb::driver::EndpointError::BufferOverflow);
        }
    }
    Ok(())
}

#[inline]
fn send_ack(channel: u8, status: u8, seq_num: u16, p0: u32, p1: u32) {
    let ack = BinaryFrame::new_cmd_ack(channel, status, seq_num, p0, p1);
    let _ = USB_CMD_RESP_QUEUE.try_send(ack);
}

/// 二进制命令执行调度器
async fn execute_binary_command(req: BinaryFrame, pass_stager: &mut PassMaskStager) {
    let opcode = req.opcode();
    match opcode {
        opcodes::PING => {
            send_ack(req.channel, ack_status::OK, req.seq_num, req.payload_0, 0);
        }
        opcodes::SET_CHANNEL_CFG => {
            let ch = req.channel;
            if (ch as usize) >= CHANNEL_COUNT {
                send_ack(ch, ack_status::ERR_INVALID_PARAM, req.seq_num, 0, 0);
                return;
            }
            let (enable, is_rx, high_speed, _) =
                unpack_channel_nibble((req.payload_0 & 0x0F) as u8);
            let dir = if !enable {
                ChannelDirection::Disabled
            } else if is_rx {
                ChannelDirection::Rx
            } else {
                ChannelDirection::Tx
            };
            let auto_run = enable && ((req.payload_1 & 0x01) != 0);
            if apply_channel_config(ch, dir, high_speed, auto_run).await {
                send_ack(
                    ch,
                    ack_status::OK,
                    req.seq_num,
                    req.payload_0,
                    req.payload_1,
                );
            } else {
                send_ack(ch, ack_status::ERR_MODE_CONFLICT, req.seq_num, 0, 0);
            }
        }
        opcodes::RESET_PASS_MASK => {
            let ch = req.channel;
            if ch == ALL_CHANNELS_ID {
                reset_all_pass_masks();
                send_ack(ch, ack_status::OK, req.seq_num, 0, 0);
            } else if (ch as usize) < CHANNEL_COUNT {
                reset_pass_mask(ch);
                send_ack(ch, ack_status::OK, req.seq_num, 0, 0);
            } else {
                send_ack(ch, ack_status::ERR_INVALID_PARAM, req.seq_num, 0, 0);
            }
        }
        opcodes::SET_PASS_MASK_0..=opcodes::SET_PASS_MASK_3 => {
            let ch = req.channel;
            if (ch as usize) >= CHANNEL_COUNT {
                send_ack(ch, ack_status::ERR_INVALID_PARAM, req.seq_num, 0, 0);
                return;
            }
            let chunk_idx = (opcode & 0x03) as usize;
            let committed = pass_stager.push_chunk(ch, chunk_idx, req.payload_0, req.payload_1);
            send_ack(
                ch,
                ack_status::OK,
                req.seq_num,
                if committed { 1 } else { 0 },
                0,
            );
        }
        opcodes::TX_RAW_WORD => {
            let ch = req.channel;
            match send_to_channel_tx(ch, req.payload_0, false) {
                Ok(()) => send_ack(ch, ack_status::OK, req.seq_num, req.payload_0, 0),
                Err(err) => send_ack(ch, err.to_ack_status(), req.seq_num, 0, 0),
            }
        }
        opcodes::CTRL_CHANNELS => {
            let raw_mask = req.payload_0;
            let action = req.payload_1;
            if raw_mask == 0 || (raw_mask & !0x0FFF) != 0 || action > ctrl_actions::RESET {
                send_ack(0, ack_status::ERR_INVALID_PARAM, req.seq_num, 0, 0);
                return;
            }
            let mask = raw_mask as u16;
            if action == ctrl_actions::RUN && (mask & !non_disabled_channel_mask()) != 0 {
                send_ack(0, ack_status::ERR_MODE_CONFLICT, req.seq_num, 0, 0);
                return;
            }
            if dispatch_ctrl_channels(mask, action).await {
                send_ack(0, ack_status::OK, req.seq_num, raw_mask, action);
            } else {
                send_ack(0, ack_status::ERR_MODE_CONFLICT, req.seq_num, 0, 0);
            }
        }
        opcodes::SYNC_CREDITS => {
            let ch = req.channel;
            if (ch as usize) < CHANNEL_COUNT {
                let (ceiling, free_slots, total_handled) = channel_credit_snapshot(ch);
                let p0 = (ceiling & 0xFFFF) | ((free_slots & 0xFFFF) << 16);
                send_ack(ch, ack_status::OK, req.seq_num, p0, total_handled);
            } else {
                send_ack(ch, ack_status::ERR_INVALID_PARAM, req.seq_num, 0, 0);
            }
        }
        opcodes::CFGBATCH => {
            let channels = unpack_12_channels(req.payload_0, req.payload_1);
            if apply_all_channels_batch(&channels).await {
                send_ack(0, ack_status::OK, req.seq_num, req.payload_0, req.payload_1);
            } else {
                send_ack(0, ack_status::ERR_MODE_CONFLICT, req.seq_num, 0, 0);
            }
        }
        opcodes::QUERY_STATUS => {
            let (p0, mut p1) = pack_runtime_channels();
            p1 |= (channel_status_flags_mask() as u32) << 16;
            send_ack(0, ack_status::OK, req.seq_num, p0, p1);
        }
        opcodes::ADD_CYCLIC_TX => {
            let ch = req.channel;
            if (ch as usize) >= CHANNEL_COUNT {
                send_ack(ch, ack_status::ERR_INVALID_PARAM, req.seq_num, 0, 0);
                return;
            }
            match dispatch_single_cmd(
                ch,
                ChannelControlCmd::AddCyclicTx {
                    period_us: req.payload_0,
                    raw_word: req.payload_1,
                },
            )
            .await
            {
                Some(res) => send_ack(ch, res.status, req.seq_num, res.p0, res.p1),
                None => send_ack(ch, ack_status::ERR_MODE_CONFLICT, req.seq_num, 0, 0),
            }
        }
        opcodes::UPDATE_CYCLIC_TX => {
            let ch = req.channel;
            if (ch as usize) >= CHANNEL_COUNT || req.payload_0 > u8::MAX as u32 {
                send_ack(ch, ack_status::ERR_INVALID_PARAM, req.seq_num, 0, 0);
                return;
            }
            match dispatch_single_cmd(
                ch,
                ChannelControlCmd::UpdateCyclicWord {
                    slot_idx: req.payload_0 as u8,
                    raw_word: req.payload_1,
                },
            )
            .await
            {
                Some(res) => send_ack(ch, res.status, req.seq_num, res.p0, res.p1),
                None => send_ack(ch, ack_status::ERR_MODE_CONFLICT, req.seq_num, 0, 0),
            }
        }
        opcodes::QUERY_CYCLIC_STATUS => {
            let ch = req.channel;
            if (ch as usize) < CHANNEL_COUNT {
                let speed = ArincSpeed::from_high_speed(channel_is_high_speed(ch));
                send_ack(
                    ch,
                    ack_status::OK,
                    req.seq_num,
                    channel_cyclic_count(ch) as u32,
                    speed.word_time_us(),
                );
            } else {
                send_ack(ch, ack_status::ERR_INVALID_PARAM, req.seq_num, 0, 0);
            }
        }
        opcodes::ABORT_TX => {
            let ch = req.channel;
            if (ch as usize) < CHANNEL_COUNT {
                match dispatch_single_cmd(ch, ChannelControlCmd::PurgeTx).await {
                    Some(res) if res.status == ack_status::OK => {
                        send_ack(ch, ack_status::OK, req.seq_num, res.p0, res.p1);
                    }
                    Some(res) => {
                        send_ack(ch, res.status, req.seq_num, 0, 0);
                    }
                    None => {
                        send_ack(ch, ack_status::ERR_MODE_CONFLICT, req.seq_num, 0, 0);
                    }
                }
            } else {
                send_ack(ch, ack_status::ERR_INVALID_PARAM, req.seq_num, 0, 0);
            }
        }
        opcodes::REBOOT_TO_BOOTSEL => {
            send_ack(0, ack_status::OK, req.seq_num, 0, 0);
            embassy_time::Timer::after_millis(100).await;
            embassy_rp::rom_data::reset_to_usb_boot(0, 0);
        }
        _ => {
            send_ack(req.channel, ack_status::ERR_UNKNOWN_CMD, req.seq_num, 0, 0);
        }
    }
}
