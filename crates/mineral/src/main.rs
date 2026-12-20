//! `mineral` 二进制入口。

use std::process::ExitCode;

use color_eyre::eyre::WrapErr;
use tokio::runtime::{Builder, Runtime};

use crate::error::{Error, Result};

mod cli;
mod daemon;
mod error;
mod os;
mod sources;

#[cfg(feature = "dhat-heap")]
#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(report) => {
            eprintln!("{report:?}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> color_eyre::Result<ExitCode> {
    color_eyre::install()?;
    let _log_guard = mineral_log::init().wrap_err("init log")?;
    Ok(cli::run()?)
}

/// 为各进程的异步 worker 与阻塞线程池命名，便于在性能分析中区分。
fn named_runtime(name: &'static str) -> Result<Runtime> {
    Builder::new_multi_thread()
        .enable_all()
        .thread_name(name)
        .build()
        .map_err(Error::Runtime)
}
