//! 离线命令仅读取所需宿主的配置，不执行 setup。

use mineral_config::ConfigWarning;
use mineral_runtime::Spawner;
use mineral_server::config::DaemonConfig;

use crate::error::{Error, Result};

/// 登录与统计共用 daemon 的代理、超时或报表设置。
pub(crate) async fn load_daemon() -> Result<DaemonConfig> {
    let path = mineral_paths::config_dir()?.join("daemon.lua");
    let (config, warnings) = Spawner::current()
        .spawn_blocking("cli.daemon-config", move || {
            mineral_server::config::load_daemon(&path)
        })
        .await
        .map_err(Error::ConfigTask)??;
    report_warnings("daemon.lua", &warnings);
    Ok(config)
}

/// stdout 留给命令结果；原始错误链只写日志。
pub(crate) fn report_warnings(file: &str, warnings: &[ConfigWarning]) {
    for warning in warnings {
        mineral_log::warn!(target: "config", file, error = mineral_log::chain(warning), "using default configuration");
        eprintln!("warning: {file}: {warning}");
    }
}
