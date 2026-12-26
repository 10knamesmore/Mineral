//! play_song:取链失败 · stale 丢弃 · 本地/远端标记 · 下载后起播。

use std::sync::Arc;
use std::time::Duration;

use crate::persistence::ServerStore;
use mineral_channel_core::MusicChannel;
use mineral_model::{
    AlbumId, AlbumRef, BitRate, LyricLine, Lyrics, PlaybackMediaInfo, Song, SongId, SourceKind,
};
use mineral_playback::{PlaybackProvider, PlaybackRegistry};
use mineral_protocol::{Event, FinishReason, PlayCursor, PlaybackOrigin, PlayerVersions};
use mineral_stats::FinishReason as StatsFinishReason;
use mineral_test::mock::{CannedChannel, UrlChannel, serve_once};
use mineral_test::song;
use pretty_assertions::assert_eq;

use super::backends::{RecordingChannel, test_playback_registry};
use super::fixtures::{
    core_with_events_stats, core_with_events_stats_playback, play, prefetch_next, test_core,
};
use super::waiting::wait_until;
use crate::download::download_song;
use crate::media_cache::MediaCache;
use crate::queue::entries;
use crate::tagging::TaggingQueue;

/// 从起播到自然结束，recorder 将一次完整播放和收听时长写入 stats.db。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn play_records_to_stats_db() -> color_eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let store = mineral_stats::StatsStore::open(&dir.path().join("stats.db")).await?;
    let params = crate::params_from_config(crate::config::DaemonConfig::defaults()?.stats());
    let (recorder, _actor) = crate::StatsRecorder::spawn(store.clone(), params);
    let channels: Vec<Arc<dyn MusicChannel>> = vec![Arc::new(RecordingChannel::default())];
    let core = core_with_events_stats(
        channels,
        ServerStore::disabled(),
        /*music_dir*/ None,
        MediaCache::disabled(),
        tokio::sync::broadcast::channel(/*capacity*/ 8).0,
        /*script*/ None,
        recorder,
    )?;
    let target = song("rec1");
    play(&core, &target).await?;
    core.record_play_end(StatsFinishReason::Eof, 60_000);
    // actor 异步落库,poll 到出现(带超时兜底)。
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while store.totals(0..i64::MAX).await?.plays == 0 {
        if std::time::Instant::now() > deadline {
            color_eyre::eyre::bail!("超时:play 未写进 stats.db");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let totals = store.totals(0..i64::MAX).await?;
    assert_eq!(totals.plays, 1);
    assert_eq!(totals.completed, 1, "自然结束应计一次完播");
    assert_eq!(totals.listen_ms, 60_000);
    Ok(())
}

/// per-song 覆盖:队列级 context 是 Playlist,插队一首带 Manual 覆盖的散曲;播放该散曲
/// 的行记 manual、播放队列曲的行记 playlist —— 插队曲不污染歌单归属。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn insert_next_override_does_not_pollute_queue_context() -> color_eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let store = mineral_stats::StatsStore::open(&dir.path().join("stats.db")).await?;
    let params = crate::params_from_config(crate::config::DaemonConfig::defaults()?.stats());
    let (recorder, _actor) = crate::StatsRecorder::spawn(store.clone(), params);
    let channels: Vec<Arc<dyn MusicChannel>> = vec![Arc::new(RecordingChannel::default())];
    let core = core_with_events_stats(
        channels,
        ServerStore::disabled(),
        /*music_dir*/ None,
        MediaCache::disabled(),
        tokio::sync::broadcast::channel(/*capacity*/ 8).0,
        /*script*/ None,
        recorder,
    )?;
    let queued = song("q1");
    let playlist = mineral_model::PlaylistId::new(SourceKind::NETEASE, "pl");
    core.request(move |core| {
        core.play_queue(
            vec![queued],
            0,
            mineral_stats::QueueContext::Playlist {
                id: playlist,
                name: None,
            },
        )
    })
    .await??;
    // 队列曲:继承队列级 Playlist context。
    core.record_play_end(StatsFinishReason::Eof, 60_000);
    // 插队散曲带 Manual 覆盖:播它的行应记 manual 而非 playlist。
    let inserted = song("ins");
    core.request(move |core| {
        assert!(
            core.queue_insert_next(vec![inserted.clone()], mineral_stats::QueueContext::Manual)
        );
        core.play_song(&inserted);
    })
    .await?;
    core.record_play_end(StatsFinishReason::Eof, 30_000);

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while store.totals(0..i64::MAX).await?.plays < 2 {
        if std::time::Instant::now() > deadline {
            color_eyre::eyre::bail!("超时:两次播放未写进 stats.db");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let contexts = store.top_contexts(0..i64::MAX, None, 0, 10).await?;
    let playlist_slice = contexts
        .iter()
        .find(|c| c.kind == "playlist")
        .ok_or_else(|| color_eyre::eyre::eyre!("应有 playlist 语境:{contexts:?}"))?;
    assert_eq!(playlist_slice.plays, 1, "只队列曲计入歌单,插队曲不污染");
    assert_eq!(playlist_slice.reference.as_deref(), Some("netease:pl"));
    let manual_slice = contexts
        .iter()
        .find(|c| c.kind == "manual")
        .ok_or_else(|| color_eyre::eyre::eyre!("插队曲应记 manual 语境:{contexts:?}"))?;
    assert_eq!(manual_slice.plays, 1, "插队散曲归 manual");
    Ok(())
}

/// 直接点播时，被打断的在播曲结算成 skip 行落库。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_play_settles_interrupted_song() -> color_eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let store = mineral_stats::StatsStore::open(&dir.path().join("stats.db")).await?;
    let params = crate::params_from_config(crate::config::DaemonConfig::defaults()?.stats());
    let (recorder, _actor) = crate::StatsRecorder::spawn(store.clone(), params);
    let channels: Vec<Arc<dyn MusicChannel>> = vec![Arc::new(RecordingChannel::default())];
    let core = core_with_events_stats(
        channels,
        ServerStore::disabled(),
        /*music_dir*/ None,
        MediaCache::disabled(),
        tokio::sync::broadcast::channel(/*capacity*/ 8).0,
        /*script*/ None,
        recorder,
    )?;
    let (a, b) = (song("a"), song("b"));
    core.request(move |core| -> color_eyre::Result<()> {
        core.play_queue(vec![a, b.clone()], 0, mineral_stats::QueueContext::Unknown)?;
        core.play_song(&b);
        Ok(())
    })
    .await??;
    core.record_play_end(StatsFinishReason::Eof, 60_000);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while store.totals(0..i64::MAX).await?.plays < 2 {
        if std::time::Instant::now() > deadline {
            color_eyre::eyre::bail!("超时:被打断曲的 play 行未落库");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let totals = store.totals(0..i64::MAX).await?;
    assert_eq!(totals.plays, 2, "被打断的 a 也落行,不丢");
    assert_eq!(totals.completed, 1, "只有 b 是 eof,a 记 skip");
    Ok(())
}

/// 插播条目的语境取用即消费(同条目二次起播回落队列语境);play_queue 换
/// 队列清空全部覆盖(未播插队曲的陈旧覆盖不得泄漏到新队列的同 id 起播)。
#[tokio::test(flavor = "multi_thread")]
async fn context_override_consumed_once_and_cleared_on_play_queue() -> color_eyre::Result<()> {
    test_core()?
        .request(|core| {
            let playlist_context = || mineral_stats::QueueContext::Playlist {
                id: mineral_model::PlaylistId::new(SourceKind::NETEASE, "pl"),
                name: None,
            };
            core.play_queue(vec![song("a")], 0, playlist_context())?;
            // 整组歌曲各自获得一次语境覆盖，任一首起播不消费其他歌曲的覆盖。
            assert!(core.queue_insert_next(
                vec![song("x"), song("x2")],
                mineral_stats::QueueContext::Manual
            ));
            for (at, id) in [(1, "x"), (2, "x2")] {
                core.state.cursor = PlayCursor::InQueue(at);
                assert!(
                    matches!(
                        core.state.take_play_context(&song(id).id),
                        mineral_stats::QueueContext::Manual
                    ),
                    "整组中的每首歌首次取用均命中覆盖"
                );
            }
            core.state.cursor = PlayCursor::InQueue(1);
            assert!(
                matches!(
                    core.state.take_play_context(&song("x").id),
                    mineral_stats::QueueContext::Playlist { .. }
                ),
                "覆盖取用即消费,二次取回落队列语境"
            );
            // 未播就换队列:旧覆盖清空,同 id 在新队列起播不得继承陈旧 Manual。
            assert!(core.queue_insert_next(vec![song("y")], mineral_stats::QueueContext::Manual));
            core.play_queue(vec![song("y")], 0, playlist_context())?;
            assert!(
                matches!(
                    core.state.take_play_context(&song("y").id),
                    mineral_stats::QueueContext::Playlist { .. }
                ),
                "play_queue 清空旧覆盖,不泄漏陈旧语境"
            );
            Ok(())
        })
        .await?
}

/// Provider resolve failure enters the unplayable path and emits TrackFinished(Error).
#[tokio::test(flavor = "multi_thread")]
async fn play_stream_resolve_failure_notifies_error() -> color_eyre::Result<()> {
    let (events_tx, mut events_rx) = tokio::sync::broadcast::channel(/*capacity*/ 8);
    let channels: Vec<Arc<dyn MusicChannel>> = vec![Arc::new(RecordingChannel::default())];
    let playback = test_playback_registry(
        &channels,
        Duration::ZERO,
        /*fail*/ true,
        /*direct*/ true,
    )?;
    let core = core_with_events_stats_playback(
        channels,
        playback,
        ServerStore::disabled(),
        /*music_dir*/ None,
        MediaCache::disabled(),
        events_tx,
        /*script*/ None,
        crate::StatsRecorder::disabled(),
    )?;
    let target = song("e1");
    play(&core, &target).await?;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match events_rx.try_recv() {
            Ok(Event::TrackFinished { song_id, reason }) => {
                assert_eq!(song_id, target.id);
                assert_eq!(reason, FinishReason::Error);
                return Ok(());
            }
            Ok(_other) => {}
            Err(_empty) => {
                if std::time::Instant::now() > deadline {
                    color_eyre::eyre::bail!("超时未收到 TrackFinished(Error)");
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    }
}

/// A delayed provider failure cannot notify for an instance cancelled by a later play intent.
#[tokio::test(flavor = "multi_thread")]
async fn stale_url_failure_does_not_notify() -> color_eyre::Result<()> {
    let (events_tx, mut events_rx) = tokio::sync::broadcast::channel(/*capacity*/ 8);
    let channels: Vec<Arc<dyn MusicChannel>> = vec![Arc::new(RecordingChannel::default())];
    let playback = test_playback_registry(
        &channels,
        Duration::from_millis(200),
        /*fail*/ true,
        /*direct*/ true,
    )?;
    let core = core_with_events_stats_playback(
        channels,
        playback,
        ServerStore::disabled(),
        /*music_dir*/ None,
        MediaCache::disabled(),
        events_tx,
        /*script*/ None,
        crate::StatsRecorder::disabled(),
    )?;
    core.request(|core| {
        core.play_song(&song("e1"));
        core.play_song(&song("e2"));
    })
    .await?;
    assert_eq!(
        events_rx.try_recv()?,
        Event::TrackFinished {
            song_id: song("e1").id,
            reason: FinishReason::Skip
        }
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    while let Ok(event) = events_rx.try_recv() {
        assert!(
            !matches!(event, Event::TrackFinished { ref song_id, .. } if song_id == &song("e1").id),
            "已切走的失败不该报 TrackFinished,实得 {event:?}"
        );
    }
    Ok(())
}

/// Provider resolve failure records stream_resolutions(Error).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn url_resolution_error_records_to_stats_db() -> color_eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let store = mineral_stats::StatsStore::open(&dir.path().join("stats.db")).await?;
    let params = crate::params_from_config(crate::config::DaemonConfig::defaults()?.stats());
    let (recorder, _actor) = crate::StatsRecorder::spawn(store.clone(), params);
    let channels: Vec<Arc<dyn MusicChannel>> = vec![Arc::new(RecordingChannel::default())];
    let playback = test_playback_registry(
        &channels,
        Duration::ZERO,
        /*fail*/ true,
        /*direct*/ true,
    )?;
    let core = core_with_events_stats_playback(
        channels,
        playback,
        ServerStore::disabled(),
        /*music_dir*/ None,
        MediaCache::disabled(),
        tokio::sync::broadcast::channel(/*capacity*/ 8).0,
        /*script*/ None,
        recorder,
    )?;
    play(&core, &song("e1")).await?;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if store.status().await?.events >= 1 {
            break;
        }
        if std::time::Instant::now() > deadline {
            color_eyre::eyre::bail!("超时:stream_resolutions 未落库");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(())
}

/// 预取 resolve 失败:除 stream_resolutions(Error, for_prefetch) 外还应记一条
/// prefetches(Failed) 裁决 —— 等到 2 条事件才证明失败发射点接线真产数据。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prefetch_resolve_failure_records_failed() -> color_eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let store = mineral_stats::StatsStore::open(&dir.path().join("stats.db")).await?;
    let params = crate::params_from_config(crate::config::DaemonConfig::defaults()?.stats());
    let (recorder, _actor) = crate::StatsRecorder::spawn(store.clone(), params);
    let channels: Vec<Arc<dyn MusicChannel>> = vec![Arc::new(RecordingChannel::default())];
    let playback = test_playback_registry(
        &channels,
        Duration::ZERO,
        /*fail*/ true,
        /*direct*/ true,
    )?;
    let core = core_with_events_stats_playback(
        channels,
        playback,
        ServerStore::disabled(),
        /*music_dir*/ None,
        MediaCache::disabled(),
        tokio::sync::broadcast::channel(/*capacity*/ 8).0,
        /*script*/ None,
        recorder,
    )?;
    prefetch_next(&core, song("a"), song("b"), Vec::new()).await?;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while store.status().await?.events < 2 {
        if std::time::Instant::now() > deadline {
            color_eyre::eyre::bail!("超时:prefetches(Failed) 未落库");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(())
}

/// 点播取得的歌词随当前曲同步，且在 stats.db 中记为一次歌词读取。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lyrics_fetch_records_to_stats_db() -> color_eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let store = mineral_stats::StatsStore::open(&dir.path().join("stats.db")).await?;
    let params = crate::params_from_config(crate::config::DaemonConfig::defaults()?.stats());
    let (recorder, _actor) = crate::StatsRecorder::spawn(store.clone(), params);
    let lyrics = Lyrics {
        lines: vec![LyricLine::timed(1_000, "第一句")],
    };
    let channel = CannedChannel {
        lyrics: Some(lyrics.clone()),
        ..CannedChannel::empty()
    };
    let core = core_with_events_stats(
        vec![Arc::new(channel)],
        ServerStore::disabled(),
        /*music_dir*/ None,
        MediaCache::disabled(),
        tokio::sync::broadcast::channel(/*capacity*/ 8).0,
        /*script*/ None,
        recorder.clone(),
    )?;
    let target = song("a");
    play(&core, &target).await?;
    assert!(
        wait_until(&core, move |core| {
            core.sync(PlayerVersions::default())
                .current
                .is_some_and(|current| {
                    current.current_lyrics_song_id.as_ref() == Some(&target.id)
                        && current.current_lyrics.as_ref() == Some(&lyrics)
                })
        })
        .await?,
        "当前曲未收到歌词"
    );
    recorder.flush().await;
    let summary = store.event_summary(0..i64::MAX, 10).await?;
    assert_eq!(
        summary
            .top_fetches
            .iter()
            .find(|bucket| bucket.label == "lyrics")
            .map(|bucket| bucket.count),
        Some(1)
    );
    Ok(())
}

/// play_song(手动切歌)应清掉过期的 gapless 预排(`queued`),防止跨切歌泄漏预排状态。
#[tokio::test]
async fn play_song_clears_stale_queued() -> color_eyre::Result<()> {
    let armed = test_core()?
        .request(|core| {
            let st = &mut core.state;
            st.queue = entries([song("a"), song("b")]);
            st.cursor = mineral_protocol::PlayCursor::InQueue(0);
            st.current_song = Some(song("a"));
            let slot = crate::playback_instance::PlaybackSlot::new(song("b").id);
            st.prefetch.arm(
                slot,
                crate::gapless::Queued {
                    song: song("b"),
                    media_info: PlaybackMediaInfo {
                        song_id: song("b").id,
                        bitrate_bps: None,
                        size: None,
                        format: None,
                        bit_depth: None,
                        substituted: false,
                    },
                    direct_media: None,
                    origin: PlaybackOrigin::Remote,
                },
            );
            core.play_song(&song("a"));
            core.state.prefetch.is_armed()
        })
        .await?;
    assert!(!armed, "手动切歌应清掉过期预排");
    Ok(())
}

/// play_song 无本地副本(media_cache disabled + music_dir None)→ 走远端,
/// snapshot.play_origin == Remote(验证 play_song → State → snapshot 接线)。
#[tokio::test]
async fn play_song_without_local_marks_remote() -> color_eyre::Result<()> {
    let core = test_core()?;
    play(&core, &song("a")).await?;
    let opened = wait_until(&core, |core| {
        core.sync(PlayerVersions::default()).play_origin == Some(PlaybackOrigin::Remote)
    })
    .await?;
    assert!(opened, "remote prepared playback should become current");
    assert_eq!(
        core.request(|core| core.sync(PlayerVersions::default()).play_origin)
            .await?,
        Some(PlaybackOrigin::Remote),
        "无本地副本应标记为远端"
    );
    Ok(())
}

/// A Mineral-owned local hit bypasses an unavailable source provider and preserves Source identity.
#[tokio::test]
async fn local_hit_bypasses_failing_provider() -> color_eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let music_dir = dir.path().join("music");
    let target = song_with_album("local-hit", "Local hit", "Album");
    let (subdir, file_name) = crate::media_cache::library_relpath(
        &target,
        BitRate::Lossless,
        Some(&mineral_model::AudioFormat::Flac),
    );
    let path = music_dir.join(subdir).join(file_name);
    let parent = path
        .parent()
        .ok_or_else(|| color_eyre::eyre::eyre!("download fixture has no parent"))?;
    std::fs::create_dir_all(parent)?;
    tokio::fs::write(&path, b"prepared-local").await?;

    let channels: Vec<Arc<dyn MusicChannel>> = vec![Arc::new(RecordingChannel::default())];
    let playback = test_playback_registry(
        &channels,
        Duration::ZERO,
        /*fail*/ true,
        /*direct*/ true,
    )?;
    let core = core_with_events_stats_playback(
        channels,
        playback,
        ServerStore::disabled(),
        Some(music_dir.as_path()),
        MediaCache::disabled(),
        tokio::sync::broadcast::channel(/*capacity*/ 8).0,
        /*script*/ None,
        crate::StatsRecorder::disabled(),
    )?;
    play(&core, &target).await?;
    let opened = wait_until(&core, move |core| {
        core.state.direct_media.as_ref().is_some_and(|media| {
            media.locator().local_path() == Some(path.as_path())
                && media.info().song_id.namespace() == SourceKind::NETEASE
        })
    })
    .await?;
    assert!(
        opened,
        "local hit should open without consulting the failing provider"
    );
    Ok(())
}

/// 一首带专辑的测试歌曲(库路径取 album/title)。
fn song_with_album(id: &str, name: &str, album: &str) -> Song {
    Song::builder()
        .id(SongId::new(SourceKind::NETEASE, id))
        .name(name.to_owned())
        .album(Some(AlbumRef {
            id: AlbumId::new(SourceKind::NETEASE, "0"),
            name: album.to_owned(),
        }))
        .duration_ms(Some(1000))
        .build()
}

/// 端到端:**真下载**一首(走进程内 HTTP server)→ **再播放** → 应解析到刚下载的文件
/// (`origin=Download` / `lossless` 目录命中,零网络、不进缓存)。
///
/// 这是「下载的歌就该从下载库播」这条业务规则的端到端守卫:跨 download → resolve →
/// State → snapshot 全链路。若下载又顺手填了缓存,play_song 会命中缓存副本(`origin=Cache`)
/// → 此测试变红。
// multi_thread:走真实 TCP I/O(serve_once + reqwest)且起 audio engine,二者在单线程
// runtime 下都脆(协作调度 / engine 需多线程),重负载时 flaky;给独立 worker 线程。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn downloads_then_plays_from_download() -> color_eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let persist = ServerStore::open(&dir.path().join("t.db")).await?;
    let media_cache = MediaCache::open(&persist, dir.path().join("cache"), 1_000_000_000).await?;
    let music_dir = dir.path().join("music");
    let s = song_with_album("1", "捕风", "野泳");

    // 1. 真下载到 music_dir(走进程内 HTTP server)。
    let url = serve_once(b"FAKEFLACDATA".to_vec()).await?;
    let provider: Arc<dyn PlaybackProvider> = Arc::new(UrlChannel { url });
    let playback = PlaybackRegistry::new(vec![provider])?;
    let download_id = mineral_protocol::DownloadId::new("playback-download".to_owned());
    let cancellation = tokio_util::sync::CancellationToken::new();
    let crate::download::DownloadOutcome::Downloaded {
        path: downloaded_path,
        ..
    } = download_song(
        &playback,
        &crate::download::DownloadEnv {
            music_dir: &music_dir,
            hooks: &crate::hook_bridge::HookGate::disabled(),
            tagging: &TaggingQueue::default(),
        },
        &s,
        BitRate::Lossless,
        crate::download::DownloadAttempt {
            id: &download_id,
            cancellation: &cancellation,
        },
        Arc::new(|_update| {}),
        /*speed_tick*/ Duration::from_millis(150),
    )
    .await?
    else {
        color_eyre::eyre::bail!("fixture download was skipped");
    };
    assert!(downloaded_path.starts_with(music_dir.join("netease/lossless")));

    // 2. 用同一 music_dir + media_cache 起 core,播放。
    let channels: Vec<Arc<dyn MusicChannel>> = vec![Arc::new(RecordingChannel::default())];
    let playback = test_playback_registry(
        &channels,
        Duration::ZERO,
        /*fail*/ false,
        /*direct*/ true,
    )?;
    let core = core_with_events_stats_playback(
        channels,
        playback,
        persist,
        Some(music_dir.as_path()),
        media_cache,
        tokio::sync::broadcast::channel(/*capacity*/ 8).0,
        /*script*/ None,
        crate::StatsRecorder::disabled(),
    )?;
    play(&core, &s).await?;

    let opened = wait_until(&core, |core| {
        let sync = core.sync(PlayerVersions::default());
        sync.play_origin == Some(PlaybackOrigin::Download)
            && sync
                .current
                .is_some_and(|current| current.media_info.is_some())
    })
    .await?;
    assert!(
        opened,
        "download-library media should open before snapshot assertion"
    );
    // 3. 应解析到刚下载的 lossless。
    let sync = core
        .request(|core| core.sync(PlayerVersions::default()))
        .await?;
    assert_eq!(
        sync.play_origin,
        Some(PlaybackOrigin::Download),
        "下载的歌应从下载库播放,而非缓存 / 网络"
    );
    let direct = sync
        .current
        .ok_or_else(|| color_eyre::eyre::eyre!("known=0 应返回 current 重段"))?
        .direct_media
        .ok_or_else(|| color_eyre::eyre::eyre!("本地命中应提供 direct media"))?;
    assert_eq!(
        direct.locator().local_path(),
        Some(downloaded_path.as_path())
    );
    Ok(())
}
