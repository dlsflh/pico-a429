use anyhow::{Context, Result, anyhow};
use arinc429_core::baud::{ArincSpeed, CYCLIC_MAX_UTIL_PPM};
use arinc429_core::filter::LabelFilter;
use arinc429_core::label::Label;
use arinc429_core::protocol::{CHANNEL_COUNT, MAX_CYCLIC_PER_CH};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::Path;

/// 解析速率关键词（`"high"` / `"100k"` / `"100"` -> `true`，`"low"` / `"12.5k"` / `"12k5"` / `"12"` -> `false`）
pub(crate) fn parse_speed_keyword(s: &str) -> Result<bool> {
    match s.to_ascii_lowercase().as_str() {
        "high" | "100k" | "100" => Ok(true),
        "low" | "12.5k" | "12k5" | "12" => Ok(false),
        other => Err(anyhow!(
            "Invalid speed '{}' (expected 'high' or 'low')",
            other
        )),
    }
}

/// 解析 32-bit ARINC 原始字（支持 `0x`/`0X` 十六进制与十进制）
pub(crate) fn parse_raw_u32(s: &str) -> Result<u32> {
    let trimmed = s.trim();
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        u32::from_str_radix(hex, 16).with_context(|| format!("非法十六进制 32-bit 原始字 '{}'", s))
    } else {
        trimmed
            .parse::<u32>()
            .with_context(|| format!("非法十进制 32-bit 原始字 '{}'", s))
    }
}

/// 严格校验 `CH0`–`CH11` 通道标识（大小写不敏感，拒绝纯数字、前导零与空白）
pub(crate) fn parse_channel_id(s: &str) -> Result<u8> {
    if s.len() >= 3 && s[..2].eq_ignore_ascii_case("ch") {
        let idx = match &s[2..] {
            "0" => 0,
            "1" => 1,
            "2" => 2,
            "3" => 3,
            "4" => 4,
            "5" => 5,
            "6" => 6,
            "7" => 7,
            "8" => 8,
            "9" => 9,
            "10" => 10,
            "11" => 11,
            _ => {
                return Err(anyhow!(
                    "非法通道标识 '{}'，请使用 CH0..=CH11（例如 CH0、CH11）",
                    s
                ));
            }
        };
        return Ok(idx);
    }
    Err(anyhow!(
        "非法通道标识 '{}'（拒绝纯数字，必须使用 CH0..=CH11 格式，如 CH0）",
        s
    ))
}

/// 格式化通道索引为标准字符串 `"CH0"`–`"CH11"`
#[cfg(feature = "mcp")]
#[inline]
pub(crate) fn format_channel_id(ch: u8) -> String {
    format!("CH{}", ch)
}

