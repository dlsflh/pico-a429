use crate::profile::{ChannelDirectionCfg, format_channel_id, parse_channel_id};
use crate::telemetry::CvtLabelValue;
use crate::transport::DeviceManager;
use crate::transport::device::ChannelState;
use anyhow::Result;
use arinc429_core::baud::ArincSpeed;
use arinc429_core::protocol::CHANNEL_COUNT;
use arinc429_core::word::{ArincWord, encode_word};
use rmcp::{
    ServerHandler, ServiceExt,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::*,
    tool, tool_handler, tool_router,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::Mutex;
use uuid::Uuid;

struct StreamJob {
    id: String,
    channel: u8,
    total_words: usize,
    words_sent: Arc<AtomicUsize>,
    status: Arc<Mutex<String>>,
    done_notify: Arc<tokio::sync::Notify>,
    result: Arc<Mutex<Option<Result<usize, String>>>>,
    handle: tokio::task::JoinHandle<()>,
}

#[derive(Default)]
struct StreamJobManager {
    jobs: Mutex<HashMap<String, Arc<StreamJob>>>,
}

impl StreamJobManager {
    fn new() -> Self {
        Self::default()
    }

    async fn start_job(
        &self,
        channel: u8,
        words: Vec<u32>,
        rate_hz: u32,
        dev: Arc<DeviceManager>,
    ) -> Arc<StreamJob> {
        self.spawn_task(channel, words.len(), move |w_sent| async move {
            dev.stream_words_with_progress(channel, &words, rate_hz, Some(&w_sent))
                .await
        })
        .await
    }

    async fn spawn_task<F, Fut>(&self, channel: u8, total: usize, task_fn: F) -> Arc<StreamJob>
    where
        F: FnOnce(Arc<AtomicUsize>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<usize>> + Send + 'static,
    {
        let job_id = Uuid::new_v4().to_string();
        let words_sent = Arc::new(AtomicUsize::new(0));
        let status = Arc::new(Mutex::new("running".to_string()));
        let done_notify = Arc::new(tokio::sync::Notify::new());
        let result = Arc::new(Mutex::new(None));

        let w_sent = words_sent.clone();
        let w_status = status.clone();
        let w_notify = done_notify.clone();
        let w_result = result.clone();

        let handle = tokio::spawn(async move {
            let res = task_fn(w_sent).await.map_err(|e| e.to_string());

            {
                let mut s = w_status.lock().await;
                *s = match &res {
                    Ok(_) => "completed".to_string(),
                    Err(_) => "failed".to_string(),
                };
            }
            {
                let mut r = w_result.lock().await;
                *r = Some(res);
            }
            w_notify.notify_waiters();
        });

        let job = Arc::new(StreamJob {
            id: job_id.clone(),
            channel,
            total_words: total,
            words_sent,
            status,
            done_notify,
            result,
            handle,
        });

        let mut lock = self.jobs.lock().await;
        if lock.len() >= 64 {
            let mut finished_ids = Vec::new();
            for (k, v) in lock.iter() {
                if v.handle.is_finished() {
                    finished_ids.push(k.clone());
                }
            }
            for k in finished_ids {
                lock.remove(&k);
            }
        }
        lock.insert(job_id, job.clone());
        job
    }

    async fn get_status(&self, job_id: &str) -> Option<(String, usize, usize)> {
        let lock = self.jobs.lock().await;
        let job = lock.get(job_id)?;
        let status = job.status.lock().await.clone();
        let sent = job.words_sent.load(Ordering::Relaxed);
        Some((status, sent, job.total_words))
    }

    async fn cancel_job(job: &StreamJob) {
        job.handle.abort();
        *job.status.lock().await = "aborted".to_string();
        *job.result.lock().await = Some(Err("Aborted".to_string()));
        job.done_notify.notify_waiters();
    }

    async fn abort_job(&self, job_id: &str) -> bool {
        let removed = self.jobs.lock().await.remove(job_id);
        if let Some(job) = removed {
            Self::cancel_job(&job).await;
            true
        } else {
            false
        }
    }

    async fn abort_channel_jobs(&self, channel: u8) {
        let matching: Vec<Arc<StreamJob>> = {
            let lock = self.jobs.lock().await;
            lock.values()
                .filter(|j| j.channel == channel && !j.handle.is_finished())
                .cloned()
                .collect()
        };
        for job in matching {
            Self::cancel_job(&job).await;
        }
    }
}

// -----------------------------------------------------------------------------
// MCP Parameter & Return Structures
// -----------------------------------------------------------------------------

#[derive(Serialize, Deserialize, JsonSchema)]
pub(crate) struct ChannelControlParams {
    /// Target scope: "all", "tx", or "rx" (mutually exclusive with `channels`; defaults to "all" if both omitted)
    scope: Option<String>,
    /// Explicit channel IDs (e.g. ["CH0", "CH1"], case-insensitive CH0..=CH11)
    channels: Option<Vec<String>>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub(crate) struct ChannelConfigItem {
    /// Channel ID ("CH0".."CH11", case-insensitive)
    channel: String,
    /// Channel direction: "tx", "rx", or "disabled"
    direction: String,
    /// High speed (100 kbps) if true, low speed (12.5 kbps) if false
    high_speed: bool,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub(crate) struct ConfigureChannelsParams {
    channels: Vec<ChannelConfigItem>,
    /// If true, activate configured TX/RX channels immediately; defaults to false (Paused)
    run: Option<bool>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub(crate) struct SendWordParams {
    /// Target channel ID ("CH0".."CH11", case-insensitive)
    channel: String,
    /// 8-bit octal ARINC 429 label (0..=255)
    label: u8,
    /// 19-bit ARINC 429 data word payload (0..=0x7FFFF)
    data: u32,
    /// Source/Destination Identifier (0..=3)
    sdi: Option<u8>,
    /// Sign/Status Matrix (0..=3)
    ssm: Option<u8>,
    /// Parity mode: "odd", "even", or "none" (default: "odd")
    parity: Option<String>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub(crate) struct StreamSendParams {
    /// Target channel ID ("CH0".."CH11", case-insensitive)
    channel: String,
    /// List of 32-bit ARINC 429 words to stream
    words: Vec<u32>,
    /// Transmission rate in Hz (default: 2770 for full 100k line rate)
    rate_hz: Option<u32>,
    /// Synchronous completion timeout in milliseconds (default: 5000 ms)
    timeout_ms: Option<u64>,
    /// If true, returns background job_id immediately without waiting
    async_mode: Option<bool>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub(crate) struct StreamStatusParams {
    /// Background streaming job ID returned by pico429_stream_send
    job_id: String,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub(crate) struct AbortStreamParams {
    /// Channel ID to purge and halt ("CH0".."CH11")
    channel: String,
    /// Optional job_id to cancel
    job_id: Option<String>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub(crate) struct FetchTelemetryParams {
    /// Channel ID ("CH0".."CH11")
    channel: String,
    /// Maximum count of words to return (default: 100)
    limit: Option<usize>,
    /// Optional octal label filter (0..=255)
    label_filter: Option<u8>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub(crate) struct GetLatestLabelsParams {
    /// Channel ID ("CH0".."CH11")
    channel: String,
    /// Optional list of octal labels to inspect (e.g. [0o310, 0o270]). Returns all active if omitted.
    labels: Option<Vec<u8>>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub(crate) struct RunBitParams {
    /// Transmit channel ID ("CH0".."CH11")
    tx_channel: String,
    /// Receive loopback channel ID ("CH0".."CH11")
    rx_channel: String,
    /// Number of test words to transmit and verify (default: 1000)
    count: Option<u32>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct TelemetryWord {
    seq_num: u16,
    channel: String,
    label_octal: u8,
    label_str: String,
    raw_word: u32,
    data: u32,
    sdi: u8,
    ssm: u8,
    parity_ok: bool,
    timestamp_us: u32,
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct McpLabelValue {
    channel: String,
    label_octal: u8,
    label_str: String,
    raw_word: u32,
    data: u32,
    sdi: u8,
    ssm: u8,
    parity_ok: bool,
    timestamp_us: u32,
}

impl From<CvtLabelValue> for McpLabelValue {
    fn from(v: CvtLabelValue) -> Self {
        Self {
            channel: format_channel_id(v.channel),
            label_octal: v.label_octal,
            label_str: v.label_str,
            raw_word: v.raw_word,
            data: v.data,
            sdi: v.sdi,
            ssm: v.ssm,
            parity_ok: v.parity_ok,
            timestamp_us: v.timestamp_us,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum McpTarget {
    ScopeAll,
    ScopeTx,
    ScopeRx,
    Explicit(u16),
}

fn parse_mcp_direction(s: &str) -> Result<ChannelDirectionCfg, String> {
    match s.to_ascii_lowercase().as_str() {
        "tx" => Ok(ChannelDirectionCfg::Tx),
        "rx" => Ok(ChannelDirectionCfg::Rx),
        "disabled" => Ok(ChannelDirectionCfg::Disabled),
        other => Err(format!(
            "Invalid direction '{}' (expected 'tx', 'rx', or 'disabled')",
            other
        )),
    }
}

fn parse_mcp_target(p: &ChannelControlParams) -> Result<McpTarget, String> {
    match (&p.scope, &p.channels) {
        (Some(_), Some(_)) => {
            Err("Parameters 'scope' and 'channels' are mutually exclusive".to_string())
        }
        (None, Some(list)) => {
            if list.is_empty() {
                return Err("Parameter 'channels' cannot be an empty array".to_string());
            }
            let mut mask = 0u16;
            for item in list {
                let ch = parse_channel_id(item).map_err(|e| e.to_string())?;
                mask |= 1u16 << ch;
            }
            Ok(McpTarget::Explicit(mask))
        }
        (Some(scope), None) => match scope.to_ascii_lowercase().as_str() {
            "all" => Ok(McpTarget::ScopeAll),
            "tx" => Ok(McpTarget::ScopeTx),
            "rx" => Ok(McpTarget::ScopeRx),
            other => Err(format!(
                "Invalid scope '{}' (expected 'all', 'tx', or 'rx')",
                other
            )),
        },
        (None, None) => Ok(McpTarget::ScopeAll),
    }
}

fn validate_configure_batch(
    params: &ConfigureChannelsParams,
) -> Result<Vec<(u8, ChannelDirectionCfg, bool)>, String> {
    if params.channels.is_empty() {
        return Err("Parameter 'channels' cannot be empty".to_string());
    }
    let mut parsed = Vec::with_capacity(params.channels.len());
    let mut has_non_disabled = false;
    for item in &params.channels {
        let ch = parse_channel_id(&item.channel).map_err(|e| e.to_string())?;
        let dir = parse_mcp_direction(&item.direction)?;
        if dir != ChannelDirectionCfg::Disabled {
            has_non_disabled = true;
        }
        parsed.push((ch, dir, item.high_speed));
    }
    if params.run.unwrap_or(false) && !has_non_disabled {
        return Err("Cannot specify run=true when all channels are disabled".to_string());
    }
    Ok(parsed)
}

fn format_stream_completed(sent: usize, elapsed: Duration) -> String {
    serde_json::to_string(&serde_json::json!({
        "status": "completed",
        "words_sent": sent,
        "elapsed_ms": elapsed.as_millis(),
        "rate_achieved_hz": if elapsed.as_secs_f64() > 0.0 {
            sent as f64 / elapsed.as_secs_f64()
        } else {
            0.0
        },
    }))
    .unwrap()
}

// -----------------------------------------------------------------------------
// MCP Server Implementation
// -----------------------------------------------------------------------------

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Pico429McpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }
}

#[derive(Clone)]
pub(crate) struct Pico429McpServer {
    tool_router: ToolRouter<Self>,
    dev: Arc<DeviceManager>,
    jobs: Arc<StreamJobManager>,
}

impl Pico429McpServer {
    fn new(dev: Arc<DeviceManager>) -> Self {
        Self {
            tool_router: Self::tool_router(),
            dev,
            jobs: Arc::new(StreamJobManager::new()),
        }
    }

    async fn abort_jobs_for_mask(&self, mask: u16) {
        for ch in 0..CHANNEL_COUNT as u8 {
            if (mask & (1u16 << ch)) != 0 {
                self.jobs.abort_channel_jobs(ch).await;
            }
        }
    }

    async fn resolve_mcp_mask(
        &self,
        target: McpTarget,
        exclude_disabled: bool,
        reject_explicit_disabled: bool,
    ) -> Result<Option<u16>, String> {
        match target {
            McpTarget::Explicit(m) if !reject_explicit_disabled => Ok(Some(m)),
            McpTarget::Explicit(m) => {
                let status = self.dev.query_status().await.map_err(|e| e.to_string())?;
                for ch in 0..CHANNEL_COUNT as u8 {
                    if (m & (1u16 << ch)) != 0
                        && status.channels[ch as usize].state == ChannelState::Disabled
                    {
                        return Err(format!(
                            "Channel CH{} is Disabled; configure it before running",
                            ch
                        ));
                    }
                }
                Ok(Some(m))
            }
            McpTarget::ScopeAll | McpTarget::ScopeTx | McpTarget::ScopeRx => {
                let status = self.dev.query_status().await.map_err(|e| e.to_string())?;
                let mut m = 0u16;
                for (ch, info) in status.channels.iter().enumerate() {
                    if exclude_disabled && info.state == ChannelState::Disabled {
                        continue;
                    }
                    let matches = match target {
                        McpTarget::ScopeAll => true,
                        McpTarget::ScopeTx => info.direction == ChannelDirectionCfg::Tx,
                        McpTarget::ScopeRx => info.direction == ChannelDirectionCfg::Rx,
                        McpTarget::Explicit(_) => false,
                    };
                    if matches {
                        m |= 1u16 << ch;
                    }
                }
                Ok(if m == 0 { None } else { Some(m) })
            }
        }
    }
}

#[tool_router(router = tool_router)]
impl Pico429McpServer {
    #[tool(
        name = "pico429_get_status",
        description = "Query device status, hardware echo, port, and 12-channel states (active/paused/disabled), direction, speed, filter flag, and buffer metrics"
    )]
    async fn pico429_get_status(&self) -> Result<String, String> {
        let ping = self.dev.ping().await.map_err(|e| e.to_string())?;
        let status = self.dev.query_status().await.map_err(|e| e.to_string())?;

        let mut ch_list = Vec::with_capacity(CHANNEL_COUNT);
        for (ch, info) in status.channels.iter().enumerate() {
            let stats = self.dev.ring_buffers().stats(ch as u8);
            let mut obj = serde_json::json!({
                "channel": format_channel_id(ch as u8),
                "state": info.state,
                "direction": match info.direction {
                    ChannelDirectionCfg::Disabled => "disabled",
                    ChannelDirectionCfg::Tx => "tx",
                    ChannelDirectionCfg::Rx => "rx",
                },
                "speed": if info.high_speed { "high" } else { "low" },
                "filter": if info.is_masked { "masked" } else { "all" },
                "received_frames": stats.total_received,
                "dropped_overwrites": stats.dropped_overwrites,
                "parity_errors": stats.parity_errors,
            });
            if info.direction == ChannelDirectionCfg::Tx {
                obj["tx_mode"] = serde_json::json!(if info.is_cyclic { "cyclic" } else { "free" });
                if info.is_cyclic {
                    let (slots, _) = self
                        .dev
                        .query_cyclic_channel(ch as u8)
                        .await
                        .map_err(|e| e.to_string())?;
                    obj["cyclic_slots"] = serde_json::json!(slots);
                }
            }
            ch_list.push(obj);
        }

        let result = serde_json::json!({
            "status": "connected",
            "port": self.dev.port_name(),
            "hardware_ping_echo": format!("0x{:08X}", ping),
            "channels": ch_list,
        });

        serde_json::to_string_pretty(&result).map_err(|e| e.to_string())
    }

    #[tool(
        name = "pico429_run_channels",
        description = "Activate Paused channels into Active state by scope ('all'/'tx'/'rx') or explicit channel list (['CH0', ...])"
    )]
    async fn pico429_run_channels(
        &self,
        Parameters(p): Parameters<ChannelControlParams>,
    ) -> Result<String, String> {
        let target = parse_mcp_target(&p)?;
        let Some(mask) = self.resolve_mcp_mask(target, true, true).await? else {
            return Ok(
                "No configured non-Disabled channels matched the requested scope.".to_string(),
            );
        };

        self.dev
            .run_channels(mask)
            .await
            .map_err(|e| e.to_string())?;
        Ok(format!("Activated channels (mask 0x{:03X})", mask))
    }

    #[tool(
        name = "pico429_stop_channels",
        description = "Stop Active channels, immediately purge TX queues, and return to Paused while preserving config"
    )]
    async fn pico429_stop_channels(
        &self,
        Parameters(p): Parameters<ChannelControlParams>,
    ) -> Result<String, String> {
        let target = parse_mcp_target(&p)?;
        let Some(mask) = self.resolve_mcp_mask(target, true, false).await? else {
            return Ok("No configured channels matched the requested scope.".to_string());
        };

        self.abort_jobs_for_mask(mask).await;
        self.dev
            .stop_channels(mask)
            .await
            .map_err(|e| e.to_string())?;
        Ok(format!(
            "Stopped channels into Paused (mask 0x{:03X})",
            mask
        ))
    }

    #[tool(
        name = "pico429_reset_channels",
        description = "Reset channels back to Disabled state and clear pass_mask to accept all"
    )]
    async fn pico429_reset_channels(
        &self,
        Parameters(p): Parameters<ChannelControlParams>,
    ) -> Result<String, String> {
        let target = parse_mcp_target(&p)?;
        let Some(mask) = self.resolve_mcp_mask(target, false, false).await? else {
            return Ok("No matching channels found for the requested scope.".to_string());
        };

        self.abort_jobs_for_mask(mask).await;
        self.dev
            .reset_channels(mask)
            .await
            .map_err(|e| e.to_string())?;
        Ok(format!("Reset channels to Disabled (mask 0x{:03X})", mask))
    }

    #[tool(
        name = "pico429_configure_channels",
        description = "Configure direction (tx/rx/disabled) and speed (100k/12.5k) for channels CH0..=CH11; defaults to Paused unless run=true"
    )]
    async fn pico429_configure_channels(
        &self,
        Parameters(params): Parameters<ConfigureChannelsParams>,
    ) -> Result<String, String> {
        let parsed = validate_configure_batch(&params)?;
        let run = params.run.unwrap_or(false);

        for &(ch, _, _) in &parsed {
            self.jobs.abort_channel_jobs(ch).await;
        }
        for &(ch, dir, high_speed) in &parsed {
            self.dev
                .configure_channel(
                    ch,
                    dir,
                    high_speed,
                    run && dir != ChannelDirectionCfg::Disabled,
                )
                .await
                .map_err(|e| e.to_string())?;
        }

        Ok(format!(
            "Successfully configured {} channels (state: {})",
            parsed.len(),
            if run { "Active" } else { "Paused" }
        ))
    }

    #[tool(
        name = "pico429_send_word",
        description = "Transmit a single validated ARINC 429 word on an Active TX channel (CH0..=CH11)"
    )]
    async fn pico429_send_word(
        &self,
        Parameters(p): Parameters<SendWordParams>,
    ) -> Result<String, String> {
        let ch = parse_channel_id(&p.channel).map_err(|e| e.to_string())?;
        let raw = encode_word(
            p.label,
            p.data,
            p.sdi.unwrap_or(0),
            p.ssm.unwrap_or(0),
            p.parity.as_deref().unwrap_or("odd"),
        )
        .map_err(|e| e.to_string())?;

        self.dev
            .send_word(ch, raw)
            .await
            .map_err(|e| e.to_string())?;
        Ok(format!(
            "Word 0x{:08X} (Label 0o{:03o}, Data 0x{:X}) transmitted on CH{}",
            raw, p.label, p.data, ch
        ))
    }

    #[tool(
        name = "pico429_stream_send",
        description = "Inject a stream of ARINC 429 words on an Active TX channel (CH0..=CH11) using credit-paced batching"
    )]
    async fn pico429_stream_send(
        &self,
        Parameters(p): Parameters<StreamSendParams>,
    ) -> Result<String, String> {
        let ch = parse_channel_id(&p.channel).map_err(|e| e.to_string())?;
        let rate = p.rate_hz.unwrap_or(ArincSpeed::High100k.line_rate_hz());
        let timeout_ms = p.timeout_ms.unwrap_or(5000);
        let async_mode = p.async_mode.unwrap_or(false);

        let start = std::time::Instant::now();
        let job = self
            .jobs
            .start_job(ch, p.words, rate, self.dev.clone())
            .await;

        if async_mode {
            return Ok(serde_json::to_string(&serde_json::json!({
                "job_id": job.id,
                "status": "started",
            }))
            .unwrap());
        }

        let notified = job.done_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        if let Some(res) = job.result.lock().await.clone() {
            return res.map(|sent| format_stream_completed(sent, start.elapsed()));
        }

        match tokio::time::timeout(Duration::from_millis(timeout_ms), notified).await {
            Ok(()) => {
                let res = job
                    .result
                    .lock()
                    .await
                    .clone()
                    .unwrap_or_else(|| Err("Stream job ended without result".to_string()));
                res.map(|sent| format_stream_completed(sent, start.elapsed()))
            }
            Err(_) => Ok(serde_json::to_string(&serde_json::json!({
                "job_id": job.id,
                "status": "running_in_background",
                "words_sent": job.words_sent.load(Ordering::Relaxed),
                "total_words": job.total_words,
                "note": format!("Execution exceeded {}ms timeout and continues in background without duplication", timeout_ms),
            }))
            .unwrap()),
        }
    }

    #[tool(
        name = "pico429_stream_status",
        description = "Query progress, words sent, and backpressure metrics of a background streaming job"
    )]
    async fn pico429_stream_status(
        &self,
        Parameters(p): Parameters<StreamStatusParams>,
    ) -> Result<String, String> {
        if let Some((status, sent, total)) = self.jobs.get_status(&p.job_id).await {
            Ok(serde_json::to_string(&serde_json::json!({
                "job_id": p.job_id,
                "status": status,
                "words_sent": sent,
                "total_words": total,
                "progress_percent": if total > 0 { (sent as f64 / total as f64) * 100.0 } else { 0.0 },
            })).unwrap())
        } else {
            Err(format!("Job ID '{}' not found", p.job_id))
        }
    }

    #[tool(
        name = "pico429_abort_stream",
        description = "Purge channel FIFO in firmware immediately via ABORT_TX on CH0..=CH11, halt pending host stream, and reset flow control credits"
    )]
    async fn pico429_abort_stream(
        &self,
        Parameters(p): Parameters<AbortStreamParams>,
    ) -> Result<String, String> {
        let ch = parse_channel_id(&p.channel).map_err(|e| e.to_string())?;
        if let Some(job_id) = &p.job_id {
            self.jobs.abort_job(job_id).await;
        }
        self.jobs.abort_channel_jobs(ch).await;
        self.dev.abort_stream(ch).await.map_err(|e| e.to_string())?;
        Ok(format!(
            "Stream on CH{} successfully aborted and purged",
            ch
        ))
    }

    #[tool(
        name = "pico429_fetch_telemetry",
        description = "Fetch recent decoded ARINC 429 telemetry for CH0..=CH11 from the in-memory bounded ring buffer"
    )]
    async fn pico429_fetch_telemetry(
        &self,
        Parameters(p): Parameters<FetchTelemetryParams>,
    ) -> Result<String, String> {
        let ch = parse_channel_id(&p.channel).map_err(|e| e.to_string())?;
        let limit = p.limit.unwrap_or(100);
        let frames = self.dev.ring_buffers().fetch(ch, limit, p.label_filter);

        let words: Vec<TelemetryWord> = frames
            .into_iter()
            .map(|f| {
                let word = ArincWord::from_raw(f.raw_word());
                let label = word.label().to_octal();
                TelemetryWord {
                    seq_num: f.seq_num,
                    channel: format_channel_id(f.channel),
                    label_octal: label,
                    label_str: format!("{:03o}", label),
                    raw_word: f.raw_word(),
                    data: word.data(),
                    sdi: word.sdi(),
                    ssm: word.ssm(),
                    parity_ok: word.is_parity_valid(),
                    timestamp_us: f.timestamp_us(),
                }
            })
            .collect();

        serde_json::to_string_pretty(&words).map_err(|e| e.to_string())
    }

    #[tool(
        name = "pico429_get_latest_labels",
        description = "Fetch latest received values for specified labels on CH0..=CH11 directly from host Current Value Table (CVT)"
    )]
    async fn pico429_get_latest_labels(
        &self,
        Parameters(p): Parameters<GetLatestLabelsParams>,
    ) -> Result<String, String> {
        let ch = parse_channel_id(&p.channel).map_err(|e| e.to_string())?;
        let values: Vec<McpLabelValue> = self
            .dev
            .cvt()
            .get_labels(ch, p.labels.as_deref())
            .into_iter()
            .map(McpLabelValue::from)
            .collect();
        serde_json::to_string_pretty(&values).map_err(|e| e.to_string())
    }

    #[tool(
        name = "pico429_run_bit",
        description = "Run an autonomous hardware loopback Built-In Test (BIT) between two channels (CH0..=CH11), resetting RX pass_mask and activating only the test pair"
    )]
    async fn pico429_run_bit(
        &self,
        Parameters(p): Parameters<RunBitParams>,
    ) -> Result<String, String> {
        let tx_ch = parse_channel_id(&p.tx_channel).map_err(|e| e.to_string())?;
        let rx_ch = parse_channel_id(&p.rx_channel).map_err(|e| e.to_string())?;
        if tx_ch == rx_ch {
            return Err(format!(
                "tx_channel and rx_channel cannot be the same (CH{})",
                tx_ch
            ));
        }

        self.jobs.abort_channel_jobs(tx_ch).await;
        let pair_mask = (1u16 << tx_ch) | (1u16 << rx_ch);
        self.dev
            .stop_channels(pair_mask)
            .await
            .map_err(|e| e.to_string())?;

        let count = p.count.unwrap_or(1000);
        self.dev
            .configure_channel(tx_ch, ChannelDirectionCfg::Tx, true, false)
            .await
            .map_err(|e| e.to_string())?;
        self.dev
            .configure_channel(rx_ch, ChannelDirectionCfg::Rx, true, false)
            .await
            .map_err(|e| e.to_string())?;
        self.dev
            .reset_pass_mask(rx_ch)
            .await
            .map_err(|e| e.to_string())?;
        self.dev
            .run_channels(pair_mask)
            .await
            .map_err(|e| e.to_string())?;

        let test_label = 0o270;
        let mut words = Vec::with_capacity(count as usize);
        for i in 0..count {
            let raw =
                encode_word(test_label, i & 0x7FFFF, 0, 0, "odd").map_err(|e| e.to_string())?;
            words.push(raw);
        }

        let report = self
            .dev
            .run_loopback_bulk_stream(
                tx_ch,
                rx_ch,
                &words,
                ArincSpeed::High100k.line_rate_hz(),
                Duration::from_millis(500),
            )
            .await
            .map_err(|e| e.to_string())?;

        let expected_len = count as usize;
        let passed = report.lagged == 0
            && report.received_len == expected_len
            && report.exact_matches == expected_len
            && report.parity_ok == expected_len;
        let parity_pct = if report.received_len > 0 {
            format!(
                "{:.2}%",
                (report.parity_ok as f64 / report.received_len as f64) * 100.0
            )
        } else {
            "0.00%".to_string()
        };

        let result = serde_json::json!({
            "test": "hardware_loopback_bit",
            "tx_channel": format_channel_id(tx_ch),
            "rx_channel": format_channel_id(rx_ch),
            "passed": passed,
            "words_sent": count,
            "words_received": report.received_len,
            "exact_matches": report.exact_matches,
            "lagged_frames": report.lagged,
            "elapsed_ms": report.elapsed.as_millis(),
            "rate_words_per_sec": if report.elapsed.as_secs_f64() > 0.0 {
                count as f64 / report.elapsed.as_secs_f64()
            } else {
                0.0
            },
            "parity_accuracy": parity_pct,
        });

        serde_json::to_string_pretty(&result).map_err(|e| e.to_string())
    }
}

