#[cfg(feature = "mcp")]
mod mcp;
mod profile;
#[cfg(test)]
mod streaming_tests;
#[cfg(any(feature = "mcp", test))]
mod telemetry;
mod transport;

#[cfg(feature = "mcp")]
use crate::mcp::run_mcp_server;
use crate::profile::{
    ChannelDirectionCfg, ParsedProfile, parse_channel_id, parse_octal_label, parse_raw_u32,
    parse_speed_keyword,
};
use crate::transport::DeviceManager;
use crate::transport::device::{ChannelState, ChannelStatusInfo};
use anyhow::{Context, Result, anyhow};
use arinc429_core::baud::ArincSpeed;
use arinc429_core::protocol::CHANNEL_COUNT;
use arinc429_core::word::{ArincWord, encode_word};
use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;
use std::time::Duration;

#[derive(Parser, Debug)]
#[command(
    name = "pico429",
    about = "Pure Rust high-throughput host & native MCP server for Pico-429"
)]
struct Cli {
    /// Serial port path (e.g. COM3, COM5, or /dev/ttyACM0). Auto-detected if omitted.
    #[arg(short, long, global = true)]
    port: Option<String>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Query device hardware status and per-channel states (defaults to all 12 channels)
    Status(TargetArgs),
    /// Activate configured channels onto the physical ARINC 429 bus
    Run(TargetArgs),
    /// Halt channels, purge pending TX queues, and return to Paused while preserving config
    Stop(TargetArgs),
    /// Clear channels back to Disabled state and reset pass_mask to accept all
    Reset(TargetArgs),
    /// Configure one or more channels (defaults to Paused unless --run is passed)
    Set(SetArgs),
    /// Apply a declarative TOML configuration (activates non-Disabled channels unless --paused is passed)
    Apply(ApplyArgs),
    /// Transmit one or more ARINC 429 words on an Active FreeTx channel
    Send(SendArgs),
    /// Hot-update a cyclic slot's 32-bit ARINC 429 word without interrupting transmission
    Update(UpdateArgs),
    /// Real-time live ARINC 429 bus telemetry listener
    Listen(ListenArgs),
    /// Execute hardware loopback Built-In Test (BIT) with 8 standard avionics vectors
    Bit(BitArgs),
    /// Run native Model Context Protocol (MCP) server
    #[cfg(feature = "mcp")]
    Mcp {
        #[command(subcommand)]
        cmd: McpCommands,
    },
    /// Reboot device into RP2350 USB BOOTSEL flashing mode
    Bootsel,
}

#[cfg(feature = "mcp")]
#[derive(Subcommand, Debug)]
enum McpCommands {
    /// Run MCP server over stdio for AI coding agents
    Serve,
}

#[derive(Args, Debug)]
struct TargetArgs {
    /// Optional target selector: omit for all, 'tx'/'rx' for role filter, or CH0..=CH11 list
    #[arg(value_name = "TARGET")]
    targets: Vec<String>,
}

#[derive(Args, Debug)]
struct SetArgs {
    /// Positional syntax: <CHx...> <tx|rx|disabled> [high|low]
    #[arg(required = true, value_name = "ARGS")]
    args: Vec<String>,
    /// Activate configured channels immediately into Active state
    #[arg(long)]
    run: bool,
}

#[derive(Args, Debug)]
struct ApplyArgs {
    /// Path to TOML profile file (e.g. profiles/cyclic_bench.toml)
    path: PathBuf,
    /// Apply configuration in Paused state without activating channels onto the bus
    #[arg(long, alias = "no-run")]
    paused: bool,
}

#[derive(Args, Debug)]
struct PayloadArgs {
    /// Raw 32-bit ARINC 429 word (hex e.g. 0xE048D013 or decimal)
    #[arg(
        long,
        required_unless_present = "label",
        conflicts_with_all = ["label", "data", "sdi", "ssm", "parity"]
    )]
    raw: Option<String>,
    /// ARINC 429 label in octal (0o000..=0o377 or 0..377)
    #[arg(short, long, required_unless_present = "raw", requires = "data")]
    label: Option<String>,
    /// 19-bit data payload (hex e.g. 0x1234 or decimal)
    #[arg(short, long, requires = "label")]
    data: Option<String>,
    /// 2-bit SDI (0..3, defaults to 0 in semantic mode)
    #[arg(long, requires = "label")]
    sdi: Option<u8>,
    /// 2-bit SSM (0..3, defaults to 0 in semantic mode)
    #[arg(long, requires = "label")]
    ssm: Option<u8>,
    /// Parity mode: "odd", "even", or "none" (defaults to "odd" in semantic mode)
    #[arg(long, requires = "label")]
    parity: Option<String>,
}

#[derive(Args, Debug)]
struct SendArgs {
    /// Target channel ID (CH0..=CH11)
    #[arg(short, long)]
    channel: String,
    #[command(flatten)]
    payload: PayloadArgs,
    /// Total count of words to transmit (>= 1)
    #[arg(short = 'n', long, default_value_t = 1)]
    count: usize,
    /// Optional pacing rate in Hz (only applies when count > 1; defaults to channel hardware line rate)
    #[arg(long)]
    rate: Option<u32>,
}

