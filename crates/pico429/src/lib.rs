//! Pico-429 Host Library
//!
//! Provides the core streaming transport, telemetry storage, and native Model Context Protocol (MCP) server.

#[cfg(feature = "mcp")]
pub mod mcp;
pub mod profile;
pub mod telemetry;
pub mod transport;
