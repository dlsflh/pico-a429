use crate::profile::{ChannelDirectionCfg, ParsedProfile};
#[cfg(feature = "mcp")]
use crate::telemetry::{CurrentValueTable, TelemetryRingBuffers};
use crate::transport::scheduler::StreamScheduler;
use anyhow::{Context, Result, anyhow};
use arinc429_core::baud::ArincSpeed;
use arinc429_core::protocol::{
    ALL_CHANNELS_ID, BINARY_FRAME_LEN, BinaryFrame, CHANNEL_COUNT, ack_status, ctrl_actions,
    find_frame_in_stream, frame_types, opcodes, pack_12_channels, pack_channel_nibble,
    unpack_12_channels,
};
use arinc429_core::word::ArincWord;
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use tokio::sync::{broadcast, oneshot};
use tracing::{error, info, warn};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ChannelState {
    Disabled,
    Paused,
    Active,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ChannelStatusInfo {
    pub(crate) state: ChannelState,
    pub(crate) direction: ChannelDirectionCfg,
    pub(crate) high_speed: bool,
    pub(crate) is_masked: bool,
    pub(crate) is_cyclic: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct DeviceStatus {
    pub(crate) channels: [ChannelStatusInfo; CHANNEL_COUNT],
}

pub(crate) struct LoopbackBulkReport {
    pub(crate) received_len: usize,
    pub(crate) exact_matches: usize,
    pub(crate) parity_ok: usize,
    pub(crate) lagged: usize,
    pub(crate) elapsed: Duration,
}

#[derive(Debug, Clone, Copy)]
struct FirmwareRejectedError {
    status: u8,
}

impl fmt::Display for FirmwareRejectedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let desc = match self.status {
            ack_status::ERR_UNKNOWN_CMD => "ERR_UNKNOWN_CMD (未知指令)",
            ack_status::ERR_INVALID_PARAM => "ERR_INVALID_PARAM (非法参数)",
            ack_status::ERR_MODE_CONFLICT => "ERR_MODE_CONFLICT (状态冲突)",
            ack_status::ERR_BUFFER_FULL => "ERR_BUFFER_FULL (硬件缓冲区已满)",
            ack_status::ERR_CYCLIC_MODE => "ERR_CYCLIC_MODE (通道处于 CyclicTx 周期模式冲突)",
            _ => "Unknown error",
        };
        write!(
            f,
            "Device rejected command (status 0x{:02X}): {}",
            self.status, desc
        )
    }
}

impl std::error::Error for FirmwareRejectedError {}

fn map_rejected_status(err: anyhow::Error, target_status: u8, msg: &str) -> anyhow::Error {
    if err
        .downcast_ref::<FirmwareRejectedError>()
        .is_some_and(|e| e.status == target_status)
    {
        anyhow!("{}", msg)
    } else {
        err
    }
}

fn map_mode_conflict(err: anyhow::Error, conflict_msg: &str) -> anyhow::Error {
    map_rejected_status(err, ack_status::ERR_MODE_CONFLICT, conflict_msg)
}

fn handle_async_event(
    scheduler: &StreamScheduler,
    async_abort_reasons: &Mutex<[Option<u8>; CHANNEL_COUNT]>,
    frame: &BinaryFrame,
) {
    if frame.flags == ack_status::ERR_BUFFER_FULL {
        warn!(
            "Pico-429 RX queue overflow on CH{}: total dropped={}",
            frame.channel, frame.payload_0
        );
        return;
    }

    warn!(
        "Pico-429 ASYNC_EVENT: channel={}, flags=0x{:02X}",
        frame.channel, frame.flags
    );
    if (frame.channel as usize) < CHANNEL_COUNT
        && (frame.flags == ack_status::ERR_MODE_CONFLICT
            || frame.flags == ack_status::ERR_INVALID_PARAM
            || frame.flags == ack_status::ERR_CYCLIC_MODE)
    {
        if let Ok(mut reasons) = async_abort_reasons.lock() {
            reasons[frame.channel as usize] = Some(frame.flags);
        }
        let _ = scheduler.abort_channel(frame.channel);
    }
}

fn mark_disconnected(
    connected: &AtomicBool,
    write_queues: &Mutex<WriteQueues>,
    write_condvar: Option<&Condvar>,
    pending_cmds: &Mutex<HashMap<u16, oneshot::Sender<BinaryFrame>>>,
) {
    connected.store(false, Ordering::Release);
    if let Ok(mut q) = write_queues.lock() {
        q.closed = true;
        if let Some(cv) = write_condvar {
            cv.notify_all();
        }
    }
    if let Ok(mut pending) = pending_cmds.lock() {
        pending.clear();
    }
}

struct WriteQueues {
    cmd_queue: VecDeque<BinaryFrame>,
    stream_queue: VecDeque<BinaryFrame>,
    closed: bool,
}

#[cfg(windows)]
struct WinTimerGuard;

