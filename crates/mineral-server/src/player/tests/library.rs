//! 自建歌单写入、曲库快照变换和聚合收藏。

use std::slice;
use std::sync::Arc;
use std::time::{Duration, Instant};

use color_eyre::eyre::{bail, eyre};
use mineral_channel_core::MusicChannel;
use mineral_channel_mineral::{MineralChannel, favorites_playlist_id};
use mineral_model::{Playlist, PlaylistId, SongId, SourceKind};
use mineral_protocol::{Event, LibraryEvent, PlaylistOp};
use mineral_script::mlua::{Function, Lua};
use mineral_script::{
    ScriptHost, ScriptRuntime, ScriptSender, WatchdogConfig, install_daemon_api, registry,
};
use mineral_stats::{Actor, StatsStore};
use mineral_test::mock::DetailChannel;
use mineral_test::{song, with_name};
use pretty_assertions::assert_eq;
use rustc_hash::FxHashSet;
use tokio::sync::{broadcast, mpsc};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use super::backends::RecordingChannel;
use super::fixtures::{
    config_and_downloads, core_with_channels, core_with_events, core_with_events_stats,
    core_with_persist, test_core,
};
use crate::config::DaemonConfig;
use crate::media_cache::MediaCache;
use crate::persistence::ServerStore;
use crate::player::PlayerHandle;
use crate::{ScriptParts, StatsRecorder, params_from_config};

fn drain_library_events(rx: &mut broadcast::Receiver<Event>) -> Vec<LibraryEvent> {
    let mut out = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let Event::Library(event) = ev {
            out.push(*event);
        }
    }
    out
}

/// 保存队列后，操作回执和合并快照应指向同一张新歌单。
#[tokio::test]
async fn playlist_write_returns_id_and_triggers_refetch() -> color_eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let persist = ServerStore::open(&dir.path().join("t.db")).await?;
    let channel = MineralChannel::new(Arc::new(persist.clone()));
    let core = core_with_channels(
        vec![Arc::new(channel)],
        persist,
        /*music_dir*/ None,
        MediaCache::disabled(),
    )?;
    let mut rx = core.notify().subscribe();
    let op = PlaylistOp::SaveQueue {
        name: String::from("新歌单"),
    };
    let id = core
        .library()
        .playlist_operation(op, || vec![song("42")])
        .await?
        .ok_or_else(|| eyre!("保存队列应返回新歌单 id"))?;
    let snapshot = wait_snapshot(&mut rx).await?;
    assert!(
        snapshot
            .iter()
            .any(|list| list.id == id && list.name == "新歌单"),
        "写成功后应重拉并推合并快照"
    );
    Ok(())
}

/// 极简歌单(netease 源)。
fn named_playlist(id: &str, name: &str) -> Playlist {
    Playlist::builder()
        .id(PlaylistId::new(SourceKind::NETEASE, id))
        .name(name.to_owned())
        .build()
}

async fn wait_snapshot(rx: &mut broadcast::Receiver<Event>) -> color_eyre::Result<Vec<Playlist>> {
    timeout(Duration::from_secs(5), async {
        loop {
            if let Event::Library(event) = rx.recv().await?
                && let LibraryEvent::LibrarySnapshot { playlists } = *event
            {
                return Ok(playlists);
            }
        }
    })
    .await?
}

