//! `mineral serve`：加载 daemon.lua，装配来源，监听本地 socket 并在退出时收尾。

use std::path::PathBuf;
use std::time::Duration;

use mineral_runtime::Spawner;
use mineral_script::{ScriptHost, WatchdogConfig, install_daemon_api};
use mineral_server::config::{DaemonBase, DaemonConfig, load_daemon_with_vm};
use mineral_server::{ScriptParts, Server, ServerStore, resolve_audio_mode, spawn_script_reloader};
use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::mpsc::unbounded_channel;

use crate::error::{Error, Result};
use crate::{named_runtime, sources};

/// 停机时等待埋点 actor 结算末尾一行的时限。
const STATS_JOIN_TIMEOUT: Duration = Duration::from_secs(2);

/// 由平台入口选择线程；进入异步执行器前完成文件读取与 Lua 求值。
pub(crate) fn run() -> Result<()> {
    start().inspect_err(|error| {
        mineral_log::error!(target: "daemon", error = mineral_log::chain(error), "daemon 运行失败");
    })
}

fn start() -> Result<()> {
    let runtime = named_runtime("mineral-daemon-rt")?;
    let (cmd_tx, cmd_rx) = unbounded_channel();
    let (push_tx, push_rx) = unbounded_channel();
    let host = ScriptHost::new(cmd_tx.clone(), push_tx.clone());
    let path = mineral_paths::config_dir()?.join("daemon.lua");
    let loaded = load_daemon_with_vm(&path, |lua| install_daemon_api(lua, &host))?;
    for warning in &loaded.warnings {
        mineral_log::warn!(target: "config", error = mineral_log::chain(warning), "配置或脚本入口加载问题");
    }
    let script = ScriptParts::new(loaded.vm, host, cmd_tx, cmd_rx, push_tx, push_rx);
    runtime.block_on(serve(runtime.spawner(), loaded.base, script, path))
}

async fn open_persist() -> Result<ServerStore> {
    let dir = mineral_paths::data_dir()?;
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|source| Error::Io {
            operation: "create data directory",
            path: dir.clone(),
            source,
        })?;
    Ok(ServerStore::open(&dir.join("mineral.db")).await?)
}