#[cfg(windows)]
impl WinTimerGuard {
    fn new() -> Self {
        unsafe {
            windows_sys::Win32::Media::timeBeginPeriod(1);
        }
        Self
    }
}

#[cfg(windows)]
impl Drop for WinTimerGuard {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::Media::timeEndPeriod(1);
        }
    }
}

#[cfg(not(windows))]
struct WinTimerGuard;

#[cfg(not(windows))]
impl WinTimerGuard {
    fn new() -> Self {
        Self
    }
}

pub(crate) struct DeviceManager {
    port_name: String,
    scheduler: Arc<StreamScheduler>,
    #[cfg(feature = "mcp")]
    ring_buffers: Arc<TelemetryRingBuffers>,
    #[cfg(feature = "mcp")]
    cvt: Arc<CurrentValueTable>,
    write_queues: Arc<Mutex<WriteQueues>>,
    write_condvar: Arc<Condvar>,
    pending_cmds: Arc<Mutex<HashMap<u16, oneshot::Sender<BinaryFrame>>>>,
    async_abort_reasons: Arc<Mutex<[Option<u8>; CHANNEL_COUNT]>>,
    connected: Arc<AtomicBool>,
    frame_broadcast: broadcast::Sender<BinaryFrame>,
    reader_thread: Mutex<Option<JoinHandle<()>>>,
    writer_thread: Mutex<Option<JoinHandle<()>>>,
    _timer_guard: WinTimerGuard,
}

impl Drop for DeviceManager {
    fn drop(&mut self) {
        self.connected.store(false, Ordering::Release);
        if let Ok(mut q) = self.write_queues.lock() {
            q.closed = true;
            self.write_condvar.notify_all();
        }
        if let Ok(mut pending) = self.pending_cmds.lock() {
            pending.clear();
        }
        if let Ok(mut h) = self.writer_thread.lock()
            && let Some(handle) = h.take()
        {
            let _ = handle.join();
        }
        if let Ok(mut h) = self.reader_thread.lock()
            && let Some(handle) = h.take()
        {
            let _ = handle.join();
        }
    }
}

fn decode_channel_status_word(p0: u32, p1: u32) -> [ChannelStatusInfo; CHANNEL_COUNT] {
    let unpacked = unpack_12_channels(p0, p1 & 0xFFFF);
    let flag_mask = ((p1 >> 16) & 0x0FFF) as u16;
    std::array::from_fn(|ch| {
        let (enable, is_rx, high_speed, is_active) = unpacked[ch];
        let direction = if !enable {
            ChannelDirectionCfg::Disabled
        } else if is_rx {
            ChannelDirectionCfg::Rx
        } else {
            ChannelDirectionCfg::Tx
        };
        let state = if !enable {
            ChannelState::Disabled
        } else if is_active {
            ChannelState::Active
        } else {
            ChannelState::Paused
        };
        let flag_set = (flag_mask & (1u16 << ch)) != 0;
        ChannelStatusInfo {
            state,
            direction,
            high_speed,
            is_masked: direction == ChannelDirectionCfg::Rx && flag_set,
            is_cyclic: direction == ChannelDirectionCfg::Tx && flag_set,
        }
    })
}