/// 组装带 curate registry 函数的 core(模拟 config 管线摘取结果):
/// per-source 函数按源名入表、跨源函数入独立键,channel 返回给定歌单。
fn core_with_curate(
    per_source: &[(&str, &str)],
    merged: Option<&str>,
    playlists: Vec<Playlist>,
) -> color_eyre::Result<(PlayerHandle, ScriptRuntime)> {
    let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
    let (push_tx, _push_rx) = mpsc::unbounded_channel();
    let host = ScriptHost::new(cmd_tx, push_tx);
    let lua = Lua::new();
    install_daemon_api(&lua, &host)?;
    let fns = lua.create_table()?;
    for (source, src) in per_source {
        fns.set(*source, lua.load(*src).eval::<Function>()?)?;
    }
    lua.set_named_registry_value(registry::CURATE_PLAYLISTS_SOURCE_FNS, fns)?;
    if let Some(src) = merged {
        lua.set_named_registry_value(
            registry::CURATE_PLAYLISTS_MERGED_FN,
            lua.load(src).eval::<Function>()?,
        )?;
    }
    let sender = ScriptSender::detached();
    let watchdog = WatchdogConfig::builder()
        .instruction_interval(10_000)
        .soft_wall(Duration::from_millis(200))
        .hard_wall(Duration::from_secs(1))
        .build();
    let runtime = ScriptRuntime::spawn(lua, host, watchdog, &sender)?;
    let core = core_with_events(
        vec![Arc::new(RecordingChannel {
            liked_ids: None,
            playlists: Some(playlists),
        })],
        ServerStore::disabled(),
        /*music_dir*/ None,
        MediaCache::disabled(),
        broadcast::channel(/*capacity*/ 8).0,
        Some(sender),
    )?;
    Ok((core, runtime))
}

/// 无脚本:各源列表进聚合态,client 收 identity 透传的合并快照。
#[tokio::test(flavor = "multi_thread")]
async fn library_snapshot_identity_without_script() -> color_eyre::Result<()> {
    let core = core_with_channels(
        vec![Arc::new(RecordingChannel {
            liked_ids: None,
            playlists: Some(vec![
                named_playlist("p1", "日常"),
                named_playlist("p2", "稍后再看"),
            ]),
        })],
        ServerStore::disabled(),
        /*music_dir*/ None,
        MediaCache::disabled(),
    )?;
    let mut rx = core.notify().subscribe();
    core.library().load_library();
    let snapshot = wait_snapshot(&mut rx).await?;
    let names = snapshot
        .iter()
        .map(|p| p.name.as_str())
        .collect::<Vec<&str>>();
    assert_eq!(names, vec!["日常", "稍后再看"], "无 transform 原样透传");
    Ok(())
}

