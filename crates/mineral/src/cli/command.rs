//! 顶层 CLI 类型与运行入口。

use std::process::ExitCode;

use clap::{Parser, Subcommand};

use super::cache::{self, CacheCommand};
use super::channel::{self, ChannelArgs};
use super::config::{self, ConfigCommand};
use super::ctl::{self, CtlArgs};
use super::stats::{self, StatsCommand};
use super::{status, stop};
use crate::error::Result;
use crate::{named_runtime, os};

/// Multi-source terminal music player. Omit the subcommand to enter the TUI.
#[derive(Debug, Parser)]
#[command(
    name = "mineral",
    version,
    about = "Mineral — multi-source terminal music player",
    long_about = None,
)]
struct Args {
    /// subcommand; omit to launch the TUI
    #[command(subcommand)]
    command: Option<Command>,
}

/// 顶层子命令。
#[derive(Debug, Subcommand)]
enum Command {
    /// cache management
    Cache {
        /// cache subcommand
        #[command(subcommand)]
        cmd: CacheCommand,
    },

    /// manage music sources
    Channel(ChannelArgs),

    /// user configuration
    Config {
        /// config subcommand
        #[command(subcommand)]
        cmd: ConfigCommand,
    },

    /// control the running daemon (transport, play mode, queue)
    Ctl(CtlArgs),

    /// start the background playback daemon
    Serve,

    /// query analytics data
    Stats {
        /// stats subcommand
        #[command(subcommand)]
        cmd: StatsCommand,
    },

    /// show current playback status
    Status,

    /// exit daemon
    Stop,
}

/// 在主线程选择入口，macOS 的 `serve` 需要先启动 AppKit。
pub(crate) fn run() -> Result<ExitCode> {
    match Args::parse().command {
        None => {
            #[cfg(feature = "dhat-heap")]
            let _dhat = dhat::Profiler::new_heap();
            named_runtime("mineral-rt")?.block_on(mineral_tui::run())?;
        }
        Some(Command::Serve) => os::run_daemon()?,
        Some(Command::Ctl(args)) => return run_async(ctl::run(args)),
        Some(Command::Channel(args)) => return run_async(channel::run(args)),
        Some(Command::Cache { cmd }) => run_async(cache::run(cmd))?,
        Some(Command::Config { cmd }) => run_async(config::run(cmd))?,
        Some(Command::Stats { cmd }) => run_async(stats::run(cmd))?,
        Some(Command::Status) => run_async(status::run())?,
        Some(Command::Stop) => run_async(stop::run())?,
    }
    Ok(ExitCode::SUCCESS)
}

/// 短命令取得结果即可退出，无须等待后台线程池回收。
fn run_async<T>(command: impl Future<Output = Result<T>>) -> Result<T> {
    let runtime = named_runtime("mineral-cli-rt")?;
    let result = runtime.block_on(command);
    runtime.shutdown_background();
    result
}