#[derive(Args, Debug)]
struct UpdateArgs {
    /// Target channel ID (CH0..=CH11, must be in CyclicTx mode)
    #[arg(short, long)]
    channel: String,
    /// 0-based cyclic slot index (0..=127, matching TOML declaration order)
    #[arg(long, value_parser = clap::value_parser!(u8).range(..128))]
    slot: u8,
    #[command(flatten)]
    payload: PayloadArgs,
}

#[derive(Args, Debug)]
struct ListenArgs {
    /// Optional channel filter (CH0..=CH11). Listens to all channels if omitted.
    #[arg(short, long)]
    channel: Option<String>,
    /// Optional maximum frame count to capture before stopping
    #[arg(short = 'n', long)]
    count: Option<usize>,
    /// Optional timeout in seconds
    #[arg(short, long)]
    timeout: Option<f64>,
}

#[derive(Args, Debug)]
struct BitArgs {
    /// Transmit channel ID (CH0..=CH11)
    #[arg(long, default_value = "CH0")]
    tx: String,
    /// Receive loopback channel ID (CH0..=CH11)
    #[arg(long, default_value = "CH1")]
    rx: String,
    /// Bus speed: "high" (100k) or "low" (12.5k)
    #[arg(short, long, default_value = "high")]
    speed: String,
    /// Total test word count (first 8 are standard avionics benchmark vectors)
    #[arg(short, long, default_value_t = 8)]
    count: u32,
    /// Automatically configure TX/RX channels, reset RX pass_mask, and activate test pair
    #[arg(long, default_value_t = true)]
    auto_config: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RoleFilter {
    Tx,
    Rx,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetSelector {
    All,
    Role(RoleFilter),
    Explicit(u16),
}

fn resolve_target_selector(targets: &[String]) -> Result<TargetSelector> {
    if targets.is_empty() {
        return Ok(TargetSelector::All);
    }

    let mut role: Option<RoleFilter> = None;
    let mut mask = 0u16;

    for raw in targets {
        match raw.to_ascii_lowercase().as_str() {
            "tx" | "rx" => {
                let parsed_role = if raw.eq_ignore_ascii_case("tx") {
                    RoleFilter::Tx
                } else {
                    RoleFilter::Rx
                };
                if mask != 0 {
                    return Err(anyhow!(
                        "不允许在同一命令中混用角色关键词与通道号 '{}'",
                        raw
                    ));
                }
                if role.is_some() {
                    return Err(anyhow!(
                        "不允许同时指定多个角色关键词（如 'tx rx'），请单独指定或改用 CHx 列表"
                    ));
                }
                role = Some(parsed_role);
            }
            _ => {
                if role.is_some() {
                    return Err(anyhow!(
                        "不允许在同一命令中混用角色关键词与通道号 '{}'",
                        raw
                    ));
                }
                let ch = parse_channel_id(raw)?;
                mask |= 1u16 << ch;
            }
        }
    }

    if let Some(r) = role {
        Ok(TargetSelector::Role(r))
    } else {
        Ok(TargetSelector::Explicit(mask))
    }
}

fn parse_set_tokens(tokens: &[String], run: bool) -> Result<(Vec<u8>, ChannelDirectionCfg, bool)> {
    if tokens.len() < 2 {
        return Err(anyhow!(
            "参数不足：用法 `pico429 set <CHx...> <tx|rx|disabled> [high|low] [--run]`"
        ));
    }

    let mut end = tokens.len();
    let mut high_speed = true;
    let mut speed_explicit = false;
    if let Ok(hs) = parse_speed_keyword(&tokens[end - 1]) {
        high_speed = hs;
        speed_explicit = true;
        end -= 1;
    }

    if end < 2 {
        return Err(anyhow!(
            "缺少通道或方向参数：用法 `pico429 set <CHx...> <tx|rx|disabled> [high|low] [--run]`"
        ));
    }

    let dir = match tokens[end - 1].to_ascii_lowercase().as_str() {
        "tx" => ChannelDirectionCfg::Tx,
        "rx" => ChannelDirectionCfg::Rx,
        "disabled" => ChannelDirectionCfg::Disabled,
        other => {
            return Err(anyhow!(
                "非法方向 '{}'（仅支持 'tx'、'rx' 或 'disabled'）",
                other
            ));
        }
    };
    end -= 1;

    if dir == ChannelDirectionCfg::Disabled && (run || speed_explicit) {
        return Err(anyhow!(
            "设为 'disabled' 时不允许同时指定速率参数或 '--run'"
        ));
    }

    let mut seen = [false; CHANNEL_COUNT];
    let mut channels = Vec::new();
    for tok in &tokens[..end] {
        let ch = parse_channel_id(tok)?;
        if !seen[ch as usize] {
            seen[ch as usize] = true;
            channels.push(ch);
        }
    }
    if channels.is_empty() {
        return Err(anyhow!("至少需要指定一个通道 (CH0..=CH11)"));
    }

    Ok((channels, dir, high_speed))
}

fn select_mask_from_status(
    channels: &[ChannelStatusInfo; CHANNEL_COUNT],
    selector: TargetSelector,
    exclude_disabled: bool,
) -> Result<u16> {
    let mut mask = 0u16;
    match selector {
        TargetSelector::All => {
            for (ch, info) in channels.iter().enumerate() {
                if !exclude_disabled || info.state != ChannelState::Disabled {
                    mask |= 1u16 << ch;
                }
            }
        }
        TargetSelector::Role(role) => {
            let expected = match role {
                RoleFilter::Tx => ChannelDirectionCfg::Tx,
                RoleFilter::Rx => ChannelDirectionCfg::Rx,
            };
            for (ch, info) in channels.iter().enumerate() {
                if info.direction == expected
                    && (!exclude_disabled || info.state != ChannelState::Disabled)
                {
                    mask |= 1u16 << ch;
                }
            }
        }
        TargetSelector::Explicit(explicit_mask) => {
            if exclude_disabled {
                for (ch, info) in channels.iter().enumerate() {
                    if (explicit_mask & (1u16 << ch)) != 0 && info.state == ChannelState::Disabled {
                        return Err(anyhow!(
                            "通道 CH{} 处于 Disabled 状态，无法激活；请先执行 `pico429 set CH{} <tx|rx>`",
                            ch,
                            ch
                        ));
                    }
                }
            }
            mask = explicit_mask;
        }
    }
    Ok(mask)
}

fn resolve_payload_word(payload: &PayloadArgs) -> Result<u32> {
    if let Some(ref raw) = payload.raw {
        return parse_raw_u32(raw);
    }
    let label_str = payload
        .label
        .as_deref()
        .ok_or_else(|| anyhow!("必须提供 --raw 或 --label + --data"))?;
    let data_str = payload
        .data
        .as_deref()
        .ok_or_else(|| anyhow!("必须提供 --data"))?;
    let label_octal = parse_octal_label(label_str)?;
    let data_val = parse_raw_u32(data_str)?;
    let sdi = payload.sdi.unwrap_or(0);
    let ssm = payload.ssm.unwrap_or(0);
    let parity = payload.parity.as_deref().unwrap_or("odd");

    encode_word(label_octal, data_val, sdi, ssm, parity).context("Failed to encode ARINC word")
}

fn print_channel_table(
    channels: &[ChannelStatusInfo; CHANNEL_COUNT],
    mask: u16,
    cyclic_slots: &[Option<u8>; CHANNEL_COUNT],
) {
    println!("  CH   | State    | Direction | Speed     | Mode / Filter");
    println!("  -----+----------+-----------+-----------+-------------------");
    for (ch, info) in channels.iter().enumerate() {
        if (mask & (1u16 << ch)) == 0 {
            continue;
        }
        let state_str = match info.state {
            ChannelState::Disabled => "Disabled",
            ChannelState::Paused => "Paused  ",
            ChannelState::Active => "Active  ",
        };
        let dir_str = match info.direction {
            ChannelDirectionCfg::Disabled => "--       ",
            ChannelDirectionCfg::Tx => "TX       ",
            ChannelDirectionCfg::Rx => "RX       ",
        };
        let speed_str = if info.state == ChannelState::Disabled {
            "--       "
        } else if info.high_speed {
            "100 kbps "
        } else {
            "12.5 kbps"
        };
        let mode_str = match info.direction {
            ChannelDirectionCfg::Rx => {
                if info.is_masked {
                    "MASKED".to_string()
                } else {
                    "ALL".to_string()
                }
            }
            ChannelDirectionCfg::Tx => {
                if info.is_cyclic {
                    format!("Cyclic ({} slots)", cyclic_slots[ch].unwrap_or(0))
                } else {
                    "Free".to_string()
                }
            }
            ChannelDirectionCfg::Disabled => "--".to_string(),
        };
        println!(
            "  CH{:<2} | {} | {} | {} | {}",
            ch, state_str, dir_str, speed_str, mode_str
        );
    }
}

const BIT_VECTORS: &[(u8, u8, u32, u8, u32, &str)] = &[
    (0o310, 0, 0x01234, 3, 0xE048D013, "高度基准字 (Altitude)"),
    (0o203, 1, 0x00567, 3, 0x60159DC1, "校正空速字 (Airspeed)"),
    (0o001, 2, 0x00001, 3, 0x60000680, "最小数值字 (Min Word)"),
    (0o377, 3, 0x7FFFF, 3, 0x7FFFFFFF, "全 1 满幅字 (All Ones)"),
    (0o156, 0, 0x00000, 0, 0x00000076, "全 0 极小子 (All Zeros)"),
    (
        0o114,
        1,
        0x55555,
        3,
        0xF5555532,
        "0x55 棋盘字 (Checkerboard 1)",
    ),
    (
        0o220,
        2,
        0x2AAAA,
        3,
        0xEAAAAA09,
        "0xAA 棋盘字 (Checkerboard 2)",
    ),
    (
        0o045,
        3,
        0x13579,
        1,
        0xA4D5E7A4,
        "混合工程字 (Mixed Engineering)",
    ),
];

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();

    match cli.command {
        #[cfg(feature = "mcp")]
        Commands::Mcp { cmd } => match cmd {
            McpCommands::Serve => {
                let dev = DeviceManager::connect(cli.port.as_deref()).await?;
                run_mcp_server(dev).await
            }
        },
        Commands::Bootsel => {
            let dev = DeviceManager::connect(cli.port.as_deref()).await?;
            dev.reboot_to_bootsel()
                .await
                .context("Failed to send REBOOT_TO_BOOTSEL command")?;
            println!("Device is rebooting into USB BOOTSEL mode...");
            Ok(())
        }
        Commands::Status(args) => {
            let selector = resolve_target_selector(&args.targets)?;
            let dev = DeviceManager::connect(cli.port.as_deref()).await?;
            let ping = dev.ping().await.context("Device ping failed")?;
            let status = dev.query_status().await.context("Query status failed")?;
            let mask = select_mask_from_status(&status.channels, selector, false)?;

            let mut active_cnt = 0usize;
            let mut paused_cnt = 0usize;
            let mut disabled_cnt = 0usize;
            for ch in &status.channels {
                match ch.state {
                    ChannelState::Active => active_cnt += 1,
                    ChannelState::Paused => paused_cnt += 1,
                    ChannelState::Disabled => disabled_cnt += 1,
                }
            }

            let mut cyclic_slots = [None; CHANNEL_COUNT];
            for (ch, info) in status.channels.iter().enumerate() {
                if (mask & (1u16 << ch)) != 0 && info.is_cyclic {
                    let (slots, _) = dev.query_cyclic_channel(ch as u8).await?;
                    cyclic_slots[ch] = Some(slots);
                }
            }

            println!(
                "================================================================================"
            );
            println!(
                " Pico-429 ARINC 429 Status Report (Port: {})",
                dev.port_name()
            );
            println!(
                "================================================================================"
            );
            println!("  Hardware Link : CONNECTED (Echo: 0x{:08X})", ping);
            println!(
                "  Channel State : Active: {} | Paused: {} | Disabled: {}",
                active_cnt, paused_cnt, disabled_cnt
            );
            println!();
            if mask == 0 {
                println!("  未匹配到符合条件的已配置通道。");
            } else {
                print_channel_table(&status.channels, mask, &cyclic_slots);
            }
            println!(
                "================================================================================"
            );
            Ok(())
        }
        Commands::Run(args) => {
            let selector = resolve_target_selector(&args.targets)?;
            let dev = DeviceManager::connect(cli.port.as_deref()).await?;
            let status = dev.query_status().await?;
            let mask = select_mask_from_status(&status.channels, selector, true)?;
            if mask == 0 {
                println!(
                    "没有可激活的已配置通道（请先执行 `pico429 set` 或 `pico429 apply <file.toml>`）。"
                );
                return Ok(());
            }
            dev.run_channels(mask).await?;
            println!("已激活通道掩码 0x{:03X} 进入 Active 状态。", mask);
            Ok(())
        }
        Commands::Stop(args) => {
            let selector = resolve_target_selector(&args.targets)?;
            let dev = DeviceManager::connect(cli.port.as_deref()).await?;
            let mask = match selector {
                TargetSelector::Explicit(m) => m,
                _ => {
                    let status = dev.query_status().await?;
                    select_mask_from_status(&status.channels, selector, true)?
                }
            };
            if mask == 0 {
                println!("没有需要暂停的目标通道。");
                return Ok(());
            }
            dev.stop_channels(mask).await?;
            println!(
                "已暂停通道掩码 0x{:03X} 并清空待发队列（状态: Paused）。",
                mask
            );
            Ok(())
        }
        Commands::Reset(args) => {
            let selector = resolve_target_selector(&args.targets)?;
            let dev = DeviceManager::connect(cli.port.as_deref()).await?;
            let mask = match selector {
                TargetSelector::Explicit(m) => m,
                _ => {
                    let status = dev.query_status().await?;
                    select_mask_from_status(&status.channels, selector, false)?
                }
            };
            if mask == 0 {
                println!("没有匹配的目标通道。");
                return Ok(());
            }
            dev.reset_channels(mask).await?;
            println!(
                "已重置通道掩码 0x{:03X} 为 Disabled 且恢复全放行 pass_mask。",
                mask
            );
            Ok(())
        }
        Commands::Set(args) => {
            let (channels, dir, high_speed) = parse_set_tokens(&args.args, args.run)?;
            let dev = DeviceManager::connect(cli.port.as_deref()).await?;
            for &ch in &channels {
                dev.configure_channel(ch, dir, high_speed, args.run).await?;
                let state_str = if dir == ChannelDirectionCfg::Disabled {
                    "Disabled"
                } else if args.run {
                    "Active"
                } else {
                    "Paused"
                };
                println!(
                    "CH{}: state={}, direction={:?}, speed={}",
                    ch,
                    state_str,
                    dir,
                    if dir == ChannelDirectionCfg::Disabled {
                        "--"
                    } else if high_speed {
                        "100 kbps"
                    } else {
                        "12.5 kbps"
                    }
                );
            }
            Ok(())
        }
        Commands::Apply(args) => {
            let parsed = ParsedProfile::from_file(&args.path)?;
            if let Some(ref desc) = parsed.description {
                println!("Applying profile '{}' ({:?})...", desc, args.path);
            } else {
                println!("Applying profile {:?}...", args.path);
            }
            let dev = DeviceManager::connect(cli.port.as_deref()).await?;
            let run = !args.paused;
            dev.apply_profile_toml(&parsed, run).await?;

            let mut non_disabled_mask = 0u16;
            for (ch, entry) in parsed.channels.iter().enumerate() {
                if entry.direction != ChannelDirectionCfg::Disabled {
                    non_disabled_mask |= 1u16 << ch;
                }
            }
            if non_disabled_mask == 0 {
                println!("Profile applied (all 12 channels are Disabled).");
            } else if run {
                println!(
                    "Profile applied and activated (Active mask: 0x{:03X}):",
                    non_disabled_mask
                );
            } else {
                println!(
                    "Profile applied in Paused state (mask: 0x{:03X}; run `pico429 run` to activate):",
                    non_disabled_mask
                );
            }
            for (ch, entry) in parsed.channels.iter().enumerate() {
                if entry.direction == ChannelDirectionCfg::Tx && !entry.cyclic.is_empty() {
                    println!(
                        "  CH{:<2} : TX {} | CyclicTx ({} slots, {:.2}% bus load)",
                        ch,
                        if entry.high_speed {
                            "100 kbps"
                        } else {
                            "12.5 kbps"
                        },
                        entry.cyclic.len(),
                        entry.cyclic_util_ppm as f64 / 10_000.0
                    );
                }
            }
            Ok(())
        }
        Commands::Send(args) => {
            if args.count == 0 {
                return Err(anyhow!("--count 不能为 0（至少发送 1 个字）"));
            }
            let channel = parse_channel_id(&args.channel)?;
            let raw_word = resolve_payload_word(&args.payload)?;
            let dev = DeviceManager::connect(cli.port.as_deref()).await?;

            if args.count == 1 {
                dev.send_word(channel, raw_word).await?;
                let word = ArincWord::from_raw(raw_word);
                println!("Transmitted ARINC 429 word on CH{}:", channel);
                println!("  Raw Word : 0x{:08X}", raw_word);
                println!("  Label    : 0o{:03o}", word.label().to_octal());
                println!("  SDI      : {}", word.sdi());
                println!("  Data     : 0x{:05X} ({})", word.data(), word.data());
                println!("  SSM      : {}", word.ssm());
                println!(
                    "  Parity   : {}",
                    if word.is_parity_valid() {
                        "odd-ok"
                    } else {
                        "raw/even"
                    }
                );
            } else {
                let rate_hz = args.rate.unwrap_or(0);
                println!(
                    "Streaming {} words on CH{} (Raw: 0x{:08X}, Rate: {})...",
                    args.count,
                    channel,
                    raw_word,
                    if rate_hz == 0 {
                        "line-rate".to_string()
                    } else {
                        format!("{} Hz", rate_hz)
                    }
                );
                let words = vec![raw_word; args.count];
                let start = std::time::Instant::now();
                let sent = dev.stream_words(channel, &words, rate_hz).await?;
                let elapsed = start.elapsed();

                println!(
                    "Stream complete: sent {} words in {:.2}s ({:.1} words/s)",
                    sent,
                    elapsed.as_secs_f64(),
                    sent as f64 / elapsed.as_secs_f64()
                );
            }
            Ok(())
        }
        Commands::Update(args) => {
            let channel = parse_channel_id(&args.channel)?;
            let new_word = resolve_payload_word(&args.payload)?;
            let dev = DeviceManager::connect(cli.port.as_deref()).await?;

            let old_word = dev.update_cyclic_word(channel, args.slot, new_word).await?;
            let old_label = ArincWord::from_raw(old_word).label().to_octal();
            let new_label = ArincWord::from_raw(new_word).label().to_octal();

            println!(
                "Updated CH{} cyclic slot {}: 0x{:08X} (0o{:03o}) -> 0x{:08X} (0o{:03o})",
                channel, args.slot, old_word, old_label, new_word, new_label
            );
            if old_label != new_label {
                println!(
                    "[WARN] 槽位 {} 的 ARINC Label 发生变化 (0o{:03o} -> 0o{:03o})，请确认未因 TOML 增删条目导致 --slot 下标偏移！",
                    args.slot, old_label, new_label
                );
            }
            Ok(())
        }
        Commands::Listen(args) => {
            let filter_ch = args.channel.as_deref().map(parse_channel_id).transpose()?;
            let dev = DeviceManager::connect(cli.port.as_deref()).await?;
            let mut rx_sub = dev.subscribe_frames();

            println!(
                "================================================================================"
            );
            if let Some(ch) = filter_ch {
                println!(
                    " ARINC 429 Bus Monitor - Listening on CH{} (Ctrl+C to exit)",
                    ch
                );
            } else {
                println!(" ARINC 429 Bus Monitor - Listening on All 12 Channels (Ctrl+C to exit)");
            }
            println!(
                "================================================================================"
            );
            println!(
                " TIME (REL)   | CH   | Label     | Raw Word   | Data       | SDI | SSM | Parity | Timestamp (us)"
            );
            println!(
                " -------------+------+-----------+------------+------------+-----+-----+--------+---------------"
            );

            let mut captured = 0usize;
            let start_time = std::time::Instant::now();

            loop {
                if args.count.is_some_and(|limit| captured >= limit) {
                    break;
                }
                if args
                    .timeout
                    .is_some_and(|timeout_sec| start_time.elapsed().as_secs_f64() >= timeout_sec)
                {
                    break;
                }

                match tokio::time::timeout(Duration::from_millis(500), rx_sub.recv()).await {
                    Ok(Ok(frame)) => {
                        if filter_ch.is_some_and(|target_ch| frame.channel != target_ch) {
                            continue;
                        }
                        let word = ArincWord::from_raw(frame.raw_word());
                        let rel_sec = start_time.elapsed().as_secs_f64();
                        println!(
                            " {:>10.3}s | CH{:<2} | {:>3} (0o{:03o}) | 0x{:08X} | 0x{:05X}    |  {}  |  {}  | {}   | {:>13}",
                            rel_sec,
                            frame.channel,
                            word.label().to_octal(),
                            word.label().to_octal(),
                            frame.raw_word(),
                            word.data(),
                            word.sdi(),
                            word.ssm(),
                            if word.is_parity_valid() {
                                " OK "
                            } else {
                                "FAIL"
                            },
                            frame.timestamp_us()
                        );
                        captured += 1;
                    }
                    Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(n))) => {
                        eprintln!("[WARN] Telemetry listener lagged by {} frames", n);
                    }
                    Ok(Err(_)) => break,
                    Err(_) => {}
                }
            }
            println!("Captured {} frames.", captured);
            Ok(())
        }
        Commands::Bit(args) => {
            let tx_ch = parse_channel_id(&args.tx)?;
            let rx_ch = parse_channel_id(&args.rx)?;
            if tx_ch == rx_ch {
                return Err(anyhow!("TX 与 RX 不能为同一通道 (CH{})", tx_ch));
            }
            let is_high_speed = parse_speed_keyword(&args.speed)?;
            let dev = DeviceManager::connect(cli.port.as_deref()).await?;

            println!(
                "================================================================================"
            );
            println!(" ARINC 429 Built-In Test (BIT) - Loopback Diagnostic Engine");
            println!(
                "================================================================================"
            );
            println!(
                "  TX Channel : CH{} (Pin GP{:02}/GP{:02})",
                tx_ch,
                tx_ch * 2,
                tx_ch * 2 + 1
            );
            println!(
                "  RX Channel : CH{} (Pin GP{:02}/GP{:02})",
                rx_ch,
                rx_ch * 2,
                rx_ch * 2 + 1
            );
            println!(
                "  Bus Speed  : {}",
                if is_high_speed {
                    "100 kbps"
                } else {
                    "12.5 kbps"
                }
            );
            println!(
                "  Wiring Note: Ensure GP{:02}->GP{:02} & GP{:02}->GP{:02} are connected with resistors!",
                tx_ch * 2,
                rx_ch * 2,
                tx_ch * 2 + 1,
                rx_ch * 2 + 1
            );
            println!(
                "--------------------------------------------------------------------------------"
            );

            let status = dev.query_status().await?;
            let tx_info = status.channels[tx_ch as usize];
            let rx_info = status.channels[rx_ch as usize];
            if tx_info.state != ChannelState::Active
                || rx_info.state != ChannelState::Active
                || tx_info.direction != ChannelDirectionCfg::Tx
                || rx_info.direction != ChannelDirectionCfg::Rx
                || tx_info.high_speed != is_high_speed
                || rx_info.high_speed != is_high_speed
                || tx_info.is_cyclic
                || rx_info.is_masked
            {
                if args.auto_config {
                    if tx_info.is_cyclic {
                        println!(
                            "[INFO] 检测到 CH{} 当前处于 CyclicTx 周期模式，正在重配退回 FreeTx 以执行 BIT...",
                            tx_ch
                        );
                    }
                    println!(
                        "[INFO] 正在自动预配置: CH{} -> TX, CH{} -> RX ({}), 重置 RX 掩码并激活测试对...",
                        tx_ch,
                        rx_ch,
                        if is_high_speed {
                            "100 kbps"
                        } else {
                            "12.5 kbps"
                        }
                    );
                    dev.configure_channel(tx_ch, ChannelDirectionCfg::Tx, is_high_speed, false)
                        .await?;
                    dev.configure_channel(rx_ch, ChannelDirectionCfg::Rx, is_high_speed, false)
                        .await?;
                    dev.reset_pass_mask(rx_ch).await?;
                    dev.run_channels((1u16 << tx_ch) | (1u16 << rx_ch)).await?;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                } else if tx_info.is_cyclic {
                    return Err(anyhow!(
                        "测试发送通道 CH{} 当前处于 CyclicTx 模式，请启用 '--auto-config' 或先执行 `pico429 reset CH{}`",
                        tx_ch,
                        tx_ch
                    ));
                } else {
                    return Err(anyhow!(
                        "测试通道对未就绪（需 CH{} 为 Active FreeTx 且 CH{} 为全放行 Active RX），或启用 '--auto-config'",
                        tx_ch,
                        rx_ch
                    ));
                }
            }

            let mut rx_sub = dev.subscribe_frames();
            println!("Phase 1: 8 组标准航电基准向量精准回环验证 (Vector Verification)");
            let mut matched_count = 0usize;
            let mut total_rtt_ms = 0.0f64;

            for (idx, &(lbl, _sdi, _data, _ssm, expected_raw, desc)) in
                BIT_VECTORS.iter().enumerate()
            {
                while rx_sub.try_recv().is_ok() {}
                let t0 = std::time::Instant::now();
                dev.send_word(tx_ch, expected_raw).await?;

                let mut matched = false;
                let mut captured_raw = 0u32;
                let wait_timeout = Duration::from_millis(1000);

                if let Ok(Some(frame)) = tokio::time::timeout(wait_timeout, async {
                    loop {
                        match rx_sub.recv().await {
                            Ok(f) if f.channel == rx_ch => return Some(f),
                            Ok(_) => {}
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                        }
                    }
                })
                .await
                {
                    captured_raw = frame.raw_word();
                    if captured_raw == expected_raw {
                        matched = true;
                    }
                }

                let rtt = t0.elapsed().as_secs_f64() * 1000.0;
                total_rtt_ms += rtt;

                if matched {
                    matched_count += 1;
                    println!(
                        "  [#{}] 0o{:03o} {:<24} | TX=0x{:08X} RX=0x{:08X} | PASS (RTT: {:.2} ms)",
                        idx + 1,
                        lbl,
                        desc,
                        expected_raw,
                        captured_raw,
                        rtt
                    );
                } else {
                    println!(
                        "  [#{}] 0o{:03o} {:<24} | TX=0x{:08X} RX=0x{:08X} | FAIL (超时或数据不符)",
                        idx + 1,
                        lbl,
                        desc,
                        expected_raw,
                        captured_raw
                    );
                }
            }

            if args.count > 8 {
                let bulk_count = (args.count - 8) as usize;
                let bulk_rate = ArincSpeed::from_high_speed(is_high_speed).line_rate_hz();
                let drain_timeout = if is_high_speed {
                    Duration::from_millis(500)
                } else {
                    Duration::from_millis(1500)
                };
                println!();
                println!(
                    "Phase 2: 高吞吐连续流负载回环验证 ({} 帧批量流 @ {} Hz)...",
                    bulk_count, bulk_rate
                );

                let test_label = 0o270;
                let mut words = Vec::with_capacity(bulk_count);
                for i in 0..bulk_count {
                    words.push(encode_word(test_label, (i as u32) & 0x7FFFF, 0, 0, "odd")?);
                }

                let report = dev
                    .run_loopback_bulk_stream(tx_ch, rx_ch, &words, bulk_rate, drain_timeout)
                    .await?;
                println!(
                    "  Bulk Stream: Sent {}, Received {}, Exact Match {}, Parity OK {}, Lagged {} in {:.2}s ({:.1} words/s)",
                    bulk_count,
                    report.received_len,
                    report.exact_matches,
                    report.parity_ok,
                    report.lagged,
                    report.elapsed.as_secs_f64(),
                    report.received_len as f64 / report.elapsed.as_secs_f64()
                );
                if report.lagged == 0
                    && report.exact_matches == bulk_count
                    && report.parity_ok == bulk_count
                {
                    matched_count += bulk_count;
                }
            }

            println!(
                "--------------------------------------------------------------------------------"
            );
            let target_total = if args.count > 8 {
                args.count as usize
            } else {
                8
            };
            if matched_count == target_total {
                println!(
                    "  Hardware Loopback BIT: ALL PASSED (100% 完整性, 平均 RTT: {:.2} ms)",
                    total_rtt_ms / 8.0
                );
                println!(
                    "================================================================================"
                );
                Ok(())
            } else {
                println!(
                    "  Hardware Loopback BIT: FAILED (匹配 {}/{}, 丢失/损坏: {})",
                    matched_count,
                    target_total,
                    target_total - matched_count
                );
                println!(
                    "================================================================================"
                );
                Err(anyhow!(
                    "Hardware Loopback BIT failed ({}/{} matched)",
                    matched_count,
                    target_total
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(list: &[&str]) -> Vec<String> {
        list.iter().map(|v| (*v).to_string()).collect()
    }

    #[test]
    fn test_resolve_target_selector_contracts() {
        assert_eq!(resolve_target_selector(&[]).unwrap(), TargetSelector::All);
        assert_eq!(
            resolve_target_selector(&s(&["TX"])).unwrap(),
            TargetSelector::Role(RoleFilter::Tx)
        );
        assert_eq!(
            resolve_target_selector(&s(&["rx"])).unwrap(),
            TargetSelector::Role(RoleFilter::Rx)
        );
        assert_eq!(
            resolve_target_selector(&s(&["ch0", "CH0", "CH11"])).unwrap(),
            TargetSelector::Explicit((1 << 0) | (1 << 11))
        );

        assert!(resolve_target_selector(&s(&["tx", "rx"])).is_err());
        assert!(resolve_target_selector(&s(&["tx", "CH0"])).is_err());
        assert!(resolve_target_selector(&s(&["CH0", "rx"])).is_err());
        assert!(resolve_target_selector(&s(&["0"])).is_err());
        assert!(resolve_target_selector(&s(&["CH12"])).is_err());
    }

    #[test]
    fn test_parse_set_tokens_contracts() {
        let (chs, dir, hs) = parse_set_tokens(&s(&["ch0", "CH2", "tx", "low"]), false).unwrap();
        assert_eq!(chs, vec![0, 2]);
        assert_eq!(dir, ChannelDirectionCfg::Tx);
        assert!(!hs);

        let (chs2, dir2, hs2) = parse_set_tokens(&s(&["CH1", "rx"]), true).unwrap();
        assert_eq!(chs2, vec![1]);
        assert_eq!(dir2, ChannelDirectionCfg::Rx);
        assert!(hs2);

        let (chs3, dir3, _) = parse_set_tokens(&s(&["CH3", "CH3", "disabled"]), false).unwrap();
        assert_eq!(chs3, vec![3]);
        assert_eq!(dir3, ChannelDirectionCfg::Disabled);

        // disabled 与 --run 或速率冲突
        assert!(parse_set_tokens(&s(&["CH0", "disabled"]), true).is_err());
        assert!(parse_set_tokens(&s(&["CH0", "disabled", "high"]), false).is_err());
        // 纯数字或无方向
        assert!(parse_set_tokens(&s(&["0", "tx"]), false).is_err());
        assert!(parse_set_tokens(&s(&["CH0"]), false).is_err());
    }

    #[test]
    fn test_apply_send_and_update_cli_contracts() {
        let parsed =
            Cli::try_parse_from(["pico429", "apply", "profiles/cyclic_bench.toml"]).unwrap();
        match parsed.command {
            Commands::Apply(a) => assert!(!a.paused),
            other => panic!("unexpected command: {:?}", other),
        }
        let parsed_paused =
            Cli::try_parse_from(["pico429", "apply", "profiles/cyclic_bench.toml", "--paused"])
                .unwrap();
        match parsed_paused.command {
            Commands::Apply(a) => assert!(a.paused),
            other => panic!("unexpected command: {:?}", other),
        }

        // Legacy `profile` and `stream` commands are removed
        assert!(Cli::try_parse_from(["pico429", "profile", "status"]).is_err());
        assert!(Cli::try_parse_from(["pico429", "stream", "-c", "CH0"]).is_err());

        // `send` supports both `--raw` and semantic args, with strict mutual exclusion and no `--speed`
        let send_raw = Cli::try_parse_from([
            "pico429",
            "send",
            "-c",
            "CH0",
            "--raw",
            "0xE048D013",
            "-n",
            "100",
        ])
        .unwrap();
        match send_raw.command {
            Commands::Send(s) => {
                assert_eq!(s.count, 100);
                assert_eq!(resolve_payload_word(&s.payload).unwrap(), 0xE048_D013);
            }
            other => panic!("unexpected command: {:?}", other),
        }
        assert!(
            Cli::try_parse_from([
                "pico429",
                "send",
                "-c",
                "CH0",
                "--raw",
                "0xE048D013",
                "--parity",
                "odd"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "pico429",
                "send",
                "-c",
                "CH0",
                "--raw",
                "0xE048D013",
                "--speed",
                "high"
            ])
            .is_err()
        );
        assert!(Cli::try_parse_from(["pico429", "send", "-c", "CH0"]).is_err());

        // `update` validates slot range 0..127 and payload exclusivity
        assert!(
            Cli::try_parse_from([
                "pico429",
                "update",
                "-c",
                "CH0",
                "--slot",
                "0",
                "--raw",
                "0xE048D013"
            ])
            .is_ok()
        );
        assert!(
            Cli::try_parse_from([
                "pico429",
                "update",
                "-c",
                "CH0",
                "--slot",
                "128",
                "--raw",
                "0xE048D013"
            ])
            .is_err()
        );
    }
}