/// curate 全链:per-source 过滤 + 跨源改名都落到快照。
#[tokio::test(flavor = "multi_thread")]
async fn library_snapshot_applies_curate_functions() -> color_eyre::Result<()> {
    let (core, _runtime) = core_with_curate(
        &[(
            "netease",
            r#"function(lists)
                    local keep = {}
                    for _, p in ipairs(lists) do
                        if p.name ~= "稍后再看" then keep[#keep + 1] = p end
                    end
                    return keep
                end"#,
        )],
        Some(
            r#"function(all)
                    for _, p in ipairs(all) do p.name = "[" .. p.name .. "]" end
                    return all
                end"#,
        ),
        vec![
            named_playlist("p1", "日常"),
            named_playlist("p2", "稍后再看"),
        ],
    )?;
    let mut rx = core.notify().subscribe();
    core.library().load_library();
    let snapshot = wait_snapshot(&mut rx).await?;
    let names = snapshot
        .iter()
        .map(|p| p.name.as_str())
        .collect::<Vec<&str>>();
    assert_eq!(
        names,
        vec!["[日常]"],
        "per-source 滤掉稍后再看,跨源函数改名"
    );
    Ok(())
}

/// 拉取失败(NotSupported)也给结论:空贡献快照照常推,初始完备不卡死。
#[tokio::test(flavor = "multi_thread")]
async fn library_failure_concludes_with_empty_snapshot() -> color_eyre::Result<()> {
    // RecordingChannel 未配置歌单，my_playlists 返回 NotSupported。
    let core = test_core()?;
    let mut rx = core.notify().subscribe();
    core.library().load_library();
    let snapshot = wait_snapshot(&mut rx).await?;
    assert!(snapshot.is_empty(), "失败源空贡献,快照为空但必须到达");
    Ok(())
}

/// 脚本 `library.playlists` 在初始完备前停靠,完备时刻统一 resolve
/// (daemon.lua 顶层查询;快照与 client 同为出口变换结果)。
#[tokio::test(flavor = "multi_thread")]
async fn library_playlists_query_parks_until_complete() -> color_eyre::Result<()> {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (push_tx, push_rx) = mpsc::unbounded_channel();
    let host = ScriptHost::new(cmd_tx.clone(), push_tx.clone());
    let lua = Lua::new();
    install_daemon_api(&lua, &host)?;
    // 顶层调用:此刻聚合态必然未完备 → daemon 侧停靠。
    lua.load(
        r#"
            local mineral = require("mineral.daemon")
            mineral.library.playlists(function(ps, err)
                assert(err == nil and #ps == 1 and ps[1].id == "netease:p1")
                mineral.player.set_volume(37)
            end)
            "#,
    )
    .exec()?;
    let parts = ScriptParts::new(Some(lua), host, cmd_tx, cmd_rx, push_tx, push_rx);
    let sender = parts.sender().clone();
    let watchdog = WatchdogConfig::builder()
        .instruction_interval(10_000)
        .soft_wall(Duration::from_millis(200))
        .hard_wall(Duration::from_secs(1))
        .build();
    let channels: Vec<Arc<dyn MusicChannel>> = vec![Arc::new(RecordingChannel {
        liked_ids: None,
        playlists: Some(vec![named_playlist("p1", "日常")]),
    })];
    let (runtime, pumps) = parts.spawn_runtime(watchdog);
    let _runtime = runtime.ok_or_else(|| eyre!("应有脚本线程"))?;
    let (hub_tx, _hub_rx) = broadcast::channel(/*capacity*/ 8);
    let core = core_with_events(
        channels,
        ServerStore::disabled(),
        /*music_dir*/ None,
        MediaCache::disabled(),
        hub_tx.clone(),
        Some(sender),
    )?;
    let (config, downloads) = config_and_downloads(&core)?;
    let _reload = pumps.start(core.clone(), downloads, config, hub_tx);
    core.library().load_library();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if core.audio_snapshot().volume_pct == 37 {
            return Ok(());
        }
        if Instant::now() > deadline {
            bail!("超时:停靠 query 未将完整快照交给脚本回调");
        }
        sleep(Duration::from_millis(10)).await;
    }
}

/// toggle_favorite 以本地 persist 为事实来源:即使该源 channel 的远端镜像
/// (`set_loved`)返回 NotSupported(如 bilibili / 未登录),本地也必写。
/// 回归:曾把写绕道 channel.set_loved,NotSupported 时本地一个字没写 → 按 f 假反馈。
#[tokio::test]
async fn toggle_favorite_persists_locally_even_when_remote_unsupported() -> color_eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let persist = ServerStore::open(&dir.path().join("t.db")).await?;
    // RecordingChannel(源 NETEASE)的 set_loved 用 trait 默认 → NotSupported。
    let core = core_with_persist(persist.clone())?;
    let track = song("42");
    let id = track.id.clone();
    let scope = persist.scope(SourceKind::NETEASE);
    assert!(!scope.is_loved(&id).await?, "初始未收藏");

    let mut rx = core.notify().subscribe();
    let new = core.library().toggle_favorite(&track, Actor::User).await?;
    assert!(new, "toggle 返回新态 true");
    assert!(
        scope.is_loved(&id).await?,
        "远端镜像 NotSupported,本地 persist 仍必写 loved"
    );
    // 携带整首 Song 的意义:love 落地时 meta 顺手入库,聚合视图离线可重建。
    assert!(
        scope.get_meta(&id).await?.is_some(),
        "toggle 应顺手 upsert_meta"
    );
    // toggle 后推 canonical(供装饰自愈,不只靠 client 乐观翻转)。
    let events = drain_library_events(&mut rx);
    let pushed = events
        .iter()
        .rev()
        .find_map(|e| match e {
            LibraryEvent::LikedSongIdsFetched { source, ids } if *source == SourceKind::NETEASE => {
                Some(ids)
            }
            _ => None,
        })
        .ok_or_else(|| eyre!("toggle 后应推 canonical favorited 集"))?;
    assert!(pushed.contains(&id), "推的 canonical 应含刚收藏的歌");

    let new2 = core.library().toggle_favorite(&track, Actor::User).await?;
    assert!(!new2, "再 toggle 回 false");
    assert!(!scope.is_loved(&id).await?, "本地 persist 已取消");
    Ok(())
}

