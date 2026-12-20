//! 命令行解析与进程入口选择。

mod cache;
mod channel;
mod command;
mod config;
mod ctl;
mod stats;
mod status;
mod stop;

pub(crate) use command::run;
pub(crate) use stats::window::WindowError;