pub(crate) async fn run_mcp_server(dev: Arc<DeviceManager>) -> Result<()> {
    let server = Pico429McpServer::new(dev);
    let running = server.serve(rmcp::transport::stdio()).await?;
    running.waiting().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mcp_target_and_configure_batch_validation() {
        assert_eq!(
            parse_mcp_target(&ChannelControlParams {
                scope: None,
                channels: None,
            })
            .unwrap(),
            McpTarget::ScopeAll
        );
        assert_eq!(
            parse_mcp_target(&ChannelControlParams {
                scope: Some("TX".to_string()),
                channels: None,
            })
            .unwrap(),
            McpTarget::ScopeTx
        );
        assert_eq!(
            parse_mcp_target(&ChannelControlParams {
                scope: None,
                channels: Some(vec!["ch0".to_string(), "CH11".to_string()]),
            })
            .unwrap(),
            McpTarget::Explicit((1 << 0) | (1 << 11))
        );

        assert!(
            parse_mcp_target(&ChannelControlParams {
                scope: Some("all".to_string()),
                channels: Some(vec!["CH0".to_string()]),
            })
            .is_err()
        );
        assert!(
            parse_mcp_target(&ChannelControlParams {
                scope: None,
                channels: Some(vec![]),
            })
            .is_err()
        );
        assert!(
            parse_mcp_target(&ChannelControlParams {
                scope: Some("invalid".to_string()),
                channels: None,
            })
            .is_err()
        );
        assert!(
            parse_mcp_target(&ChannelControlParams {
                scope: None,
                channels: Some(vec!["0".to_string()]),
            })
            .is_err()
        );

        // validate_configure_batch catches invalid direction and all-disabled + run=true
        assert!(
            validate_configure_batch(&ConfigureChannelsParams {
                channels: vec![ChannelConfigItem {
                    channel: "CH0".to_string(),
                    direction: "bogus".to_string(),
                    high_speed: true,
                }],
                run: None,
            })
            .is_err()
        );
        assert!(
            validate_configure_batch(&ConfigureChannelsParams {
                channels: vec![ChannelConfigItem {
                    channel: "CH0".to_string(),
                    direction: "disabled".to_string(),
                    high_speed: true,
                }],
                run: Some(true),
            })
            .is_err()
        );

        let batch = validate_configure_batch(&ConfigureChannelsParams {
            channels: vec![
                ChannelConfigItem {
                    channel: "ch0".to_string(),
                    direction: "TX".to_string(),
                    high_speed: true,
                },
                ChannelConfigItem {
                    channel: "CH1".to_string(),
                    direction: "disabled".to_string(),
                    high_speed: false,
                },
            ],
            run: Some(true),
        })
        .unwrap();
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[0], (0, ChannelDirectionCfg::Tx, true));
        assert_eq!(batch[1], (1, ChannelDirectionCfg::Disabled, false));
    }

    #[test]
    fn test_mcp_dto_channel_string_serialization() {
        let dto = McpLabelValue::from(CvtLabelValue {
            channel: 11,
            label_octal: 0o310,
            label_str: "310".to_string(),
            raw_word: 0xE048_D013,
            data: 0x1234,
            sdi: 0,
            ssm: 3,
            parity_ok: true,
            timestamp_us: 42,
        });
        let json = serde_json::to_value(&dto).unwrap();
        assert_eq!(json["channel"], "CH11");
    }

    #[tokio::test]
    async fn test_mcp_stream_timeout_continues_without_duplication() {
        let mgr = StreamJobManager::new();
        let total_dispatched = Arc::new(AtomicUsize::new(0));
        let dispatched_clone = total_dispatched.clone();

        let job = mgr
            .spawn_task(0, 10, move |progress| async move {
                for _ in 0..10 {
                    tokio::time::sleep(Duration::from_millis(15)).await;
                    dispatched_clone.fetch_add(1, Ordering::SeqCst);
                    progress.fetch_add(1, Ordering::SeqCst);
                }
                Ok(10)
            })
            .await;

        let notified = job.done_notify.notified();
        tokio::pin!(notified);
        let wait_res = tokio::time::timeout(Duration::from_millis(40), notified).await;
        assert!(
            wait_res.is_err(),
            "Sync wait should time out while job continues"
        );

        let (status_mid, sent_mid, total_mid) = mgr.get_status(&job.id).await.unwrap();
        assert_eq!(status_mid, "running");
        assert_eq!(total_mid, 10);
        assert!(sent_mid > 0 && sent_mid < 10);

        job.done_notify.notified().await;
        let (status_end, sent_end, _) = mgr.get_status(&job.id).await.unwrap();
        assert_eq!(status_end, "completed");
        assert_eq!(sent_end, 10);
        assert_eq!(total_dispatched.load(Ordering::SeqCst), 10);
    }
}