/// 收藏变化后，详情和目录快照分别更新聚合歌单的曲目和计数。
/// 自建歌单保留在列表中，但不重推其曲目详情。
#[tokio::test(flavor = "multi_thread")]
async fn toggle_favorite_repushes_aggregate_playlist() -> color_eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let persist = ServerStore::open(&dir.path().join("t.db")).await?;
    let track = song("agg1");
    let saved_id = persist
        .create_user_playlist("Saved", slice::from_ref(&track))
        .await?;
    let channels: Vec<Arc<dyn MusicChannel>> = vec![
        Arc::new(RecordingChannel::default()),
        Arc::new(MineralChannel::new(Arc::new(persist.clone()))),
    ];
    let core = core_with_channels(
        channels,
        persist,
        /*music_dir*/ None,
        MediaCache::disabled(),
    )?;
    let mut rx = core.notify().subscribe();
    core.library().toggle_favorite(&track, Actor::User).await?;
    let events = drain_library_events(&mut rx);
    let favorites_id = favorites_playlist_id();
    let details = events
        .iter()
        .filter_map(|e| match e {
            LibraryEvent::PlaylistDetailFetched { id, detail, .. } => Some((id, &detail.playlist)),
            _ => None,
        })
        .collect::<Vec<_>>();
    let [(id, detail)] = details.as_slice() else {
        bail!("应只推送聚合收藏歌单的详情，实际收到 {} 条", details.len());
    };
    assert_eq!(*id, &favorites_id);
    assert_eq!(detail.entries.len(), 1);
    assert_eq!(
        detail.entries.first().map(|entry| &entry.song.id),
        Some(&track.id),
        "聚合曲目保留原源 id"
    );

    let snapshot = events
        .iter()
        .rev()
        .find_map(|e| match e {
            LibraryEvent::LibrarySnapshot { playlists } => Some(playlists),
            _ => None,
        })
        .ok_or_else(|| eyre!("toggle 后应产出 LibrarySnapshot"))?;
    let fav = snapshot
        .iter()
        .find(|p| p.id == favorites_id)
        .ok_or_else(|| eyre!("快照应含 mineral 聚合歌单"))?;
    assert_eq!(fav.track_count, 1, "sidebar 计数跟随收藏数");
    assert!(snapshot.iter().any(|p| p.id == saved_id));
    Ok(())
}

