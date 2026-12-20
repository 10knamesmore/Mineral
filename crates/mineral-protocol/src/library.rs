//! 曲库目录向所有订阅者发布；详情和分页沿发起请求的订阅返回。

use mineral_channel_core::PlaylistDetail;
use mineral_model::{
    Album, AlbumId, Artist, ArtistId, CollectionCategory, Playlist, PlaylistId, RefreshScope,
    SearchKind, Song, SongId, SourceKind,
};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};

/// 读取用途。每个来源如何分配并发额度由 daemon 决定。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReadIntent {
    Prefetch,

    Foreground,
}

/// 客户端可展示的读取类别。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ReadKind {
    MyPlaylists,

    MyAlbums,

    PlaylistDetail,

    AlbumDetail,

    ArtistDetail,

    ArtistAlbums,

    Search,

    Lyrics,
}

/// 在途读取的瞬时计数。暂停等待下一次翻页的订阅不占用额度。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadActivity {
    pub running: usize,

    pub queued: usize,

    /// 每类读取的排队及执行总数。
    pub by_kind: FxHashMap<ReadKind, usize>,
}

/// 歌单详情是累计前缀，搜索结果和艺人专辑按批次追加。
/// `fresh = false` 的内容仅供预览，同一次读取仍会发来新结果或失败。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum LibraryEvent {
    LibrarySnapshot {
        playlists: Vec<Playlist>,
    },

    SavedAlbumsSnapshot {
        albums: Vec<Album>,
    },

    LikedSongIdsFetched {
        source: SourceKind,

        ids: FxHashSet<SongId>,
    },

    PlaylistDetailFetched {
        id: PlaylistId,

        fresh: bool,

        detail: Box<PlaylistDetail>,
    },

    PlaylistDetailFailed {
        id: PlaylistId,
    },

    AlbumDetailFetched {
        id: AlbumId,

        fresh: bool,

        album: Box<Album>,
    },

    AlbumDetailFailed {
        id: AlbumId,
    },

    ArtistDetailFetched {
        id: ArtistId,

        artist: Box<Artist>,
    },

    ArtistDetailFailed {
        id: ArtistId,
    },

    SearchResults {
        source: SourceKind,

        kind: SearchKind,

        query: String,

        batch: u64,

        payload: SearchPayload,

        complete: bool,
    },

    SearchPageFailed {
        source: SourceKind,

        kind: SearchKind,

        query: String,

        batch: u64,
    },

    ArtistAlbumsFetched {
        id: ArtistId,

        batch: u64,

        albums: Vec<Album>,

        complete: bool,
    },

    ArtistAlbumsPageFailed {
        id: ArtistId,

        batch: u64,
    },
}

impl LibraryEvent {
    /// 刷新只丢弃失效的详情。新目录可能已在操作回执到达前发布。
    pub fn affected_by(&self, scope: &RefreshScope) -> bool {
        match self {
            Self::PlaylistDetailFetched { id, .. } | Self::PlaylistDetailFailed { id } => {
                matches!(
                    scope,
                    RefreshScope::Collections(CollectionCategory::Playlists)
                ) || matches!(scope, RefreshScope::Playlist(target) if id == target)
            }
            Self::AlbumDetailFetched { id, .. } | Self::AlbumDetailFailed { id } => {
                matches!(scope, RefreshScope::Collections(CollectionCategory::Albums))
                    || matches!(scope, RefreshScope::Album(target) if id == target)
            }
            _ => false,
        }
    }
}

/// 单批搜索结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum SearchPayload {
    Songs(Vec<Song>),

    Albums(Vec<Album>),

    Playlists(Vec<Playlist>),

    Artists(Vec<Artist>),
}
