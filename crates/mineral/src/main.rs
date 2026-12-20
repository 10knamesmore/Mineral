//! `mineral` 二进制入口。

use std::error::Error as StdError;
use std::process::ExitCode;
use std::sync::Arc;

use clap::Parser;
use color_eyre::eyre::WrapErr;
use mineral_channel_apple_music::{
    AppleMusicChannel, Result as AppleMusicResult, load_stored as load_apple_music,
};
use mineral_channel_bilibili::{
    BilibiliChannel, Result as BilibiliResult, load_stored as load_bilibili,
};
use mineral_channel_core::MusicChannel;
use mineral_channel_local::LocalLibrary;
use mineral_channel_mineral::MineralChannel;
use mineral_channel_netease::{
    NeteaseChannel, Result as NeteaseResult, load_stored as load_netease,
};
use mineral_cli::{Args, Command};
use mineral_config::ConfigWarning;
use mineral_model::SourceKind;
use mineral_playback::{PlaybackProvider, PlaybackRegistry};
use mineral_server::config::{
    AppleMusicSection, BilibiliSection, DaemonLoad, NeteaseSection, SourcesConfig,
    load_daemon_with_vm,
};
use mineral_server::{ScriptParts, ServerStore, SourceBackends};
use tokio::runtime::Runtime;

use crate::error::{Error, Result};

mod error;
mod os;

/// 全局分配器换成 dhat,供 `dhat::Profiler` 记录每次分配的调用栈 + 字节(仅 `dhat-heap`
/// feature 构建时生效);无 Profiler 时透传,故 daemon 进程不受影响。
#[cfg(feature = "dhat-heap")]
#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(report) => {
            // main 返回 ExitCode 后 color-eyre 不再代打报告:自己走它已安装的 handler。
            eprintln!("{report:?}");
            ExitCode::FAILURE
        }
    }
}

/// actural run
fn run() -> color_eyre::Result<ExitCode> {
    color_eyre::install()?;
    let _log_guard = mineral_log::init().wrap_err("init log")?;

    let args = Args::parse();
    match args.command {
        Some(Command::Serve) => Ok(os::run_daemon().map(|()| ExitCode::SUCCESS)?),
        Some(command) => Ok(mineral_cli::run(command)?),
        None => {
            #[cfg(feature = "dhat-heap")]
            let _dhat = dhat::Profiler::new_heap();
            let runtime = named_runtime("mineral-rt")?;
            Ok(runtime.block_on(run_tui()).map(|()| ExitCode::SUCCESS)?)
        }
    }
}

/// 建一个具名的多线程 tokio runtime —— 行为等价默认 `Runtime::new()`(worker 数 =
/// CPU 核数、enable_all),只是给线程起名,便于 `top -H` / perf 里把 mineral 的 tokio
/// 线程跟 isahc-agent、`mineral-audio-rt` 等区分开。
///
/// # Params:
///   - `name`: runtime 线程名(async worker 与 blocking 池线程共用此名 —— tokio 的
///     builder 不单独区分二者)
///
/// # Return:
///   构造好的 runtime;底层 builder 失败时冒泡。
fn named_runtime(name: &'static str) -> Result<Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name(name)
        .build()
        .map_err(Error::Runtime)
}

/// start the server
pub(crate) fn serve_blocking() -> Result<()> {
    let runtime = named_runtime("mineral-daemon-rt")?;
    let result = (|| -> Result<()> {
        // 同步加载在进入异步执行器前完成,只读取 daemon.lua。
        // ScriptRuntime 启动时调用 daemon.lua 的 setup。
        // 成功的 VM 随 ScriptParts 移交脚本线程,不读取客户端文件。
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (push_tx, push_rx) = tokio::sync::mpsc::unbounded_channel();
        let host = mineral_script::ScriptHost::new(cmd_tx.clone(), push_tx.clone());
        let dir = mineral_paths::config_dir()?;
        let daemon_path = dir.join("daemon.lua");
        let loaded = load_daemon_with_vm(&daemon_path, |lua| {
            mineral_script::install_daemon_api(lua, &host)
        })?;
        log_config_warnings(&loaded.warnings);

        runtime.block_on(async {
            let DaemonLoad {
                config,
                vm,
                tree: daemon_tree,
                ..
            } = loaded;
            let script = ScriptParts::new(vm, host, cmd_tx, cmd_rx, push_tx, push_rx);
            let persist = open_persist().await;
            let sources = build_sources(&persist, config.sources())?;
            mineral_cli::serve_run(sources, persist, config, script, daemon_tree, daemon_path)
                .await?;
            Ok(())
        })
    })();
    if let Err(e) = &result {
        mineral_log::error!(target: "daemon", error = mineral_log::chain(e), "daemon 启动失败");
    }
    result
}

/// 打开持久化数据库;失败降级为 disabled(warn,不阻断 daemon)。
///
/// # Return:
///   成功返回启用的句柄,失败或路径解析错误返回 disabled 句柄。
async fn open_persist() -> ServerStore {
    match mineral_paths::data_dir() {
        Ok(dir) => {
            if let Err(e) = tokio::fs::create_dir_all(&dir).await {
                mineral_log::warn!(
                    target: "daemon",
                    error = mineral_log::chain(&e),
                    "建数据目录失败,持久化降级"
                );
                return ServerStore::disabled();
            }
            match ServerStore::open(&dir.join("mineral.db")).await {
                Ok(p) => p,
                Err(e) => {
                    mineral_log::warn!(
                        target: "daemon",
                        error = mineral_log::chain(&e),
                        "打开持久化数据库失败,降级 disabled"
                    );
                    ServerStore::disabled()
                }
            }
        }
        Err(e) => {
            mineral_log::warn!(
                target: "daemon",
                error = mineral_log::chain(&e),
                "定位数据目录失败,持久化降级"
            );
            ServerStore::disabled()
        }
    }
}

