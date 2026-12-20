//! 跨 channel 的统一数据模型。
//!
//! 所有 channel 的输出最终是平铺合并的——除 `source` 标记外没有 channel-specific
//! 字段,上层 UI 拿到 `Vec<Song>` 不需要知道哪首来自哪。

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )
)]

/// 专辑及其曲目列表。
pub mod album;
/// 艺人及其代表曲目。
pub mod artist;
mod audio;
/// 跨 channel 的归一化音质等级。
pub mod bitrate;
/// Album / Playlist 中 Song membership 的显式 relation。
pub mod collection;
/// Optional direct media access and source-neutral playback facts.
pub mod direct_media;
/// 一首歌的全曲振幅包络(离线预计算,进度条波形渲染用)。
pub mod envelope;
/// 音频容器格式(边缘字符串、内部枚举)。
pub mod format;
/// 各类资源(歌、专辑、艺人、歌单、用户)的 ID newtype。
pub mod ids;
/// 一首歌的歌词集合(行级 LRC、逐字、翻译、罗马音)。
pub mod lyrics;
/// 歌单及其曲目列表。
pub mod playlist;
/// 在 Song / Album 中嵌入的 ArtistRef / AlbumRef 轻引用。
pub mod refs;
/// 搜索的目标类型枚举。
pub mod search;
/// 歌曲核心结构。
pub mod song;
/// 标识资源来源(source)的类型(Netease / Local 等)。
pub mod source;
/// 区分远端 / 本地的媒体资源 URL。
pub mod url;

pub use album::Album;
pub use artist::Artist;
pub use audio::{AudioBackend, AudioOutput, AudioSnapshot, Bps, OutputDevice, OutputTarget};
pub use bitrate::BitRate;
pub use collection::{AlbumTrack, CollectionIndex, PlaylistEntry};
pub use direct_media::{
    DirectLocator, DirectMedia, PlaybackMediaInfo, RemoteLocator, StreamLayout,
};
pub use envelope::Envelope;
pub use format::AudioFormat;
pub use ids::{AlbumId, ArtistId, PlaylistId, SongId, UserId};
pub use lyrics::{
    LineKind, LyricLine, Lyrics, Word, current_line, has_timed, has_words, parse_lrc, to_lrc_string,
};
pub use playlist::{Playlist, PlaylistActions};
pub use refs::{AlbumRef, ArtistRef};
pub use search::SearchKind;
pub use song::Song;
pub use source::SourceKind;
pub use url::MediaUrl;

mod store;
pub use store::StoreValue;
mod refresh;
pub use refresh::{CachePolicy, CollectionCategory, RefreshScope};
