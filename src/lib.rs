#![forbid(unsafe_code)]

//! NERO — a small, fast, predictable web server engine.
//!
//! NERO serves static files, acts as a reverse proxy, and terminates TLS,
//! all controlled by one central `nero.toml` configuration file.

pub mod cli;
pub mod config;
pub mod http_util;
pub mod logger;
pub mod metrics;
pub mod model;
pub mod proxy;
pub mod server;
#[path = "static.rs"]
pub mod static_files;
pub mod timeout_io;
pub mod tls;