/// SIGINT、SIGTERM 与 IPC 关停共用收尾路径：结算埋点、关闭服务、删除 socket。
async fn serve(
    spawner: Spawner,
    base: DaemonBase,
    script: ScriptParts,
    daemon_path: PathBuf,
) -> Result<()> {
    let config = base.config();
    let persist = open_persist().await.unwrap_or_else(|error| {
        mineral_log::warn!(target: "daemon", error = mineral_log::chain(&error), "持久化初始化失败，已禁用");
        ServerStore::disabled()
    });
    let sources = sources::build(&persist, config.sources())?;
    mineral_log::info!(target: "daemon", "starting mineral daemon");
    // 信号 handler 必须在 bind 之前装好:unix socket 一 bind,client 就能连上(连接进
    // backlog,无需 accept),并可能立刻请求退出。若此刻 handler 还没装(Server::spawn
    // 的 audio 初始化耗时不短),SIGTERM 会走默认处置直接杀进程 —— stale socket 残留、
    // audio / MPRIS 收尾全跳过。提前装好即可关掉这段竞态窗口。
    let mut term = signal(SignalKind::terminate()).map_err(|source| Error::Signal {
        operation: "install SIGTERM handler",
        source,
    })?;
    let mut interrupt = signal(SignalKind::interrupt()).map_err(|source| Error::Signal {
        operation: "install SIGINT handler",
        source,
    })?;

    let socket_path = mineral_paths::socket_path()?;
    prepare_socket(&socket_path).await?;
    let listener = UnixListener::bind(&socket_path).map_err(|source| Error::Io {
        operation: "bind daemon socket",
        path: socket_path.clone(),
        source,
    })?;
    mineral_log::info!(target: "daemon", socket_path = %socket_path.display(), "unix socket bound");
    println!("mineral daemon listening on {}", socket_path.display());

    // `MINERAL_AUDIO_NULL` 强制 null 后端(无设备 e2e / headless 确定性复现降级);
    // 否则按 config 的 `audio.backend` 落(env 命中短路 config)。env 只在 binary 边缘读。
    let audio_mode = resolve_audio_mode(
        std::env::var_os("MINERAL_AUDIO_NULL").is_some(),
        *config.audio().backend(),
    );
    // 脚本线程先于 Server 起(只需 VM + host);其投递句柄喂给 Server 的事件
    // 出口。runtime 句柄持有到本函数结束 —— Drop = 停机 + join。
    let watchdog = WatchdogConfig::builder()
        .instruction_interval(*config.script().watchdog_instruction_interval())
        .soft_wall(Duration::from_millis(
            *config.script().watchdog_soft_wall_ms(),
        ))
        .hard_wall(Duration::from_millis(
            *config.script().watchdog_hard_wall_ms(),
        ))
        .build();
    // 投递句柄是热重载间接层:daemon 恒持有(初始无脚本也可经重载升级为有)。
    let script_sender = script.sender().clone();
    let (script_runtime, pumps) = script.spawn_runtime(watchdog);
    let (stats, stats_actor) = spawn_recorder(config).await;
    // 留一份句柄给停机路径记 app_lifecycle stop + 发 Shutdown(server 会 move 走原句柄)。
    let stats_stop = stats.clone();
    let server = Server::spawn(
        spawner,
        sources,
        audio_mode,
        persist,
        base,
        Some(script_sender.clone()),
        stats,
    )
    .await?;
    let reload_parts = server.attach_script_pumps(pumps);
    // daemon.lua 热重载；tui.lua 独立由各 TUI 加载。
    spawn_script_reloader(daemon_path, script_runtime, script_sender, reload_parts);
    mineral_log::info!(target: "daemon", "server core initialized");
    // 接入系统媒体服务(MPRIS)。无 D-Bus session 等失败时降级:daemon 照常跑。
    if let Err(e) = server.start_media_service() {
        mineral_log::warn!(target: "media", error = mineral_log::chain(&e), "system media service unavailable");
    }
    let outcome = tokio::select! {
        result = server.serve(listener) => result,
        () = wait_for_signal(&mut term, &mut interrupt) => {
            mineral_log::info!(target: "daemon", "shutdown signal received, stopping daemon");
            Ok(())
        }
        // client 经 IPC 请求关停(`mineral stop` / TUI 的「退出并停止 daemon」),
        // 与信号路径走完全相同的下方收尾。
        () = server.shutdown_requested() => {
            mineral_log::info!(target: "daemon", "shutdown requested by client, stopping daemon");
            Ok(())
        }
    };

    // graceful 收尾:先记 daemon stop 并 flush(保证落库不被进程退出截断),
    // 再释放 server 句柄、等待埋点 actor 并清理 socket。
    mineral_log::info!(target: "daemon", "shutting down");
    stats_stop.daemon_stopped();
    stats_stop.flush().await;
    server.shutdown().await;
    // 埋点优雅停机:发 Shutdown 让 actor 把在播 pending 结算成 stop 行,带超时 await join
    // (在播行丢失由此收窄到仅硬 kill;超时兜底不无限阻塞退出)。
    stats_stop.shutdown().await;
    drop(stats_stop);
    if let Err(e) = tokio::time::timeout(STATS_JOIN_TIMEOUT, stats_actor).await {
        mineral_log::warn!(target: "daemon", error = mineral_log::chain(&e), "埋点 actor join 超时,末尾在播行可能未落库");
    }
    if let Err(e) = tokio::fs::remove_file(&socket_path).await {
        mineral_log::warn!(
            target: "daemon",
            socket_path = %socket_path.display(),
            error = mineral_log::chain(&e),
            "remove socket on shutdown failed"
        );
    } else {
        mineral_log::debug!(target: "daemon", socket_path = %socket_path.display(), "socket cleaned up");
    }
    outcome.map_err(Into::into)
}

