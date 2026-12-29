//! Command-line interface (`nero run`, `nero check`, `nero version`).

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use crate::config::load_config;
use crate::logger::{FieldValue, Logger};
use crate::model::{LogLevel, VERSION};
use crate::server;

#[derive(Parser, Debug)]
#[command(
    name = "nero",
    version,
    about = "NERO — a small, fast, predictable web server engine"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Start the server
    Run {
        /// Path to the configuration file
        #[arg(short, long, default_value = "nero.toml")]
        config: PathBuf,
    },
    /// Validate the configuration and exit
    Check {
        /// Path to the configuration file
        #[arg(short, long, default_value = "nero.toml")]
        config: PathBuf,
    },
    /// Print version information
    Version,
}

/// Entry point used by the binary.
pub fn main_entry() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Command::Version => {
            println!("nero {VERSION}");
            ExitCode::SUCCESS
        }
        Command::Check { config } => run_check(&config),
        Command::Run { config } => run_server_command(&config),
    }
}

fn run_check(path: &Path) -> ExitCode {
    match load_config(path) {
        Ok((_config, warnings)) => {
            for warning in warnings {
                eprintln!("warning: {warning}");
            }
            println!("configuration OK: {}", path.display());
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("{err}");
            ExitCode::from(1)
        }
    }
}

fn run_server_command(path: &Path) -> ExitCode {
    let (config, warnings) = match load_config(path) {
        Ok(v) => v,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::from(1);
        }
    };

    let logger = Logger::new(&config.logging);
    // Configuration warnings must reach operators regardless of the
    // configured log level, so they go to stderr as well as the log stream.
    for warning in &warnings {
        eprintln!("warning: {warning}");
        logger.log(
            LogLevel::Warn,
            "config.warning",
            vec![("message", FieldValue::from(warning.as_str()))],
        );
    }

    // Connections run on the workers started by `server::start`; this runtime
    // only accepts connections and serves the admin listener.
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            logger.log(
                LogLevel::Error,
                "runtime.start_failed",
                vec![("error", FieldValue::from(e.to_string()))],
            );
            logger.shutdown();
            eprintln!("error: could not start the async runtime: {e}");
            return ExitCode::from(1);
        }
    };

    let result = runtime.block_on(async move {
        let running = match server::start(config, logger.clone()).await {
            Ok(running) => running,
            Err(e) => {
                logger.log(
                    LogLevel::Error,
                    "server.start_failed",
                    vec![("error", FieldValue::from(e.to_string()))],
                );
                logger.shutdown();
                eprintln!("{e}");
                return false;
            }
        };
        logger.log(
            LogLevel::Info,
            "server.ready",
            vec![
                ("config", FieldValue::from(path.display().to_string())),
                (
                    "data_addrs",
                    FieldValue::from(
                        running
                            .data_addrs()
                            .iter()
                            .map(|a| a.to_string())
                            .collect::<Vec<_>>()
                            .join(","),
                    ),
                ),
            ],
        );

        // Wait for SIGTERM or SIGINT, then drain gracefully.
        let wait = wait_for_shutdown_signal().await;
        if let Err(e) = wait {
            logger.log(
                LogLevel::Error,
                "signal.error",
                vec![("error", FieldValue::from(e.to_string()))],
            );
        } else {
            logger.log(LogLevel::Info, "server.shutdown_requested", vec![]);
        }
        running.shutdown().await;
        true
    });
    runtime.shutdown_timeout(std::time::Duration::from_secs(1));
    if result {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

async fn wait_for_shutdown_signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate())?;
        let mut sigint = signal(SignalKind::interrupt())?;
        tokio::select! {
            _ = sigterm.recv() => {}
            _ = sigint.recv() => {}
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await
    }
}
