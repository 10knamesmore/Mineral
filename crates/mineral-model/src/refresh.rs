use serde::{Deserialize, Serialize};

use crate::{AlbumId, PlaylistId};

/// Collection lists are refreshed independently; their details are loaded on demand.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CollectionCategory {
    /// User playlists across sources.
    Playlists,

    /// Saved albums across sources.
    Albums,
}

/// A refresh never changes queue contents or favorite membership.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RefreshScope {
    /// Reload this list and invalidate all of its detail reads.
    Collections(CollectionCategory),

    /// Reload the complete parent playlist.
    Playlist(PlaylistId),

    /// Reload the complete parent album.
    Album(AlbumId),
}

impl RefreshScope {
    /// A playlist list refresh invalidates every playlist detail, including those still loading.
    pub fn affects_playlist(&self, id: &PlaylistId) -> bool {
        matches!(self, Self::Collections(CollectionCategory::Playlists))
            || matches!(self, Self::Playlist(target) if target == id)
    }

    /// An album list refresh also invalidates album details opened from search.
    pub fn affects_album(&self, id: &AlbumId) -> bool {
        matches!(self, Self::Collections(CollectionCategory::Albums))
            || matches!(self, Self::Album(target) if target == id)
    }
}

/// Controls reads, independently of playlist completeness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CachePolicy {
    /// Source adapters may reuse their normal caches.
    UseCache,

    /// Fetch original source metadata without a stale fallback; writes remain enabled.
    Reload,
}
