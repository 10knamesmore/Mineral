//! 承载 Mineral 的后台播放、取数、任务调度与 client 接入。
//!
//! [`Server`] 持有音频引擎、来源和事件发布器，通过 [`Server::serve`] 接受 Unix socket 连接。

mod client;
mod complete_playlist;
pub mod config;
mod download;
mod envelope;
mod error;
mod events;
mod favorites;
mod gapless;
mod hook_bridge;
mod ipc;
mod library;
mod media;
mod media_cache;
mod notify;
mod pcm_relay;
mod persistence;
mod playback;
mod playback_instance;
mod player;
mod playlists;
mod props;
mod publisher;
mod queue;
mod resolve;
mod script_bridge;
mod script_reload;
mod script_search;
mod server;
mod session;
mod state;
mod stats;
mod tagging;

pub use config::{ServerConfig, resolve_audio_mode};
pub use error::Error;
pub use mineral_audio::AudioMode;
pub use mineral_protocol::ChannelFetchKindTag;
pub use persistence::{Error as StoreError, PlaylistCacheStats, ServerStore};
pub use script_bridge::{ScriptParts, ScriptPumps, ScriptReloadParts};
pub use script_reload::spawn_script_reloader;
pub use server::{Server, SourceBackends};
pub use stats::{
    PendingPlay, StatsRecorder, now_ms, params_from_config, pending_from_start, stats_play_mode,
};
