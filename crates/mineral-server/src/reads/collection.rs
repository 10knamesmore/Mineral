//! 目录刷新使各详情分别失效。只有该详情的完整新结果可以恢复缓存复用。

use std::hash::Hash;

use async_stream::try_stream;
use futures_util::TryStreamExt;
use mineral_channel_core::store::LibraryStore;
use mineral_channel_core::{Error, FetchSnapshot, FetchStream, PlaylistDetail, Result};
use mineral_model::{
    Album, AlbumId, CachePolicy, CollectionCategory, PlaylistEntry, PlaylistId, RefreshScope, Song,
    SongId, SourceKind,
};
use parking_lot::Mutex;
use rustc_hash::{FxHashMap, FxHashSet};
use tokio_util::sync::CancellationToken;

use super::SourceReads;

#[derive(Default)]
pub(super) struct DetailCache {
    playlists: Mutex<Entries<PlaylistId>>,

    albums: Mutex<Entries<AlbumId>>,
}

struct Entries<Id> {
    policy: CachePolicy,

    items: FxHashMap<Id, (CachePolicy, CancellationToken)>,
}

impl<Id> Default for Entries<Id> {
    fn default() -> Self {
        Self {
            policy: CachePolicy::UseCache,
            items: FxHashMap::default(),
        }
    }
}

impl<Id: Eq + Hash> Entries<Id> {
    fn start(&mut self, id: Id) -> (CachePolicy, CancellationToken) {
        self.items
            .entry(id)
            .or_insert_with(|| (self.policy, CancellationToken::new()))
            .clone()
    }

    fn complete(&mut self, id: &Id, generation: &CancellationToken) -> Result<()> {
        if generation.is_cancelled() {
            return Err(Error::Cancelled);
        }
        if let Some((policy, _)) = self.items.get_mut(id) {
            *policy = CachePolicy::UseCache;
        }
        Ok(())
    }

    fn refresh(&mut self, id: Id) {
        if let Some((_, previous)) = self
            .items
            .insert(id, (CachePolicy::Reload, CancellationToken::new()))
        {
            previous.cancel();
        }
    }

    fn refresh_all(&mut self) {
        self.policy = CachePolicy::Reload;
        for (_, (_, generation)) in self.items.drain() {
            generation.cancel();
        }
    }
}

impl SourceReads {
    pub(crate) fn invalidate(&self, scope: &RefreshScope) {
        let cache = &self.inner.cache;
        match scope {
            RefreshScope::Collections(CollectionCategory::Playlists) => {
                cache.playlists.lock().refresh_all()
            }
            RefreshScope::Collections(CollectionCategory::Albums) => {
                cache.albums.lock().refresh_all()
            }
            RefreshScope::Playlist(id) => cache.playlists.lock().refresh(id.clone()),
            RefreshScope::Album(id) => cache.albums.lock().refresh(id.clone()),
        }
    }

    pub(crate) fn playlist_stream(&self, id: PlaylistId) -> FetchStream<'static, PlaylistDetail> {
        let reads = self.clone();
        let (policy, generation) = self.inner.cache.playlists.lock().start(id.clone());
        Box::pin(try_stream! {
            let channel = reads.channel_for(id.namespace()).ok_or(Error::NotSupported)?;
            let mut snapshots = channel.playlist_detail(&id, policy);
            while let Some(mut snapshot) = generation.run_until_cancelled(snapshots.try_next()).await.ok_or(Error::Cancelled)?? {
                if let FetchSnapshot::Fresh(detail) = &mut snapshot && detail.complete {
                    if policy == CachePolicy::Reload {
                        generation.run_until_cancelled(reads.reload_playlist_metadata(&id, detail)).await.ok_or(Error::Cancelled)??;
                    }
                    let accepted = reads.inner.cache.playlists.lock().complete(&id, &generation);
                    accepted?;
                }
                yield snapshot;
            }
        })
    }

    pub(crate) fn album_stream(&self, id: AlbumId) -> FetchStream<'static, Album> {
        let reads = self.clone();
        let (policy, generation) = self.inner.cache.albums.lock().start(id.clone());
        Box::pin(try_stream! {
            let channel = reads.channel_for(id.namespace()).ok_or(Error::NotSupported)?;
            let mut snapshots = channel.album_detail(&id, policy);
            while let Some(snapshot) = generation.run_until_cancelled(snapshots.try_next()).await.ok_or(Error::Cancelled)?? {
                if let FetchSnapshot::Fresh(album) = &snapshot {
                    if policy == CachePolicy::Reload {
                        let save = reads.persist(album.tracks.iter().map(|track| &track.song));
                        generation.run_until_cancelled(save).await.ok_or(Error::Cancelled)??;
                    }
                    let accepted = reads.inner.cache.albums.lock().complete(&id, &generation);
                    accepted?;
                }
                yield snapshot;
            }
        })
    }

    /// Reload keeps local membership authoritative and refreshes each member through its own source.
    async fn reload_playlist_metadata(
        &self,
        id: &PlaylistId,
        detail: &mut PlaylistDetail,
    ) -> Result<()> {
        if id.namespace() == SourceKind::MINERAL {
            let entries = self.inner.persist.playlist_entries(id).await?;
            let mut groups = FxHashMap::<SourceKind, FxHashSet<SongId>>::default();
            for entry in &entries {
                groups
                    .entry(entry.song_id.namespace())
                    .or_default()
                    .insert(entry.song_id.clone());
            }
            let mut songs_by_id = FxHashMap::default();
            for (source, ids) in groups {
                let channel = self.channel_for(source).ok_or(Error::NotSupported)?;
                let ids = ids.into_iter().collect::<Vec<_>>();
                let songs = channel.songs_detail(&ids, CachePolicy::Reload).await?;
                songs_by_id.extend(songs.into_iter().map(|song| (song.id.clone(), song)));
                if ids.iter().any(|id| !songs_by_id.contains_key(id)) {
                    return Err(Error::NotFound);
                }
            }
            // Replace only metadata: positions, duplicate entries and membership stay local.
            detail.playlist.entries = entries
                .into_iter()
                .map(|entry| {
                    Ok(PlaylistEntry::builder()
                        .index(entry.index)
                        .song(
                            songs_by_id
                                .get(&entry.song_id)
                                .cloned()
                                .ok_or(Error::NotFound)?,
                        )
                        .build())
                })
                .collect::<Result<Vec<_>>>()?;
            detail.playlist.track_count =
                u64::try_from(detail.playlist.entries.len()).map_err(|source| Error::Parse {
                    source: Box::new(source),
                })?;
        }
        self.persist(detail.playlist.entries.iter().map(|entry| &entry.song))
            .await
    }

    async fn persist<'a>(&self, songs: impl Iterator<Item = &'a Song> + Send) -> Result<()> {
        let mut groups = FxHashMap::<SourceKind, Vec<&Song>>::default();
        for song in songs {
            groups.entry(song.id.namespace()).or_default().push(song);
        }
        for (source, songs) in groups {
            self.inner
                .persist
                .scope(source)
                .upsert_meta_batch(&songs)
                .await
                .map_err(|source| Error::Storage {
                    source: Box::new(source),
                })?;
        }
        Ok(())
    }
}
