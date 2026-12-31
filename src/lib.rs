#![forbid(unsafe_code)]

//! NERO — a small, fast, predictable web server engine.
//!
//! NERO serves static files, acts as a reverse proxy, and terminates TLS,
//! all controlled by one central `nero.toml` configuration file.

pub mod cli;
pub mod compress;
pub mod config;
#[cfg(target_os = "linux")]
mod fast;
#[cfg(target_os = "linux")]
mod fast_proxy;
#[cfg(target_os = "linux")]
mod file_cache;
pub mod framing;
#[cfg(all(target_os = "linux", any(fuzzing, test)))]
pub mod fuzzing;
pub mod http_util;
pub mod limit;
pub mod logger;
pub mod metrics;
pub mod model;
pub mod proxy;
pub mod server;
#[path = "static.rs"]
pub mod static_files;
pub mod timeout_io;
pub mod tls;
pub mod worker;
