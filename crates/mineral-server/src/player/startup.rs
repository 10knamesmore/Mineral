//! 注入播放服务、存储和配置，启动播放维护循环。

use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

use crate::persistence::ServerStore;
use mineral_audio::AudioHandle;
use mineral_playback::PlaybackRegistry;
use parking_lot::Mutex;

use super::{Inner, PlayerCore};
use crate::config::ServerConfig;
use crate::library::Library;
use crate::media_cache::MediaCache;
use crate::state::State;
use crate::tagging::TaggingQueue;

/// [`PlayerCore::spawn`] 的两个 fire-and-forget 出口:事件通知 + 埋点 recorder。
/// 合成一参避免 spawn 超 clippy 参数上限。
pub(crate) struct Sinks {
    /// 事件通知双路出口(event hub + 脚本线程)。
    pub(crate) notify: crate::notify::Notifier,

    /// 埋点 recorder(热路径 gating + fire-and-forget 落库)。
    pub(crate) stats: crate::StatsRecorder,
}

/// Local persistence and media stores injected into [`PlayerCore::spawn`].
pub(crate) struct PlayerStorage {
    /// Song metadata, library state, sessions, and durable file indexes.
    pub(crate) persist: ServerStore,

    /// Evictable playback media cache.
    pub(crate) media_cache: MediaCache,

    pub(crate) tagging: TaggingQueue,

    /// Permanent download export root; `None` means downloads are unavailable.
    pub(crate) music_dir: Option<std::path::PathBuf>,
}

impl PlayerCore {
    /// 启动播放器和自动续播、预排及会话保存循环。
    pub(crate) fn spawn(
        audio: AudioHandle,
        playback: PlaybackRegistry,
        library: Library,
        storage: PlayerStorage,
        config: &ServerConfig,
        sinks: Sinks,
    ) -> Self {
        let Sinks { notify, stats } = sinks;
        let PlayerStorage {
            persist,
            media_cache,
            music_dir,
            tagging,
        } = storage;
        let (publisher, state_changes) = crate::state::StatePublisher::new();
        let inner = Arc::new(Inner {
            audio,
            playback,
            persist,
            media_cache: Arc::new(media_cache),
            music_dir,
            tagging,
            notify,
            stats,
            props: crate::props::PropsWatch::default(),
            ui_state: Mutex::new(crate::props::TerminalStates::default()),
            state: Mutex::new(State::empty()),
            state_changes,
            last_seen_finished_seq: AtomicU64::new(0),
            envelope_inflight: Mutex::new(rustc_hash::FxHashSet::default()),
            library,
            last_session_save: Mutex::new(Instant::now()),
            playback_quality: *config.playback_quality(),
            playback_prefetch_bytes: *config.engine().prefetch_bytes(),
            envelope_params: config.envelope().clone(),
            gapless_prefetch_ms: *config.timing().gapless_prefetch_ms(),
            prev_restart_threshold_ms: *config.timing().prev_restart_threshold_ms(),
            player_tick_ms: *config.timing().player_tick_ms(),
            session_save: Duration::from_secs(*config.timing().session_save_secs()),
            media_report_interval_ms: *config.timing().report_interval_ms(),
            media_seek_threshold_ms: *config.timing().seek_threshold_ms(),
            hook_timeout: Duration::from_millis(*config.hook_timeout_ms()),
        });
        inner.state.lock().publisher = Some(publisher);
        let me = Self { inner };
        let bg = me.clone();
        tokio::spawn(async move { bg.background_loop().await });
        me
    }
}
