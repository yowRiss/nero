//! Command-line interface (`nero run`, `nero check`, `nero version`).

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use crate::config::load_config;
use crate::logger::{FieldValue, Logger};
use crate::model::{LogLevel, VERSION};
use crate::server::{self, RunningServer};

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
        // Installed first, so that an early SIGHUP does not end the process.
        let mut signals = match Signals::new() {
            Ok(signals) => signals,
            Err(e) => {
                logger.log(
                    LogLevel::Error,
                    "signal.error",
                    vec![("error", FieldValue::from(e.to_string()))],
                );
                logger.shutdown();
                eprintln!("error: could not install signal handlers: {e}");
                return false;
            }
        };
        let mut running = match server::start(config, logger.clone()).await {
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

        // SIGHUP reloads; SIGTERM or SIGINT drains gracefully.
        while signals.next().await == Request::Reload {
            reload(&mut running, path, &logger).await;
        }
        logger.log(LogLevel::Info, "server.shutdown_requested", vec![]);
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

/// Load the configuration file again and switch to it. Any error leaves the
/// running configuration in place (CFG-06).
async fn reload(running: &mut RunningServer, path: &Path, logger: &Logger) {
    let file = path.to_path_buf();
    // Checking document roots and certificates can wait for the disk.
    let loaded = tokio::task::spawn_blocking(move || load_config(&file)).await;
    let result = match loaded {
        Ok(Ok((config, warnings))) => {
            for warning in &warnings {
                eprintln!("warning: {warning}");
                let fields = vec![("message", FieldValue::from(warning.as_str()))];
                logger.log(LogLevel::Warn, "config.warning", fields);
            }
            running.reload(config).map_err(|err| err.to_string())
        }
        Ok(Err(err)) => Err(err.to_string()),
        Err(err) => Err(err.to_string()),
    };
    let config = FieldValue::from(path.display().to_string());
    match result {
        Ok(()) => logger.log(LogLevel::Info, "config.reloaded", vec![("config", config)]),
        Err(err) => {
            eprintln!("{err}\nreload rejected; the running configuration stays in use");
            let fields = vec![("config", config), ("error", FieldValue::from(err))];
            logger.log(LogLevel::Error, "config.reload_failed", fields);
        }
    }
}

/// What a signal asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Request {
    Shutdown,
    Reload,
}

#[cfg(unix)]
struct Signals {
    terminate: tokio::signal::unix::Signal,
    interrupt: tokio::signal::unix::Signal,
    hangup: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl Signals {
    fn new() -> std::io::Result<Self> {
        use tokio::signal::unix::{signal, SignalKind};
        Ok(Signals {
            terminate: signal(SignalKind::terminate())?,
            interrupt: signal(SignalKind::interrupt())?,
            hangup: signal(SignalKind::hangup())?,
        })
    }

    async fn next(&mut self) -> Request {
        tokio::select! {
            biased;
            _ = self.terminate.recv() => Request::Shutdown,
            _ = self.interrupt.recv() => Request::Shutdown,
            _ = self.hangup.recv() => Request::Reload,
        }
    }
}

#[cfg(not(unix))]
struct Signals;

#[cfg(not(unix))]
impl Signals {
    fn new() -> std::io::Result<Self> {
        Ok(Signals)
    }

    async fn next(&mut self) -> Request {
        let _ = tokio::signal::ctrl_c().await;
        Request::Shutdown
    }
}