/// 显式 `set_favorite(true)` 是 transition API：相同状态第二次调用不重复 push canonical，
/// 也不重复写 love_changes event。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_favorite_same_state_is_event_idempotent() -> color_eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let persist = ServerStore::open(&dir.path().join("t.db")).await?;
    let stats = StatsStore::open(&dir.path().join("stats.db")).await?;
    let params = params_from_config(DaemonConfig::defaults()?.stats());
    let (recorder, _actor) = StatsRecorder::spawn(stats.clone(), params);
    let channel: Arc<dyn MusicChannel> = Arc::new(RecordingChannel::default());
    let core = core_with_events_stats(
        vec![channel],
        persist,
        /*music_dir*/ None,
        MediaCache::disabled(),
        broadcast::channel(/*capacity*/ 8).0,
        /*script*/ None,
        recorder.clone(),
    )?;
    let id = SongId::new(SourceKind::NETEASE, "same-state");
    let mut rx = core.notify().subscribe();

    core.library().set_favorite(&id, true, Actor::User).await?;
    core.library().set_favorite(&id, true, Actor::User).await?;

    let pushes = drain_library_events(&mut rx)
        .into_iter()
        .filter(|event| {
            matches!(
                event,
                LibraryEvent::LikedSongIdsFetched { source, .. }
                    if *source == SourceKind::NETEASE
            )
        })
        .count();
    assert_eq!(pushes, 1, "same-state set 不重复 push canonical");
    recorder.flush().await;
    let summary = stats.event_summary(0..i64::MAX, /*limit*/ 10).await?;
    assert_eq!(
        summary
            .love_by_origin
            .iter()
            .find(|bucket| bucket.label == "user")
            .map(|bucket| bucket.count),
        Some(1),
        "same-state set 不重复写 user LoveChange"
    );
    Ok(())
}

/// set_favorite(script/CLI love,只握 id)收藏一首 persist 里没 meta 的歌:触发后台补 meta
/// 任务向其源 channel 拉 detail 回填,聚合视图才能离线重建它(sync / script 共用这条后台任务)。
#[tokio::test(flavor = "multi_thread")]
async fn set_favorite_backfills_missing_meta() -> color_eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let persist = ServerStore::open(&dir.path().join("t.db")).await?;
    let id = SongId::new(SourceKind::NETEASE, "lua1");
    let full = with_name(song("lua1"), "From Detail");
    let channels: Vec<Arc<dyn MusicChannel>> = vec![
        Arc::new(DetailChannel::new(SourceKind::NETEASE, vec![full])),
        Arc::new(MineralChannel::new(Arc::new(persist.clone()))),
    ];
    let core = core_with_channels(
        channels,
        persist.clone(),
        /*music_dir*/ None,
        MediaCache::disabled(),
    )?;

    let scope = persist.scope(SourceKind::NETEASE);
    assert!(scope.get_meta(&id).await?.is_none(), "初始无 meta");

    core.library().set_favorite(&id, true, Actor::User).await?;

    // 补 meta 是后台单飞任务(异步 spawn),轮询到它把 meta 写进 persist。
    let deadline = Instant::now() + Duration::from_secs(5);
    let meta = loop {
        if let Some(meta) = scope.get_meta(&id).await? {
            break meta;
        }
        if Instant::now() >= deadline {
            bail!("后台补 meta 超时未写入");
        }
        sleep(Duration::from_millis(5)).await;
    };
    assert_eq!(meta.name, "From Detail", "补的是 channel detail 返回的歌名");
    Ok(())
}

/// 后台补 meta 是 source-neutral 的:一次 spawn 扫全部源,netease + bilibili 各自缺 meta 的
/// 歌都经**各自** channel 的 songs_detail 补上(单飞一个 worker 覆盖多源,无源特判)。
#[tokio::test(flavor = "multi_thread")]
async fn meta_backfill_covers_all_sources() -> color_eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let persist = ServerStore::open(&dir.path().join("t.db")).await?;
    let n_id = SongId::new(SourceKind::NETEASE, "n1");
    let b_id = SongId::new(SourceKind::BILIBILI, "b1");
    let n_full = with_name(song("n1"), "Netease Song");
    let mut b_full = with_name(song("b1"), "Bili Song");
    b_full.id = b_id.clone();
    let channels: Vec<Arc<dyn MusicChannel>> = vec![
        Arc::new(DetailChannel::new(SourceKind::NETEASE, vec![n_full])),
        Arc::new(DetailChannel::new(SourceKind::BILIBILI, vec![b_full])),
        Arc::new(MineralChannel::new(Arc::new(persist.clone()))),
    ];
    let core = core_with_channels(
        channels,
        persist.clone(),
        /*music_dir*/ None,
        MediaCache::disabled(),
    )?;

    // 两源各 love 一首、均无 meta。
    persist
        .scope(SourceKind::NETEASE)
        .set_loved(&n_id, true)
        .await?;
    persist
        .scope(SourceKind::BILIBILI)
        .set_loved(&b_id, true)
        .await?;

    core.library().spawn_meta_backfill();

    // 轮询到两源的 meta 都被后台任务补上。
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let n = persist.scope(SourceKind::NETEASE).get_meta(&n_id).await?;
        let b = persist.scope(SourceKind::BILIBILI).get_meta(&b_id).await?;
        if n.is_some() && b.is_some() {
            break;
        }
        if Instant::now() >= deadline {
            bail!("后台补 meta 超时:两源未都补上");
        }
        sleep(Duration::from_millis(5)).await;
    }
    Ok(())
}

