//! `config` 子命令树:生成 / 校验用户配置。

mod command;
mod init;
mod load;

pub use command::{ConfigCommand, run};
pub(super) use load::{load_daemon, report_warnings};