impl DeviceManager {
    pub(crate) async fn connect(port_name: Option<&str>) -> Result<Arc<Self>> {
        let port_path = match port_name {
            Some(p) => p.to_string(),
            None => Self::detect_pico_port()?,
        };

        let timer_guard = WinTimerGuard::new();

        info!("Opening serial connection to Pico-429 on {}", port_path);
        let mut port = serialport::new(&port_path, 115_200)
            .timeout(Duration::from_millis(20))
            .open()
            .with_context(|| format!("Failed to open serial port {}", port_path))?;

        let _ = port.clear(serialport::ClearBuffer::All);
        if let Err(e) = port.write_data_terminal_ready(true) {
            warn!("Failed to assert DTR: {}", e);
        }

        #[cfg(feature = "mcp")]
        let ring_buffers = Arc::new(TelemetryRingBuffers::default());
        #[cfg(feature = "mcp")]
        let cvt = Arc::new(CurrentValueTable::default());

        let scheduler = Arc::new(StreamScheduler::new());
        let pending_cmds: Arc<Mutex<HashMap<u16, oneshot::Sender<BinaryFrame>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let async_abort_reasons = Arc::new(Mutex::new([None; CHANNEL_COUNT]));
        let connected = Arc::new(AtomicBool::new(true));

        let write_queues = Arc::new(Mutex::new(WriteQueues {
            cmd_queue: VecDeque::with_capacity(64),
            stream_queue: VecDeque::with_capacity(1024),
            closed: false,
        }));
        let write_condvar = Arc::new(Condvar::new());
        let (frame_broadcast, _) = broadcast::channel::<BinaryFrame>(8192);

        let mut reader_port = port
            .try_clone()
            .context("Failed to clone serial port for reading")?;
        let mut writer_port = port;

        #[cfg(feature = "mcp")]
        let r_buffers = ring_buffers.clone();
        #[cfg(feature = "mcp")]
        let r_cvt = cvt.clone();
        let r_scheduler = scheduler.clone();
        let r_pending = pending_cmds.clone();
        let r_aborts = async_abort_reasons.clone();
        let r_connected = connected.clone();
        let r_broadcast = frame_broadcast.clone();
        let r_write_queues = write_queues.clone();
        let r_write_condvar = write_condvar.clone();

        let reader_handle = std::thread::Builder::new()
            .name("pico429-serial-reader".to_string())
            .spawn(move || {
                let mut raw_buf = [0u8; 4096];
                let mut stream_buf = Vec::with_capacity(8192);

                while r_connected.load(Ordering::Acquire) {
                    #[cfg(windows)]
                    let to_read = {
                        let avail = match reader_port.bytes_to_read() {
                            Ok(n) => n as usize,
                            Err(e) => {
                                error!("Serial error checking bytes_to_read: {}", e);
                                mark_disconnected(
                                    &r_connected,
                                    &r_write_queues,
                                    Some(&r_write_condvar),
                                    &r_pending,
                                );
                                break;
                            }
                        };
                        if avail == 0 {
                            std::thread::sleep(Duration::from_micros(200));
                            continue;
                        }
                        avail.min(raw_buf.len())
                    };

                    #[cfg(not(windows))]
                    let to_read = raw_buf.len();

                    match reader_port.read(&mut raw_buf[..to_read]) {
                        Ok(0) => {
                            std::thread::yield_now();
                        }
                        Ok(n) => {
                            stream_buf.extend_from_slice(&raw_buf[..n]);
                            let mut cursor = 0;
                            while let Some((frame, consumed)) =
                                find_frame_in_stream(&stream_buf[cursor..])
                            {
                                cursor += consumed;
                                match frame.frame_type {
                                    frame_types::ARINC_DATA => {
                                        #[cfg(feature = "mcp")]
                                        {
                                            r_buffers.push(frame);
                                            r_cvt.update_from_frame(&frame);
                                        }
                                        let _ = r_broadcast.send(frame);
                                    }
                                    frame_types::STREAM_CREDIT => {
                                        r_scheduler.on_credit_frame(
                                            frame.channel,
                                            frame.credit_available_slots(),
                                            frame.credit_cumulative_handled(),
                                        );
                                    }
                                    frame_types::CMD_ACK => {
                                        let seq = frame.seq_num;
                                        let sender = {
                                            let mut pending = r_pending.lock().unwrap();
                                            pending.remove(&seq)
                                        };
                                        if let Some(sender) = sender {
                                            let _ = sender.send(frame);
                                        }
                                    }
                                    frame_types::ASYNC_EVENT => {
                                        handle_async_event(&r_scheduler, &r_aborts, &frame);
                                    }
                                    _ => {}
                                }
                            }
                            if cursor > 0 {
                                stream_buf.drain(..cursor);
                            }
                            if stream_buf.len() > 16384 {
                                stream_buf.drain(..stream_buf.len() - BINARY_FRAME_LEN);
                            }
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::TimedOut => {}
                        Err(e) => {
                            error!("Serial read error: {}", e);
                            mark_disconnected(
                                &r_connected,
                                &r_write_queues,
                                Some(&r_write_condvar),
                                &r_pending,
                            );
                            break;
                        }
                    }
                }
            })
            .context("Failed to spawn serial reader thread")?;

        let w_connected = connected.clone();
        let w_queues = write_queues.clone();
        let w_condvar = write_condvar.clone();
        let w_pending = pending_cmds.clone();
        let writer_handle = std::thread::Builder::new()
            .name("pico429-serial-writer".to_string())
            .spawn(move || {
                let mut batch_buf = [0u8; 1024];

                loop {
                    let (cmd_opt, stream_len) = {
                        let mut q = w_queues.lock().unwrap();
                        while !q.closed
                            && w_connected.load(Ordering::Acquire)
                            && q.cmd_queue.is_empty()
                            && q.stream_queue.is_empty()
                        {
                            q = w_condvar.wait(q).unwrap();
                        }

                        if q.closed || !w_connected.load(Ordering::Acquire) {
                            break;
                        }

                        if let Some(cmd) = q.cmd_queue.pop_front() {
                            (Some(cmd), 0usize)
                        } else {
                            let mut count = 0usize;
                            while count < 64 {
                                if let Some(sf) = q.stream_queue.pop_front() {
                                    let offset = count * BINARY_FRAME_LEN;
                                    sf.encode_to_slice(
                                        &mut batch_buf[offset..offset + BINARY_FRAME_LEN],
                                    );
                                    count += 1;
                                } else {
                                    break;
                                }
                            }
                            (None, count * BINARY_FRAME_LEN)
                        }
                    };

                    if let Some(cmd_frame) = cmd_opt {
                        let mut single = [0u8; BINARY_FRAME_LEN];
                        cmd_frame.encode_to_slice(&mut single);
                        if let Err(e) = writer_port.write_all(&single) {
                            error!("Serial write error (cmd): {}", e);
                            mark_disconnected(&w_connected, &w_queues, None, &w_pending);
                            break;
                        }
                    } else if stream_len > 0
                        && let Err(e) = writer_port.write_all(&batch_buf[..stream_len])
                    {
                        error!("Serial write error (stream): {}", e);
                        mark_disconnected(&w_connected, &w_queues, None, &w_pending);
                        break;
                    }
                }
            })
            .context("Failed to spawn serial writer thread")?;

        let dev = Arc::new(Self {
            port_name: port_path,
            scheduler,
            #[cfg(feature = "mcp")]
            ring_buffers,
            #[cfg(feature = "mcp")]
            cvt,
            write_queues,
            write_condvar,
            pending_cmds,
            async_abort_reasons,
            connected,
            frame_broadcast,
            reader_thread: Mutex::new(Some(reader_handle)),
            writer_thread: Mutex::new(Some(writer_handle)),
            _timer_guard: timer_guard,
        });

        Ok(dev)
    }

    pub(crate) fn subscribe_frames(&self) -> broadcast::Receiver<BinaryFrame> {
        self.frame_broadcast.subscribe()
    }

    fn detect_pico_port() -> Result<String> {
        let ports = serialport::available_ports().context("Failed to list serial ports")?;
        for p in &ports {
            if let serialport::SerialPortType::UsbPort(usb_info) = &p.port_type
                && usb_info.vid == 0x2E8A
            {
                return Ok(p.port_name.clone());
            }
        }
        ports
            .into_iter()
            .next()
            .map(|p| p.port_name)
            .ok_or_else(|| anyhow!("No serial ports found. Please connect Pico-429."))
    }

    fn enqueue_cmd(&self, frame: BinaryFrame) -> Result<()> {
        let mut q = self.write_queues.lock().unwrap();
        if q.closed || !self.connected.load(Ordering::Acquire) {
            return Err(anyhow!("Device disconnected or writer stopped"));
        }
        q.cmd_queue.push_back(frame);
        self.write_condvar.notify_one();
        Ok(())
    }

    /// 发控制命令前先拦截并清退宿主机流控队列，杜绝命令 ACK 等待窗口内残留发包产生多余 ASYNC_EVENT
    fn abort_and_purge_host_streams(&self, mask: u16) {
        for ch in 0..CHANNEL_COUNT as u8 {
            if (mask & (1u16 << ch)) != 0 {
                let _ = self.scheduler.abort_channel(ch);
            }
        }
        if let Ok(mut reasons) = self.async_abort_reasons.lock() {
            for (ch, slot) in reasons.iter_mut().enumerate() {
                if (mask & (1u16 << ch)) != 0 {
                    *slot = None;
                }
            }
        }
        if let Ok(mut q) = self.write_queues.lock() {
            q.stream_queue.retain(|f| (mask & (1u16 << f.channel)) == 0);
        }
    }

    async fn send_command(
        &self,
        channel: u8,
        opcode: u8,
        payload_0: u32,
        payload_1: u32,
        timeout: Duration,
    ) -> Result<BinaryFrame> {
        let seq = self.scheduler.next_seq();
        let frame = BinaryFrame::new_cmd_req(channel, opcode, seq, payload_0, payload_1);

        let (resp_tx, resp_rx) = oneshot::channel();
        {
            let mut pending = self.pending_cmds.lock().unwrap();
            pending.insert(seq, resp_tx);
        }

        if let Err(e) = self.enqueue_cmd(frame) {
            let mut pending = self.pending_cmds.lock().unwrap();
            pending.remove(&seq);
            return Err(e);
        }

        match tokio::time::timeout(timeout, resp_rx).await {
            Ok(Ok(ack)) => {
                if ack.ack_status() == ack_status::OK {
                    Ok(ack)
                } else {
                    Err(anyhow::Error::new(FirmwareRejectedError {
                        status: ack.ack_status(),
                    }))
                }
            }
            Ok(Err(_)) => Err(anyhow!("Command response dropped by reader task")),
            Err(_) => {
                let mut pending = self.pending_cmds.lock().unwrap();
                pending.remove(&seq);
                Err(anyhow!("Command timed out after {:?}", timeout))
            }
        }
    }

    pub(crate) async fn ping(&self) -> Result<u32> {
        let ack = self
            .send_command(0, opcodes::PING, 0x12345678, 0, Duration::from_millis(500))
            .await?;
        Ok(ack.payload_0)
    }

    async fn sync_channel_credits(&self, channel: u8) -> Result<()> {
        let ch_sched = self
            .scheduler
            .channel(channel)
            .ok_or_else(|| anyhow!("Channel CH{} out of range (CH0..=CH11)", channel))?;
        let ack = self
            .send_command(
                channel,
                opcodes::SYNC_CREDITS,
                0,
                0,
                Duration::from_millis(500),
            )
            .await?;
        let ceiling = ack.payload_0 & 0xFFFF;
        let free_slots = (ack.payload_0 >> 16) & 0xFFFF;
        let total_handled = ack.payload_1;
        ch_sched.sync_baseline(ceiling, free_slots, total_handled);
        Ok(())
    }

    pub(crate) async fn query_status(&self) -> Result<DeviceStatus> {
        let ack = self
            .send_command(0, opcodes::QUERY_STATUS, 0, 0, Duration::from_millis(500))
            .await?;
        Ok(DeviceStatus {
            channels: decode_channel_status_word(ack.payload_0, ack.payload_1),
        })
    }

    async fn ctrl_channels(&self, mask: u16, action: u32) -> Result<()> {
        let mask = mask & 0x0FFF;
        if mask == 0 {
            return Err(anyhow!("Channel mask cannot be empty"));
        }
        if action == ctrl_actions::STOP || action == ctrl_actions::RESET {
            self.abort_and_purge_host_streams(mask);
        }

        let res = self
            .send_command(
                0,
                opcodes::CTRL_CHANNELS,
                mask as u32,
                action,
                Duration::from_millis(500),
            )
            .await
            .map_err(|e| {
                let msg = if action == ctrl_actions::RUN {
                    "激活失败：目标中包含未配置的 Disabled 通道，请先执行 pico429 set 配置通道或移除 Disabled 目标"
                } else {
                    "通道控制操作触发状态冲突或固件内部同步超时"
                };
                map_mode_conflict(e, msg)
            });
        res?;

        if action == ctrl_actions::STOP || action == ctrl_actions::RESET {
            for ch in 0..CHANNEL_COUNT as u8 {
                if (mask & (1u16 << ch)) != 0 {
                    if action == ctrl_actions::RESET
                        && let Some(sched) = self.scheduler.channel(ch)
                    {
                        sched.set_speed(ArincSpeed::High100k);
                    }
                    self.sync_channel_credits(ch).await?;
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn run_channels(&self, mask: u16) -> Result<()> {
        self.ctrl_channels(mask, ctrl_actions::RUN).await
    }

    pub(crate) async fn stop_channels(&self, mask: u16) -> Result<()> {
        self.ctrl_channels(mask, ctrl_actions::STOP).await
    }

    pub(crate) async fn reset_channels(&self, mask: u16) -> Result<()> {
        self.ctrl_channels(mask, ctrl_actions::RESET).await
    }

    pub(crate) async fn reboot_to_bootsel(&self) -> Result<()> {
        self.send_command(
            0,
            opcodes::REBOOT_TO_BOOTSEL,
            0,
            0,
            Duration::from_millis(500),
        )
        .await?;
        Ok(())
    }

    pub(crate) async fn configure_channel(
        &self,
        channel: u8,
        direction: ChannelDirectionCfg,
        high_speed: bool,
        run: bool,
    ) -> Result<()> {
        let ch_sched = self
            .scheduler
            .channel(channel)
            .ok_or_else(|| anyhow!("Channel CH{} out of range (CH0..=CH11)", channel))?;

        let (enable, is_rx) = match direction {
            ChannelDirectionCfg::Disabled => (false, false),
            ChannelDirectionCfg::Tx => (true, false),
            ChannelDirectionCfg::Rx => (true, true),
        };
        let auto_run = enable && run;
        if !auto_run {
            self.abort_and_purge_host_streams(1u16 << channel);
        }

        let nibble = pack_channel_nibble(enable, is_rx, high_speed, auto_run);
        self.send_command(
            channel,
            opcodes::SET_CHANNEL_CFG,
            nibble as u32,
            if auto_run { 1 } else { 0 },
            Duration::from_millis(500),
        )
        .await?;

        ch_sched.set_speed(ArincSpeed::from_high_speed(high_speed));
        self.sync_channel_credits(channel).await?;
        Ok(())
    }

    async fn upload_pass_mask(&self, channel: u8, mask: &[u32; 8]) -> Result<()> {
        if channel as usize >= CHANNEL_COUNT {
            return Err(anyhow!("Channel CH{} out of range (CH0..=CH11)", channel));
        }
        for chunk_idx in 0..4usize {
            let opcode = opcodes::SET_PASS_MASK_BASE + chunk_idx as u8;
            self.send_command(
                channel,
                opcode,
                mask[chunk_idx * 2],
                mask[chunk_idx * 2 + 1],
                Duration::from_millis(500),
            )
            .await?;
        }
        Ok(())
    }

    pub(crate) async fn reset_pass_mask(&self, channel_or_all: u8) -> Result<()> {
        if channel_or_all as usize >= CHANNEL_COUNT && channel_or_all != ALL_CHANNELS_ID {
            return Err(anyhow!(
                "Invalid channel target {} for RESET_PASS_MASK",
                channel_or_all
            ));
        }
        self.send_command(
            channel_or_all,
            opcodes::RESET_PASS_MASK,
            0,
            0,
            Duration::from_millis(500),
        )
        .await?;
        Ok(())
    }

    async fn add_cyclic_tx(&self, channel: u8, period_us: u32, raw_word: u32) -> Result<(u8, u8)> {
        if channel as usize >= CHANNEL_COUNT {
            return Err(anyhow!("Channel CH{} out of range (CH0..=CH11)", channel));
        }
        let ack = self
            .send_command(
                channel,
                opcodes::ADD_CYCLIC_TX,
                period_us,
                raw_word,
                Duration::from_millis(500),
            )
            .await
            .map_err(|e| {
                map_mode_conflict(
                    e,
                    &format!("添加周期条目失败：CH{} 必须处于 TX + Paused 状态", channel),
                )
            })?;
        Ok((ack.payload_0 as u8, ack.payload_1 as u8))
    }

    pub(crate) async fn update_cyclic_word(
        &self,
        channel: u8,
        slot_idx: u8,
        raw_word: u32,
    ) -> Result<u32> {
        if channel as usize >= CHANNEL_COUNT {
            return Err(anyhow!("Channel CH{} out of range (CH0..=CH11)", channel));
        }
        let ack = self
            .send_command(
                channel,
                opcodes::UPDATE_CYCLIC_TX,
                slot_idx as u32,
                raw_word,
                Duration::from_millis(500),
            )
            .await
            .map_err(|e| {
                let e = map_rejected_status(
                    e,
                    ack_status::ERR_CYCLIC_MODE,
                    &format!(
                        "热更新失败：通道 CH{} 当前处于 FreeTx 模式，未加载任何周期槽位",
                        channel
                    ),
                );
                let e =
                    map_mode_conflict(e, &format!("热更新失败：通道 CH{} 不是 TX 通道", channel));
                map_rejected_status(
                    e,
                    ack_status::ERR_INVALID_PARAM,
                    &format!(
                        "热更新失败：槽位索引 --slot {} 超出 CH{} 已配置的周期槽位范围",
                        slot_idx, channel
                    ),
                )
            })?;
        Ok(ack.payload_1)
    }

    pub(crate) async fn query_cyclic_channel(&self, channel: u8) -> Result<(u8, u32)> {
        if channel as usize >= CHANNEL_COUNT {
            return Err(anyhow!("Channel CH{} out of range (CH0..=CH11)", channel));
        }
        let ack = self
            .send_command(
                channel,
                opcodes::QUERY_CYCLIC_STATUS,
                0,
                0,
                Duration::from_millis(500),
            )
            .await?;
        Ok((ack.payload_0 as u8, ack.payload_1))
    }

    pub(crate) async fn apply_profile_toml(
        &self,
        profile: &ParsedProfile,
        run: bool,
    ) -> Result<()> {
        self.abort_and_purge_host_streams(0x0FFF);

        let batch: [(bool, bool, bool, bool); CHANNEL_COUNT] = std::array::from_fn(|ch| {
            let entry = &profile.channels[ch];
            let (enable, is_rx) = match entry.direction {
                ChannelDirectionCfg::Disabled => (false, false),
                ChannelDirectionCfg::Tx => (true, false),
                ChannelDirectionCfg::Rx => (true, true),
            };
            (enable, is_rx, entry.high_speed, false)
        });

        let (p0, p1) = pack_12_channels(&batch);
        self.send_command(0, opcodes::CFGBATCH, p0, p1, Duration::from_millis(500))
            .await?;

        for (ch, entry) in profile.channels.iter().enumerate() {
            if let Some(sched) = self.scheduler.channel(ch as u8) {
                sched.set_speed(ArincSpeed::from_high_speed(entry.high_speed));
            }
        }

        let apply_result: Result<()> = async {
            self.reset_pass_mask(ALL_CHANNELS_ID).await?;
            let mut non_disabled_mask = 0u16;
            for (ch, entry) in profile.channels.iter().enumerate() {
                if entry.direction != ChannelDirectionCfg::Disabled {
                    non_disabled_mask |= 1u16 << ch;
                }
                if entry.direction == ChannelDirectionCfg::Rx && entry.is_masked {
                    self.upload_pass_mask(ch as u8, &entry.pass_mask).await?;
                } else if entry.direction == ChannelDirectionCfg::Tx {
                    for c in &entry.cyclic {
                        self.add_cyclic_tx(ch as u8, c.period_us, c.raw_word)
                            .await?;
                    }
                }
            }
            if run && non_disabled_mask != 0 {
                self.run_channels(non_disabled_mask).await?;
            }
            Ok(())
        }
        .await;

        if let Err(err) = apply_result {
            let _ = self.reset_channels(0x0FFF).await;
            return Err(err);
        }
        Ok(())
    }

    #[cfg(feature = "mcp")]
    pub(crate) async fn abort_stream(&self, channel: u8) -> Result<()> {
        let ch_sched = self
            .scheduler
            .channel(channel)
            .ok_or_else(|| anyhow!("Channel CH{} out of range (CH0..=CH11)", channel))?;

        self.abort_and_purge_host_streams(1u16 << channel);

        let ack = self
            .send_command(channel, opcodes::ABORT_TX, 0, 0, Duration::from_millis(500))
            .await
            .map_err(|e| {
                map_rejected_status(
                    e,
                    ack_status::ERR_CYCLIC_MODE,
                    &format!(
                        "中止失败：通道 CH{} 处于 CyclicTx 周期发送模式，请使用 stop 或 reset",
                        channel
                    ),
                )
            })?;
        ch_sched.reset_after_abort(ch_sched.ceiling(), ack.payload_1);
        Ok(())
    }

    pub(crate) async fn send_word(&self, channel: u8, word: u32) -> Result<()> {
        let ch_sched = self
            .scheduler
            .channel(channel)
            .ok_or_else(|| anyhow!("Channel CH{} out of range (CH0..=CH11)", channel))?;

        let epoch = ch_sched.reserve_raw_tx();
        match self
            .send_command(
                channel,
                opcodes::TX_RAW_WORD,
                word,
                0,
                Duration::from_millis(500),
            )
            .await
        {
            Ok(_) => Ok(()),
            Err(e) => {
                ch_sched.rollback_raw_tx(epoch);
                let e = map_rejected_status(
                    e,
                    ack_status::ERR_CYCLIC_MODE,
                    &format!(
                        "发送失败：通道 CH{} 当前处于 CyclicTx 周期发送模式，禁止手动 send",
                        channel
                    ),
                );
                Err(map_mode_conflict(
                    e,
                    &format!(
                        "发送失败：通道 CH{} 处于 Paused 或 Disabled 状态，请先执行 `pico429 run CH{}` 激活",
                        channel, channel
                    ),
                ))
            }
        }
    }

    fn format_abort_error(&self, channel: u8, fallback: &str) -> anyhow::Error {
        if let Ok(reasons) = self.async_abort_reasons.lock()
            && let Some(code) = reasons[channel as usize]
        {
            if code == ack_status::ERR_CYCLIC_MODE {
                return anyhow!(
                    "流式发送被固件拒绝 (ERR_CYCLIC_MODE)：通道 CH{} 当前处于 CyclicTx 周期发送模式",
                    channel
                );
            }
            return anyhow!(
                "流式发送被固件中止 (status 0x{:02X})：通道 CH{} 已停止或不再为 Active TX",
                code,
                channel
            );
        }
        anyhow!("{}", fallback)
    }

    pub(crate) async fn stream_words(
        &self,
        channel: u8,
        words: &[u32],
        rate_hz: u32,
    ) -> Result<usize> {
        self.stream_words_with_progress(channel, words, rate_hz, None)
            .await
    }

    pub(crate) async fn stream_words_with_progress(
        &self,
        channel: u8,
        words: &[u32],
        rate_hz: u32,
        progress: Option<&Arc<AtomicUsize>>,
    ) -> Result<usize> {
        let ch_sched = self
            .scheduler
            .channel(channel)
            .ok_or_else(|| anyhow!("Channel CH{} out of range (CH0..=CH11)", channel))?;

        let status = self.query_status().await?;
        let ch_info = status.channels[channel as usize];
        if ch_info.direction != ChannelDirectionCfg::Tx {
            return Err(anyhow!(
                "流式发送失败：通道 CH{} 当前方向为 {:?}（需先配置为 TX）",
                channel,
                ch_info.direction
            ));
        }
        if ch_info.state != ChannelState::Active {
            return Err(anyhow!(
                "流式发送失败：通道 CH{} 处于 {:?} 状态，请先执行 `pico429 run CH{}` 激活",
                channel,
                ch_info.state,
                channel
            ));
        }
        if ch_info.is_cyclic {
            return Err(anyhow!(
                "流式发送失败：通道 CH{} 当前处于 CyclicTx 周期发送模式，禁止 FreeTx 发流",
                channel
            ));
        }

        self.sync_channel_credits(channel).await?;

        if let Ok(mut reasons) = self.async_abort_reasons.lock() {
            reasons[channel as usize] = None;
        }

        let line_rate = ch_sched.speed().line_rate_hz();
        let paced_interval = if rate_hz > 0 && rate_hz < line_rate {
            Some(Duration::from_nanos(1_000_000_000u64 / rate_hz as u64))
        } else {
            None
        };

        let mut sent = 0;
        let mut next_tick = tokio::time::Instant::now();

        for &word in words {
            let epoch = ch_sched
                .acquire_credit()
                .await
                .map_err(|e| self.format_abort_error(channel, e))?;
            let seq = self.scheduler.next_seq();
            let frame = BinaryFrame::new_stream_tx(channel, seq, word, 0);
            {
                let mut q = self.write_queues.lock().unwrap();
                if q.closed || !self.connected.load(Ordering::Acquire) {
                    return Err(anyhow!("Device disconnected or writer stopped"));
                }
                if ch_sched.current_epoch() != epoch || ch_sched.is_aborted() {
                    return Err(self.format_abort_error(channel, "Channel streaming was aborted"));
                }
                q.stream_queue.push_back(frame);
                self.write_condvar.notify_one();
            }
            sent += 1;
            if let Some(p) = progress {
                p.fetch_add(1, Ordering::Relaxed);
            }

            if let Some(interval) = paced_interval {
                next_tick += interval;
                let now = tokio::time::Instant::now();
                if next_tick > now + Duration::from_millis(1) {
                    tokio::time::sleep_until(next_tick).await;
                }
            }
        }

        Ok(sent)
    }

    pub(crate) async fn run_loopback_bulk_stream(
        &self,
        tx_ch: u8,
        rx_ch: u8,
        words: &[u32],
        rate_hz: u32,
        drain_timeout: Duration,
    ) -> Result<LoopbackBulkReport> {
        let mut rx_sub = self.subscribe_frames();
        while rx_sub.try_recv().is_ok() {}

        let expected_len = words.len();
        let tx_done = Arc::new(tokio::sync::Notify::new());
        let tx_done_rx = tx_done.clone();

        let collector = tokio::spawn(async move {
            let mut received = Vec::with_capacity(expected_len);
            let mut parity_ok = 0usize;
            let mut lagged = 0usize;
            let mut tx_finished = false;

            while received.len() < expected_len {
                let wait_dur = if tx_finished {
                    drain_timeout
                } else {
                    Duration::from_secs(30)
                };

                tokio::select! {
                    _ = tx_done_rx.notified(), if !tx_finished => {
                        tx_finished = true;
                    }
                    res = tokio::time::timeout(wait_dur, rx_sub.recv()) => {
                        match res {
                            Ok(Ok(frame)) => {
                                if frame.channel == rx_ch {
                                    let raw = frame.raw_word();
                                    if ArincWord::from_raw(raw).is_parity_valid() {
                                        parity_ok += 1;
                                    }
                                    received.push(raw);
                                }
                            }
                            Ok(Err(broadcast::error::RecvError::Lagged(n))) => {
                                lagged += n as usize;
                            }
                            Ok(Err(_)) | Err(_) => break,
                        }
                    }
                }
            }
            (received, parity_ok, lagged)
        });

        let start = std::time::Instant::now();
        self.stream_words(tx_ch, words, rate_hz).await?;
        tx_done.notify_one();

        let (received, parity_ok, lagged) = collector.await?;
        let elapsed = start.elapsed();
        let exact_matches = words
            .iter()
            .zip(received.iter())
            .filter(|(expected, actual)| expected == actual)
            .count();

        Ok(LoopbackBulkReport {
            received_len: received.len(),
            exact_matches,
            parity_ok,
            lagged,
            elapsed,
        })
    }

    #[cfg(feature = "mcp")]
    pub(crate) fn ring_buffers(&self) -> &TelemetryRingBuffers {
        &self.ring_buffers
    }

    #[cfg(feature = "mcp")]
    pub(crate) fn cvt(&self) -> &CurrentValueTable {
        &self.cvt
    }

    pub(crate) fn port_name(&self) -> &str {
        &self.port_name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_async_event_rx_overflow_does_not_abort_streams() {
        let scheduler = StreamScheduler::new();
        let aborts = Mutex::new([None; CHANNEL_COUNT]);
        let ch0 = scheduler.channel(0).unwrap();
        let ch1 = scheduler.channel(1).unwrap();
        ch0.sync_baseline(256, 256, 0);
        ch1.sync_baseline(256, 256, 0);

        let overflow_evt = BinaryFrame::new_full(
            frame_types::ASYNC_EVENT,
            0,
            ack_status::ERR_BUFFER_FULL,
            0,
            17,
            0,
        );
        handle_async_event(&scheduler, &aborts, &overflow_evt);
        assert!(!ch0.is_aborted());
        assert!(!ch1.is_aborted());
        assert_eq!(aborts.lock().unwrap()[0], None);

        let conflict_evt = BinaryFrame::new_full(
            frame_types::ASYNC_EVENT,
            0,
            ack_status::ERR_MODE_CONFLICT,
            0,
            0,
            0,
        );
        handle_async_event(&scheduler, &aborts, &conflict_evt);
        assert!(ch0.is_aborted());
        assert!(!ch1.is_aborted());
        assert_eq!(
            aborts.lock().unwrap()[0],
            Some(ack_status::ERR_MODE_CONFLICT)
        );
    }
}
