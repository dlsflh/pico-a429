//! ARINC 429 航空电子数据总线核心协议库 (no_std)

#![no_std]

pub mod baud;
pub mod filter;
pub mod label;
pub mod parity;
pub mod protocol;
pub mod word;

pub use baud::{ArincSpeed, CYCLIC_MAX_UTIL_PPM, CYCLIC_UTIL_SCALE, calculate_clkdiv_fixed};
pub use filter::LabelFilter;
pub use label::Label;
pub use parity::{ParityMode, check_parity};
pub use protocol::{
    ALL_CHANNELS_ID, BINARY_FRAME_LEN, BINARY_MAGIC, BinaryFrame, CHANNEL_COUNT, DecodeError,
    MAX_CYCLIC_PER_CH, ack_status, ctrl_actions, flags, frame_types, opcodes,
};
pub use word::ArincWord;