/// 等待第一个到达的关闭信号(SIGINT 或 SIGTERM)。
///
/// handler 由 caller 在 bind socket **之前**就装好(`signal(...)` 调用时即安装),
/// 这里只 `recv` 等触发,避免「socket 已可连但 handler 未就绪」的竞态。
///
/// # Params:
///   - `term`: 已安装的 SIGTERM 信号流。
///   - `interrupt`: 已安装的 SIGINT 信号流。
async fn wait_for_signal(term: &mut Signal, interrupt: &mut Signal) {
    tokio::select! {
        _ = term.recv() => {}
        _ = interrupt.recv() => {}
    }
}

/// 检测 stale socket。
///
/// - 不存在 → OK,直接返回
/// - 存在 → 试 connect:
///   - 连得上 → daemon 已活,bail
///   - 连不上(ConnectionRefused / NotFound)→ 残留 socket 文件,删；其他错误保留原始原因。
async fn prepare_socket(path: &std::path::Path) -> Result<()> {
    if !tokio::fs::try_exists(path)
        .await
        .map_err(|source| Error::Io {
            operation: "check daemon socket path",
            path: path.to_path_buf(),
            source,
        })?
    {
        mineral_log::debug!(target: "daemon", "socket path fresh, no cleanup needed");
        return Ok(());
    }
    match UnixStream::connect(path).await {
        Ok(_) => {
            mineral_log::error!(target: "daemon", socket_path = %path.display(), "another daemon already running");
            Err(Error::DaemonRunning {
                path: path.to_path_buf(),
            })
        }
        Err(source)
            if matches!(
                source.kind(),
                std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
            ) =>
        {
            mineral_log::warn!(target: "daemon", socket_path = %path.display(), "removing stale socket");
            tokio::fs::remove_file(path)
                .await
                .map_err(|source| Error::Io {
                    operation: "remove stale socket",
                    path: path.to_path_buf(),
                    source,
                })?;
            Ok(())
        }
        Err(source) => Err(Error::Io {
            operation: "check daemon socket",
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// 起埋点 recorder:开 stats.db(失败降级 disabled no-op)+ 折算采集参数 + spawn actor。
/// 返回 actor 的 `JoinHandle` 供停机路径带超时 await(在播 pending 结算 stop 后退出)。
///
/// # Params:
///   - `config`: Daemon 配置，取 `stats` 段折算；报告口径由离线报告入口读取
///
/// # Return:
///   (recorder 句柄, actor 的 `JoinHandle`);降级路径亦返回可用句柄(打点静默丢弃)
async fn spawn_recorder(
    config: &DaemonConfig,
) -> (mineral_server::StatsRecorder, tokio::task::JoinHandle<()>) {
    let store = match mineral_paths::data_dir() {
        Ok(dir) => match tokio::fs::create_dir_all(&dir).await {
            Ok(()) => match mineral_stats::StatsStore::open(&dir.join("stats.db")).await {
                Ok(store) => store,
                Err(e) => {
                    mineral_log::warn!(target: "daemon", error = mineral_log::chain(&e), "打开 stats.db 失败,埋点降级");
                    mineral_stats::StatsStore::disabled()
                }
            },
            Err(e) => {
                mineral_log::warn!(target: "daemon", error = mineral_log::chain(&e), "建数据目录失败,埋点降级");
                mineral_stats::StatsStore::disabled()
            }
        },
        Err(e) => {
            mineral_log::warn!(target: "daemon", error = mineral_log::chain(&e), "定位数据目录失败,埋点降级");
            mineral_stats::StatsStore::disabled()
        }
    };
    let params = mineral_server::params_from_config(config.stats());
    mineral_server::StatsRecorder::spawn(store, params)
}