/// 解析 8 进制 ARINC Label（支持 `"0o"`/`"0O"` 前缀与纯 1–3 位八进制数字 `000..=377`）
pub(crate) fn parse_octal_label(s: &str) -> Result<u8> {
    let trimmed = s
        .strip_prefix("0o")
        .or_else(|| s.strip_prefix("0O"))
        .unwrap_or(s);
    if trimmed.is_empty() || trimmed.len() > 3 || !trimmed.bytes().all(|b| matches!(b, b'0'..=b'7'))
    {
        return Err(anyhow!(
            "非法八进制 Label '{}'（仅支持 0o000..=0o377 或 000..=377 八进制数字）",
            s
        ));
    }
    let val =
        u16::from_str_radix(trimmed, 8).with_context(|| format!("Invalid octal label '{}'", s))?;
    if val > 0o377 {
        return Err(anyhow!("八进制 Label '{}' 超出范围 (0o000..=0o377)", s));
    }
    Ok(val as u8)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct TomlProfileRoot {
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    channel: HashMap<String, ChannelConfigEntry>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct CyclicConfigEntry {
    raw: String,
    period_ms: f64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct ChannelConfigEntry {
    #[serde(default = "default_direction")]
    direction: String,
    #[serde(default = "default_speed")]
    speed: String,
    #[serde(default = "default_filter_mode")]
    filter_mode: String,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default)]
    cyclic: Vec<CyclicConfigEntry>,
}

fn default_direction() -> String {
    "Disabled".to_string()
}

fn default_speed() -> String {
    "high".to_string()
}

fn default_filter_mode() -> String {
    "none".to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChannelDirectionCfg {
    Disabled,
    Tx,
    Rx,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ParsedCyclicEntry {
    pub(crate) raw_word: u32,
    pub(crate) period_us: u32,
}

#[derive(Debug, Clone)]
pub(crate) struct ParsedChannelConfig {
    pub(crate) direction: ChannelDirectionCfg,
    pub(crate) high_speed: bool,
    pub(crate) pass_mask: [u32; 8],
    pub(crate) is_masked: bool,
    pub(crate) cyclic: Vec<ParsedCyclicEntry>,
    pub(crate) cyclic_util_ppm: u64,
}

impl Default for ParsedChannelConfig {
    fn default() -> Self {
        Self {
            direction: ChannelDirectionCfg::Disabled,
            high_speed: true,
            pass_mask: [0xFFFF_FFFF; 8],
            is_masked: false,
            cyclic: Vec::new(),
            cyclic_util_ppm: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ParsedProfile {
    pub(crate) description: Option<String>,
    pub(crate) channels: [ParsedChannelConfig; CHANNEL_COUNT],
}

impl ParsedProfile {
    pub(crate) fn from_file<P: AsRef<Path>>(path: P) -> Result<Self> {
        let text = std::fs::read_to_string(path.as_ref())
            .with_context(|| format!("Failed to read profile file {:?}", path.as_ref()))?;
        text.parse()
    }
}

impl std::str::FromStr for ParsedProfile {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let root: TomlProfileRoot =
            toml::from_str(text).context("Failed to parse TOML profile syntax")?;

        let mut channels: [ParsedChannelConfig; CHANNEL_COUNT] =
            std::array::from_fn(|_| ParsedChannelConfig::default());
        let mut seen = [false; CHANNEL_COUNT];

        for (key, entry) in root.channel {
            let ch_idx = parse_channel_id(&key)
                .with_context(|| format!("TOML 节 [channel.{}] 通道键名非法", key))?
                as usize;
            if seen[ch_idx] {
                return Err(anyhow!(
                    "通道 CH{} 在 TOML 中存在重复声明（如同时配置 [channel.CH{}] 与 [channel.ch{}]）",
                    ch_idx,
                    ch_idx,
                    ch_idx
                ));
            }
            seen[ch_idx] = true;

            let dir = match entry.direction.to_ascii_uppercase().as_str() {
                "TX" => ChannelDirectionCfg::Tx,
                "RX" => ChannelDirectionCfg::Rx,
                "DISABLED" | "NONE" | "--" => ChannelDirectionCfg::Disabled,
                other => {
                    return Err(anyhow!(
                        "CH{} direction 非法: '{}'（仅支持 TX / RX / Disabled）",
                        ch_idx,
                        other
                    ));
                }
            };

            let high_speed = parse_speed_keyword(&entry.speed)
                .with_context(|| format!("CH{} speed 非法: '{}'", ch_idx, entry.speed))?;

            let filter_mode_lc = entry.filter_mode.to_ascii_lowercase();
            let is_none_filter = matches!(filter_mode_lc.as_str(), "none" | "clear" | "all");

            if dir != ChannelDirectionCfg::Rx {
                if !is_none_filter || !entry.labels.is_empty() {
                    return Err(anyhow!(
                        "CH{} 方向为 {:?}，不允许配置 filter_mode ('{}') 或 labels",
                        ch_idx,
                        dir,
                        entry.filter_mode
                    ));
                }
                if dir != ChannelDirectionCfg::Tx && !entry.cyclic.is_empty() {
                    return Err(anyhow!(
                        "CH{} 方向为 {:?}，仅 TX 通道允许配置 [[channel.CH{}.cyclic]]",
                        ch_idx,
                        dir,
                        ch_idx
                    ));
                }

                let mut parsed_cyclic = Vec::with_capacity(entry.cyclic.len());
                let mut total_ppm = 0u64;
                if !entry.cyclic.is_empty() {
                    if entry.cyclic.len() > MAX_CYCLIC_PER_CH {
                        return Err(anyhow!(
                            "CH{} 周期条目数 {} 超过单通道上限 {}",
                            ch_idx,
                            entry.cyclic.len(),
                            MAX_CYCLIC_PER_CH
                        ));
                    }
                    let speed = ArincSpeed::from_high_speed(high_speed);
                    let word_time_us = speed.word_time_us();
                    for (slot_idx, item) in entry.cyclic.iter().enumerate() {
                        let raw_word = parse_raw_u32(&item.raw).with_context(|| {
                            format!("CH{} cyclic[{}] raw 非法", ch_idx, slot_idx)
                        })?;
                        if !item.period_ms.is_finite() || item.period_ms <= 0.0 {
                            return Err(anyhow!(
                                "CH{} cyclic[{}] period_ms 必须为有限正数 (收到 {})",
                                ch_idx,
                                slot_idx,
                                item.period_ms
                            ));
                        }
                        let rounded = (item.period_ms * 1000.0).round();
                        if rounded < word_time_us as f64 || rounded > u32::MAX as f64 {
                            return Err(anyhow!(
                                "CH{} cyclic[{}] period_ms={} ms ({} us) 超出合法范围 [{} us, {} us]",
                                ch_idx,
                                slot_idx,
                                item.period_ms,
                                rounded,
                                word_time_us,
                                u32::MAX
                            ));
                        }
                        let period_us = rounded as u32;
                        let entry_ppm = speed.cyclic_entry_util_ppm(period_us);
                        total_ppm = total_ppm.saturating_add(entry_ppm);
                        parsed_cyclic.push(ParsedCyclicEntry {
                            raw_word,
                            period_us,
                        });
                    }
                    if total_ppm > CYCLIC_MAX_UTIL_PPM {
                        let util_pct = total_ppm as f64 / 10_000.0;
                        let total_hz: f64 = parsed_cyclic
                            .iter()
                            .map(|c| 1_000_000.0 / c.period_us as f64)
                            .sum();
                        let max_hz = 1_000_000.0 / word_time_us as f64;
                        return Err(anyhow!(
                            "CH{} 周期发送带宽超限：{:.2}% (> 95.00% 准入上限，配置总速率 {:.2} Hz，物理极限 {:.2} Hz)",
                            ch_idx,
                            util_pct,
                            total_hz,
                            max_hz
                        ));
                    }
                }

                channels[ch_idx] = ParsedChannelConfig {
                    direction: dir,
                    high_speed,
                    pass_mask: [0xFFFF_FFFF; 8],
                    is_masked: false,
                    cyclic: parsed_cyclic,
                    cyclic_util_ppm: total_ppm,
                };
                continue;
            }
            if !entry.cyclic.is_empty() {
                return Err(anyhow!(
                    "CH{} 方向为 Rx，仅 TX 通道允许配置 [[channel.CH{}.cyclic]]",
                    ch_idx,
                    ch_idx
                ));
            }

            let mut parsed_labels = Vec::with_capacity(entry.labels.len());
            for s in &entry.labels {
                let octal = parse_octal_label(s)
                    .with_context(|| format!("CH{} labels 包含非法八进制标签 '{}'", ch_idx, s))?;
                parsed_labels.push(Label::from_octal(octal));
            }

            let filter = match filter_mode_lc.as_str() {
                "none" | "clear" | "all" => {
                    if !parsed_labels.is_empty() {
                        return Err(anyhow!(
                            "CH{} filter_mode = 'none' 时不允许配置非空 labels 列表",
                            ch_idx
                        ));
                    }
                    LabelFilter::pass_all()
                }
                "whitelist" | "allow" => LabelFilter::from_allow_labels(&parsed_labels),
                "blacklist" | "block" => LabelFilter::from_block_labels(&parsed_labels),
                other => {
                    return Err(anyhow!(
                        "CH{} filter_mode 非法: '{}'（仅支持 none / whitelist / blacklist）",
                        ch_idx,
                        other
                    ));
                }
            };

            channels[ch_idx] = ParsedChannelConfig {
                direction: dir,
                high_speed,
                pass_mask: filter.bitmap(),
                is_masked: !filter.is_pass_all(),
                cyclic: Vec::new(),
                cyclic_util_ppm: 0,
            };
        }

        Ok(ParsedProfile {
            description: root.description,
            channels,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_channel_id_strict() {
        for ch in 0..12u8 {
            assert_eq!(parse_channel_id(&format!("CH{}", ch)).unwrap(), ch);
            assert_eq!(parse_channel_id(&format!("ch{}", ch)).unwrap(), ch);
            assert!(parse_channel_id(&ch.to_string()).is_err());
        }
        for bad in [
            "CH00", "CH01", "CH12", " CH0", "CH0 ", "+CH0", "0", "11", "",
        ] {
            assert!(parse_channel_id(bad).is_err(), "expected err for {:?}", bad);
        }
    }

    #[test]
    fn test_parse_octal_label_validation() {
        assert_eq!(parse_octal_label("0o310").unwrap(), 0o310);
        assert_eq!(parse_octal_label("0O000").unwrap(), 0o000);
        assert_eq!(parse_octal_label("377").unwrap(), 0o377);
        for bad in ["0x10", "-1", "8", "400", "0o88", ""] {
            assert!(
                parse_octal_label(bad).is_err(),
                "expected err for {:?}",
                bad
            );
        }
    }

    #[test]
    fn test_toml_full_board_completion_and_filter_compilation() {
        let empty: ParsedProfile = "".parse().unwrap();
        for ch in &empty.channels {
            assert_eq!(ch.direction, ChannelDirectionCfg::Disabled);
            assert_eq!(ch.pass_mask, [0xFFFF_FFFF; 8]);
            assert!(!ch.is_masked);
        }

        let toml = r#"
description = "Bench"

[channel.CH0]
direction = "TX"
speed = "high"

[channel.ch1]
direction = "RX"
speed = "low"
filter_mode = "whitelist"
labels = ["0o310", "203"]

[channel.CH2]
direction = "RX"
filter_mode = "blacklist"
labels = ["377"]

[channel.CH3]
direction = "RX"
filter_mode = "whitelist"
labels = []
"#;
        let parsed: ParsedProfile = toml.parse().unwrap();
        assert_eq!(parsed.channels[0].direction, ChannelDirectionCfg::Tx);
        assert!(!parsed.channels[0].is_masked);
        assert_eq!(parsed.channels[1].direction, ChannelDirectionCfg::Rx);
        assert!(!parsed.channels[1].high_speed);
        assert!(parsed.channels[1].is_masked);
        let f1 = LabelFilter::from_bitmap(parsed.channels[1].pass_mask);
        assert!(f1.matches(Label::from_octal(0o310)));
        assert!(f1.matches(Label::from_octal(0o203)));
        assert!(!f1.matches(Label::from_octal(0o100)));

        let f2 = LabelFilter::from_bitmap(parsed.channels[2].pass_mask);
        assert!(!f2.matches(Label::from_octal(0o377)));
        assert!(f2.matches(Label::from_octal(0o310)));

        // whitelist + [] => drop_all
        let f3 = LabelFilter::from_bitmap(parsed.channels[3].pass_mask);
        assert_eq!(f3.pass_count(), 0);
        assert!(parsed.channels[3].is_masked);

        // 重复大小写键报错
        assert!(
            "[channel.CH0]\ndirection=\"TX\"\n[channel.ch0]\ndirection=\"RX\"\n"
                .parse::<ParsedProfile>()
                .is_err()
        );
        // TX 配过滤报错
        assert!(
            "[channel.CH0]\ndirection=\"TX\"\nfilter_mode=\"whitelist\"\nlabels=[\"310\"]\n"
                .parse::<ParsedProfile>()
                .is_err()
        );
        // none + non-empty labels 报错
        assert!(
            "[channel.CH1]\ndirection=\"RX\"\nfilter_mode=\"none\"\nlabels=[\"310\"]\n"
                .parse::<ParsedProfile>()
                .is_err()
        );
    }
}
