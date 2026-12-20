//! 把后台任务与数据 completion event 收敛进应用状态。

use std::collections::hash_map::Entry;

use mineral_task::TaskEvent;
use rustc_hash::FxHashSet;

use super::{AlbumDetail, AppState, CollectionTracks, LibraryUpdate};
use crate::runtime::collection::{CollectionGroup, CollectionId};
use crate::runtime::view_model::{AlbumView, PlaylistView, album_header};

impl AppState {
    /// 单条事件也经过相同的批量提交边界。
    #[cfg(test)]
    pub fn apply(&mut self, event: &TaskEvent) {
        let mut update = LibraryUpdate::default();
        self.apply_task(event, &mut update);
        update.finish(self);
    }

    /// 应用业务数据；调用方处理完整批事件后调用 LibraryUpdate::finish 更新父列表。
    pub(crate) fn apply_task(&mut self, event: &TaskEvent, update: &mut LibraryUpdate) {
        match event {
            TaskEvent::LibrarySnapshot { playlists } => {
                if self
                    .models
                    .library
                    .playlists
                    .iter()
                    .map(|item| &item.data)
                    .eq(playlists)
                {
                    return;
                }
                self.ui.browse.invalidate_expansions();
                update.record_group(self, CollectionGroup::Playlists);
                let mut incoming_ids = FxHashSet::default();
                // 保留 server 的快照顺序；ID 索引只用于判断旧歌单是否仍在列表中。
                let incoming_playlists = playlists
                    .iter()
                    .map(|data| {
                        incoming_ids.insert(&data.id);
                        PlaylistView { data: data.clone() }
                    })
                    .collect::<Vec<_>>();
                for old in &self.models.library.playlists {
                    let id = &old.data.id;
                    if incoming_ids.contains(id) {
                        continue;
                    }
                    self.models.library.tracks.remove(id);
                    if let Entry::Occupied(mut request) =
                        self.models.library.tracks_requested.entry(id.clone())
                    {
                        if request.get().subscription.is_some() {
                            request.get_mut().release();
                        } else {
                            request.remove();
                        }
                    }
                    if self.ui.browse.nav.opened_collection.as_ref()
                        == Some(&CollectionId::Playlist(id.clone()))
                    {
                        self.ui.browse.nav.opened_collection = None;
                        self.ui.browse.nav.pending_track_restore = None;
                        self.ui.browse.view.switch_to(super::View::Collections);
                    }
                }
                self.models.library.tracks_generation =
                    self.models.library.tracks_generation.next();
                self.models.library.playlists = incoming_playlists;
            }
            // server 已聚合进 LibrarySnapshot,理论不会到 client。defensive:跳过。
            TaskEvent::PlaylistsFetched { .. } | TaskEvent::AlbumsFetched { .. } => {}
            // 纯埋点信号,server 记录后不转发;client 永不收到,defensive:跳过。
            TaskEvent::FetchDone { .. } => {}
            TaskEvent::PlaylistDetailFetched { id, detail, fresh } => {
                if *fresh {
                    self.models
                        .library
                        .finish_playlist(id, detail.complete, true);
                }
                if let Some(existing) = self.models.library.tracks.get(id) {
                    if existing.fresh && !*fresh {
                        return;
                    }
                    // 已确认的完整结果保留；旧的完整快照仍可被当前有效结果替换。
                    let replaces_stale_snapshot = *fresh && !existing.fresh;
                    if !replaces_stale_snapshot && existing.complete && !detail.complete {
                        return;
                    }
                }
                if self.ui.browse.view == super::View::Tracks
                    && self.ui.browse.nav.opened_collection.as_ref()
                        == Some(&CollectionId::Playlist(id.clone()))
                {
                    self.ui.browse.invalidate_expansions();
                }
                if *self.cfg.search().deep().enabled()
                    && self
                        .ui
                        .browse
                        .collections
                        .filtering(CollectionGroup::Playlists)
                {
                    update.record_group(self, CollectionGroup::Playlists);
                }
                let playlist = &detail.playlist;
                let selected_index = (self.ui.browse.view == super::View::Tracks)
                    .then(|| {
                        self.selected_playlist()
                            .filter(|p| p.data.id == *id)
                            .and_then(|_| {
                                self.filtered_tracks()
                                    .get(self.ui.browse.tracks.scroll().sel())
                                    .map(|entry| entry.data.index)
                            })
                    })
                    .flatten();
                let decorated = playlist
                    .entries
                    .iter()
                    .cloned()
                    .map(|data| self.decorate_entry(data))
                    .collect();
                self.models.library.tracks_generation =
                    self.models.library.tracks_generation.next();
                self.models.library.tracks.insert(
                    id.clone(),
                    CollectionTracks {
                        revision: self.models.library.tracks_generation,
                        entries: decorated,
                        complete: detail.complete,
                        fresh: *fresh,
                    },
                );
                let position = selected_index.and_then(|index| {
                    self.filtered_tracks()
                        .iter()
                        .position(|entry| entry.data.index == index)
                });
                if let Some(position) = position {
                    self.ui.browse.tracks.select(position);
                }
                self.apply_pending_restore(&CollectionId::Playlist(id.clone()));
                self.ui.channel_search.apply_playlist_entries(
                    id,
                    &playlist.entries,
                    detail.complete,
                    *fresh,
                );
            }
            TaskEvent::PlaylistDetailFailed { id } => {
                self.models.library.finish_playlist(id, false, false);
            }
            TaskEvent::LikedSongIdsFetched { source, ids } => {
                self.models.library.liked_ids.insert(*source, ids.clone());
                self.redecorate_for_source(*source);
            }
            // Selected 只展示 Mineral 本地统计；远端累计播放次数不参与该投影。
            TaskEvent::RemotePlayCountFetched { .. } => {}
            TaskEvent::LocalPlayCountFetched { song_id, count } => {
                let count = if self.records_local_plays_for(song_id.namespace()) {
                    *count
                } else {
                    None
                };
                if self
                    .models
                    .library
                    .local_play_counts
                    .complete(song_id, count)
                {
                    self.redecorate_for_source(song_id.namespace());
                }
            }
            // server 已 filter,理论不会到 client。defensive:跳过。
            TaskEvent::LyricsReady { .. } => {}
            TaskEvent::SearchResults {
                source,
                kind,
                query,
                batch,
                payload,
                complete,
            } => self.apply_search_results(*source, *kind, query, *batch, payload, *complete),
            TaskEvent::SearchPageFailed {
                source,
                kind,
                query,
                batch,
            } => self.apply_search_page_failed(*source, *kind, query, *batch),
            TaskEvent::ArtistDetailFetched { id, artist } => self.apply_artist_detail(id, artist),
            TaskEvent::ArtistAlbumsFetched {
                id,
                albums,
                batch,
                complete,
            } => {
                self.apply_artist_albums(id, albums, *batch, *complete);
            }
            TaskEvent::ArtistAlbumsPageFailed { id, batch } => {
                self.apply_artist_albums_page_failed(id, *batch);
            }
            TaskEvent::AlbumDetailFetched { id, album, fresh } => {
                if !*fresh
                    && self
                        .models
                        .library
                        .album_details
                        .get(id)
                        .is_some_and(|detail| detail.tracks.fresh)
                {
                    return;
                }
                update.record_group(self, CollectionGroup::Albums);
                let entries = album
                    .tracks
                    .iter()
                    .cloned()
                    .map(|entry| self.decorate_entry(entry))
                    .collect();
                self.models.library.tracks_generation =
                    self.models.library.tracks_generation.next();
                let detail = AlbumDetail {
                    header: album_header(album),
                    tracks: CollectionTracks {
                        revision: self.models.library.tracks_generation,
                        entries,
                        complete: true,
                        fresh: *fresh,
                    },
                };
                if *fresh {
                    self.models.library.albums_requested.remove(id);
                }
                if let Some(listed) = self
                    .models
                    .library
                    .albums
                    .iter_mut()
                    .find(|a| a.data.id == *id)
                {
                    listed.data = detail.header.clone();
                }
                self.ui.channel_search.apply_album_detail(id, &detail);
                self.models.library.album_details.insert(id.clone(), detail);
                self.ui.browse.invalidate_expansions();
                self.apply_pending_restore(&CollectionId::Album(id.clone()));
            }
            TaskEvent::AlbumDetailFailed { id } => {
                self.models
                    .library
                    .fail_album(id.clone(), self.ui.browse.nav.last_sel_change);
            }
            TaskEvent::SavedAlbumsSnapshot { albums } => {
                if self
                    .models
                    .library
                    .albums
                    .iter()
                    .map(|item| &item.data)
                    .eq(albums)
                {
                    return;
                }
                update.record_group(self, CollectionGroup::Albums);
                let ids: FxHashSet<_> = albums.iter().map(|a| a.id.clone()).collect();
                // 搜索详情可以指向未收藏的专辑。收藏列表刷新不应清掉仍在使用的详情。
                let retained = self.ui.channel_search.retained_albums();
                self.models
                    .library
                    .album_details
                    .retain(|id, _| ids.contains(id) || retained.contains(id));
                self.models
                    .library
                    .albums_requested
                    .retain(|id, _| ids.contains(id) || retained.contains(id));
                self.models.library.albums = albums
                    .iter()
                    .map(|data| {
                        let mut data = album_header(data);
                        if let Some(previous) = self
                            .models
                            .library
                            .albums
                            .iter()
                            .find(|a| a.data.id == data.id)
                        {
                            data.track_count = data.track_count.or(previous.data.track_count);
                        }
                        AlbumView { data }
                    })
                    .collect();
                if let Some(CollectionId::Album(id)) = &self.ui.browse.nav.opened_collection
                    && !ids.contains(id)
                {
                    self.ui.browse.nav.opened_collection = None;
                    self.ui.browse.nav.pending_track_restore = None;
                    self.ui.browse.view.switch_to(super::View::Collections);
                }
                self.models.library.tracks_generation =
                    self.models.library.tracks_generation.next();
                self.ui.browse.invalidate_expansions();
                mineral_log::debug!(target: "tui", albums = albums.len(), "saved album library updated");
            }
            // 写成功后的列表收敛由 server 触发的 LibrarySnapshot 完成；完成事件本身不改 AppState。
            TaskEvent::PlaylistWriteDone { .. } => {}
        }
    }
}