/// sync_favorites 把远端红心导入本地 persist(add-only,不删本地),并向 event hub
/// 推 canonical(persist)favorited 集。新导入只记一次 origin=import；相同 snapshot
/// 再同步时零 insert、零 reorder、零重复 import event。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sync_favorites_imports_remote_add_only_and_emits() -> color_eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let persist = ServerStore::open(&dir.path().join("t.db")).await?;
    let stats = StatsStore::open(&dir.path().join("stats.db")).await?;
    let params = params_from_config(DaemonConfig::defaults()?.stats());
    let (recorder, _actor) = StatsRecorder::spawn(stats.clone(), params);
    let local_only = SongId::new(SourceKind::NETEASE, "B");
    persist
        .scope(SourceKind::NETEASE)
        .set_loved(&local_only, /*loved*/ true)
        .await?;
    let remote_only = SongId::new(SourceKind::NETEASE, "A");
    let remote = FxHashSet::from_iter([remote_only.clone()]);
    let channel: Arc<dyn MusicChannel> = Arc::new(RecordingChannel {
        liked_ids: Some(remote),
        playlists: None,
    });
    let core = core_with_events_stats(
        vec![Arc::clone(&channel)],
        persist.clone(),
        /*music_dir*/ None,
        MediaCache::disabled(),
        broadcast::channel(/*capacity*/ 8).0,
        /*script*/ None,
        recorder.clone(),
    )?;
    let mut rx = core.notify().subscribe();
    let generation = CancellationToken::new();
    core.library()
        .sync_favorites(channel.as_ref(), &generation)
        .await;
    core.library()
        .sync_favorites(channel.as_ref(), &generation)
        .await;

    let ids = persist.scope(SourceKind::NETEASE).loved_ids().await?;
    assert!(ids.contains(&remote_only), "远端 A 应导入本地");
    assert!(ids.contains(&local_only), "本地独有 B 不被删(本地为准)");
    assert_eq!(ids.len(), 2, "persist 应为 A ∪ B");

    let events = drain_library_events(&mut rx);
    let last = events
        .iter()
        .rev()
        .find_map(|e| match e {
            LibraryEvent::LikedSongIdsFetched { source, ids } if *source == SourceKind::NETEASE => {
                Some(ids)
            }
            _ => None,
        })
        .ok_or_else(|| eyre!("应向 client 推 canonical favorited 集"))?;
    assert!(
        last.contains(&remote_only) && last.contains(&local_only),
        "推给 client 的应是 persist canonical 集(A ∪ B)"
    );
    recorder.flush().await;
    let summary = stats.event_summary(0..i64::MAX, /*limit*/ 10).await?;
    assert_eq!(
        summary
            .love_by_origin
            .iter()
            .find(|bucket| bucket.label == "import")
            .map(|bucket| bucket.count),
        Some(1),
        "远端 A 首次导入记一次 origin=import；第二次幂等同步不重复记"
    );
    Ok(())
}
