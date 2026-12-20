//! 目录按来源读取；刷新只取消对应目录和受影响的聚合收藏详情。

use std::mem;
use std::sync::Arc;

use futures_util::TryStreamExt;
use mineral_channel_core::{
    CollectionStream, Error, FetchSnapshot, MusicChannel, Result, finish_playlist,
};
use mineral_channel_mineral::favorites_playlist_id;
use mineral_model::{Album, CachePolicy, CollectionCategory, RefreshScope, SourceKind};
use mineral_protocol::{LibraryEvent, ReadIntent, ReadKind};
use tokio_util::sync::CancellationToken;

use super::Library;

impl Library {
    /// daemon 启动时调用一次。订阅者随后从已发布的快照开始接收更新。
    pub(crate) fn load_library(&self) {
        let catalog = self.inner.catalog.lock();
        self.load_playlists(CachePolicy::UseCache, &catalog.playlists_generation);
        self.load_albums(CachePolicy::UseCache, &catalog.albums_generation);
        self.spawn_meta_backfill();
    }

    /// 目录刷新立即安排各来源重拉，单项详情留给下次读取。
    pub(crate) fn refresh_collections(&self, scope: &RefreshScope) {
        let mut catalog = self.inner.catalog.lock();
        self.reads().invalidate(scope);
        match scope {
            RefreshScope::Collections(CollectionCategory::Playlists) => {
                mem::take(&mut catalog.playlists_generation).cancel();
                mem::take(&mut catalog.favorites_generation).cancel();
                catalog.pending = self.sources().collect();
                self.load_playlists(CachePolicy::Reload, &catalog.playlists_generation);
            }
            RefreshScope::Collections(CollectionCategory::Albums) => {
                mem::take(&mut catalog.albums_generation).cancel();
                self.load_albums(CachePolicy::Reload, &catalog.albums_generation);
            }
            RefreshScope::Playlist(id) if *id == favorites_playlist_id() => {
                mem::take(&mut catalog.favorites_generation).cancel();
            }
            RefreshScope::Playlist(_) | RefreshScope::Album(_) => {}
        }
    }

    fn load_playlists(&self, policy: CachePolicy, generation: &CancellationToken) {
        for channel in self.reads().channels() {
            self.spawn_playlists(channel, policy, generation);
        }
        self.sync_all_favorites(generation);
    }

    pub(crate) fn reload_mineral_playlists(&self) {
        if let Some(channel) = self.reads().channel_for(SourceKind::MINERAL) {
            let catalog = self.inner.catalog.lock();
            self.spawn_playlists(channel, CachePolicy::Reload, &catalog.playlists_generation);
        }
    }

    fn spawn_playlists(
        &self,
        channel: &Arc<dyn MusicChannel>,
        policy: CachePolicy,
        generation: &CancellationToken,
    ) {
        let library = self.clone();
        let channel = Arc::clone(channel);
        let generation = generation.clone();
        tokio::spawn(async move {
            let _rebuild = if channel.source() == SourceKind::MINERAL {
                Some(library.inner.aggregate_rebuild.lock().await)
            } else {
                None
            };
            library
                .read_playlists(channel.as_ref(), policy, &generation)
                .await;
        });
    }

    async fn read_playlists(
        &self,
        channel: &dyn MusicChannel,
        policy: CachePolicy,
        generation: &CancellationToken,
    ) {
        let source = channel.source();
        let read = self.reads().run(
            source,
            ReadKind::MyPlaylists,
            None,
            ReadIntent::Foreground,
            read_list(channel.my_playlists(policy), |cached| {
                self.publish_playlists(source, Some(cached), generation)
            }),
        );
        let Some(result) = generation.run_until_cancelled(read).await else {
            return;
        };
        if let Err(error) = &result {
            mineral_log::debug!(target: "library", source = source.name(), error = mineral_log::chain(error), "读取歌单目录失败");
        }
        self.publish_playlists(source, result.ok(), generation)
            .await;
    }

    fn load_albums(&self, policy: CachePolicy, generation: &CancellationToken) {
        for channel in self.reads().channels() {
            let library = self.clone();
            let channel = Arc::clone(channel);
            let generation = generation.clone();
            tokio::spawn(async move {
                let source = channel.source();
                let read = library.reads().run(
                    source,
                    ReadKind::MyAlbums,
                    None,
                    ReadIntent::Foreground,
                    read_list(channel.my_albums(policy), |cached| async {
                        library.publish_albums(source, cached, &generation);
                    }),
                );
                match generation.run_until_cancelled(read).await {
                    Some(Ok(albums)) => library.publish_albums(source, albums, &generation),
                    Some(Err(error)) => {
                        mineral_log::debug!(target: "library", source = source.name(), error = mineral_log::chain(&error), "读取收藏专辑失败");
                    }
                    None => {}
                }
            });
        }
    }

    fn publish_albums(
        &self,
        source: SourceKind,
        albums: Vec<Album>,
        generation: &CancellationToken,
    ) {
        let mut catalog = self.inner.catalog.lock();
        if generation.is_cancelled() {
            return;
        }
        catalog.saved_albums.insert(source, albums);
        self.inner
            .notify
            .library_event(LibraryEvent::SavedAlbumsSnapshot {
                albums: self.merged_albums(&catalog),
            });
    }

    /// 串行重建，防止较早的收藏状态晚到，覆盖后续更改。
    pub(crate) async fn refresh_aggregate_favorites(&self) {
        let Some(channel) = self.reads().channel_for(SourceKind::MINERAL) else {
            return;
        };
        let _rebuild = self.inner.aggregate_rebuild.lock().await;
        let (lists, detail) = {
            let catalog = self.inner.catalog.lock();
            (
                catalog.playlists_generation.clone(),
                catalog.favorites_generation.clone(),
            )
        };
        tokio::join!(
            self.read_playlists(channel.as_ref(), CachePolicy::Reload, &lists),
            self.read_favorites_detail(&detail),
        );
    }

    async fn read_favorites_detail(&self, generation: &CancellationToken) {
        let id = favorites_playlist_id();
        let read = self.reads().run(
            id.namespace(),
            ReadKind::PlaylistDetail,
            Some(id.qualified()),
            ReadIntent::Foreground,
            finish_playlist(self.reads().playlist_stream(id.clone())),
        );
        let Some(result) = generation.run_until_cancelled(read).await else {
            return;
        };
        let _publication = self.inner.catalog.lock();
        if generation.is_cancelled() {
            return;
        }
        let event = match result {
            Ok(detail) => LibraryEvent::PlaylistDetailFetched {
                id,
                fresh: true,
                detail: Box::new(detail),
            },
            Err(error) => {
                mineral_log::warn!(target: "library", error = mineral_log::chain(&error), "读取聚合收藏失败");
                LibraryEvent::PlaylistDetailFailed { id }
            }
        };
        self.inner.notify.library_event(event);
    }
}

/// 先发布缓存，再继续读取。只有新列表能让本次读取成功结束。
async fn read_list<T, F: Future<Output = ()>>(
    mut stream: CollectionStream<'_, T>,
    mut preview: impl FnMut(Vec<T>) -> F,
) -> Result<Vec<T>> {
    let mut fresh = None;
    while let Some(snapshot) = stream.try_next().await? {
        match snapshot {
            FetchSnapshot::Cached(list) => preview(list).await,
            FetchSnapshot::Fresh(list) => fresh = Some(list),
        }
    }
    fresh.ok_or(Error::InvalidData {
        field: "collection stream ended before fresh list",
    })
}