/// 起 TUI:优先 attach 已有 daemon、没有则 spawn 一个独立 daemon 再 attach;
/// channels / playback / persist 都由 daemon 进程持有,TUI 进程不构造音乐源。
async fn run_tui() -> Result<()> {
    Ok(mineral_tui::run().await?)
}

/// 把配置或 daemon 入口加载告警逐条落日志(TUI 自举告警另有 toast)。
fn log_config_warnings(warnings: &[ConfigWarning]) {
    for warning in warnings {
        mineral_log::warn!(
            target: "config",
            error = mineral_log::chain(warning),
            "配置或脚本入口加载问题"
        );
    }
}

/// 目录查询和播放共用同一来源实例。单个来源初始化失败时，其他来源仍可用。
fn build_sources(persist: &ServerStore, sources: &SourcesConfig) -> Result<SourceBackends> {
    let mut channels = Vec::<Arc<dyn MusicChannel>>::new();
    let mut providers = Vec::<Arc<dyn PlaybackProvider>>::new();
    // 聚合收藏排在歌单列表首位，曲目由各自的来源播放。
    channels.push(Arc::new(MineralChannel::new(Arc::new(persist.clone()))));
    match mineral_paths::data_dir() {
        Ok(data_dir) => {
            let library = Arc::new(LocalLibrary::new(
                Arc::new(persist.scope(SourceKind::LOCAL)),
                data_dir.join("local-covers"),
                sources.local().roots().clone(),
            ));
            channels.push(library.clone());
            providers.push(library);
        }
        Err(error) => warn_source_skipped("local", &error),
    }
    match build_apple_music(persist, sources.am()) {
        Ok(Some(apple)) => {
            channels.push(apple.clone());
            providers.push(apple);
        }
        Ok(None) => {}
        Err(error) => warn_source_skipped("Apple Music", &error),
    }
    match build_netease(persist, sources.netease()) {
        Ok(Some(netease)) => {
            channels.push(netease.clone());
            providers.push(netease);
        }
        Ok(None) => mineral_log::info!(target: "channel", "netease 未登录,跳过"),
        Err(error) => warn_source_skipped("netease", &error),
    }
    // B站 guest 模式无需登录即可搜索/详情/取流,故恒尝试构建。
    match build_bilibili(persist, sources.bilibili()) {
        Ok(bilibili) => {
            channels.push(bilibili.clone());
            providers.push(bilibili);
        }
        Err(error) => warn_source_skipped("bilibili", &error),
    }
    Ok(SourceBackends::builder()
        .channels(channels)
        .playback(PlaybackRegistry::new(providers)?)
        .build())
}

/// 报告单个来源初始化失败并跳过它；不输出可能包含凭证内容的底层错误链。
fn warn_source_skipped(source: &str, error: &dyn StdError) {
    mineral_log::warn!(target: "channel", source, %error, "音乐来源初始化失败，已跳过");
    eprintln!("{source} 初始化失败，已跳过：{error}");
}

/// Metadata and playback share one account client; device files are not read at startup.
fn build_apple_music(
    persist: &ServerStore,
    section: &AppleMusicSection,
) -> AppleMusicResult<Option<Arc<AppleMusicChannel>>> {
    let Some(auth) = load_apple_music()? else {
        return Ok(None);
    };
    let config = mineral_cli::apple_music_config_from(section);
    let channel = AppleMusicChannel::with_credential(
        &config,
        auth,
        Some(Arc::new(persist.scope(SourceKind::APPLE_MUSIC))),
    )?;
    Ok(Some(Arc::new(channel)))
}

/// 构造 B站 channel；有已存凭证时带登录态，否则使用 guest 模式。
///
/// guest 模式可访问搜索、详情与取流等公开端点；登录态额外提供我的收藏夹与高码率。
///
/// # Params:
///   - `persist`: 服务端存储；只向 B站注入其来源空间。
///   - `bilibili`: B站源段配置(timeout / proxy / 并发)。
fn build_bilibili(
    persist: &ServerStore,
    bilibili: &BilibiliSection,
) -> BilibiliResult<Arc<BilibiliChannel>> {
    let bc = mineral_cli::bilibili_config_from(bilibili);
    let channel = match load_bilibili()? {
        Some(auth) => BilibiliChannel::with_credential(
            &bc,
            &auth,
            Some(Arc::new(persist.scope(SourceKind::BILIBILI))),
        )?,
        None => BilibiliChannel::new(&bc)?,
    };
    Ok(Arc::new(channel))
}

/// 读本地凭证 → 构造 [`NeteaseChannel`];没凭证返回 `Ok(None)`(尚未登录,正常)。
/// 早返回在构造 `NeteaseConfig` 之前 —— config 注入不改未登录降级路径。
///
/// # Params:
///   - `persist`: 服务端存储；只向网易云注入其来源空间。
///   - `netease`: 网易云源段配置(timeout / proxy / 并发)。
fn build_netease(
    persist: &ServerStore,
    netease: &NeteaseSection,
) -> NeteaseResult<Option<Arc<NeteaseChannel>>> {
    let Some(auth) = load_netease()? else {
        return Ok(None);
    };
    let nc = mineral_cli::netease_config_from(netease);
    let channel = NeteaseChannel::with_credential(
        &nc,
        &auth.music_u,
        auth.user_id,
        Some(Arc::new(persist.scope(SourceKind::NETEASE))),
    )?;
    Ok(Some(Arc::new(channel)))
}
