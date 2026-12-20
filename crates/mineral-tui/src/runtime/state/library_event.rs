//! 将曲库快照、分页结果和详情应用到界面。

use std::collections::hash_map::Entry;

use mineral_protocol::LibraryEvent;
use rustc_hash::FxHashSet;

use super::{AlbumDetail, AppState, CollectionTracks, DetailFetch, LibraryUpdate};
use crate::runtime::collection::{CollectionGroup, CollectionId, CollectionRef};
use crate::runtime::view_model::{AlbumView, CollectionTrackView, PlaylistView, album_header};

/// 来源检查完全部位置后，仍可能缺少某些曲目或时长。
fn total_duration(entries: &[CollectionTrackView], count: Option<u64>) -> Option<u64> {
    if let Some(count) = count
        && usize::try_from(count).ok()? != entries.len()
    {
        return None;
    }
    entries
        .iter()
        .map(|entry| entry.data.song.duration_ms)
        .sum()
}

impl AppState {
    /// 单条事件也经过相同的批量提交边界。
    #[cfg(test)]
    pub fn apply(&mut self, event: &LibraryEvent) {
        let mut update = LibraryUpdate::default();
        self.apply_library(event, &mut update);
        update.finish(self);
    }

    /// 应用业务数据；调用方处理完整批事件后调用 LibraryUpdate::finish 更新父列表。
    pub(crate) fn apply_library(&mut self, event: &LibraryEvent, update: &mut LibraryUpdate) {
        match event {
            LibraryEvent::LibrarySnapshot { playlists } => {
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
            LibraryEvent::PlaylistDetailFetched { id, detail, fresh } => {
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
                let entries = playlist
                    .entries
                    .iter()
                    .cloned()
                    .map(|data| self.decorate_entry(data))
                    .collect::<Vec<_>>();
                let duration_ms = if detail.complete {
                    total_duration(&entries, Some(playlist.track_count))
                } else {
                    None
                };
                self.models.library.tracks_generation =
                    self.models.library.tracks_generation.next();
                self.models.library.tracks.insert(
                    id.clone(),
                    CollectionTracks {
                        revision: self.models.library.tracks_generation,
                        entries,
                        duration_ms,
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
            LibraryEvent::PlaylistDetailFailed { id } => {
                self.models.library.finish_playlist(id, false, false);
                self.ui
                    .channel_search
                    .fail_detail(&DetailFetch::PlaylistDetail(id.clone()));
            }
            LibraryEvent::LikedSongIdsFetched { source, ids } => {
                self.models.library.liked_ids.insert(*source, ids.clone());
                self.redecorate_for_source(*source);
            }
            LibraryEvent::SearchResults {
                source,
                kind,
                query,
                batch,
                payload,
                complete,
            } => self.apply_search_results(*source, *kind, query, *batch, payload, *complete),
            LibraryEvent::SearchPageFailed {
                source,
                kind,
                query,
                batch,
            } => self.apply_search_page_failed(*source, *kind, query, *batch),
            LibraryEvent::ArtistDetailFetched { id, artist } => {
                self.apply_artist_detail(id, artist)
            }
            LibraryEvent::ArtistDetailFailed { id } => {
                self.ui
                    .channel_search
                    .fail_detail(&DetailFetch::Artist(id.clone()));
            }
            LibraryEvent::ArtistAlbumsFetched {
                id,
                albums,
                batch,
                complete,
            } => {
                self.apply_artist_albums(id, albums, *batch, *complete);
            }
            LibraryEvent::ArtistAlbumsPageFailed { id, batch } => {
                self.apply_artist_albums_page_failed(id, *batch);
            }
            LibraryEvent::AlbumDetailFetched { id, album, fresh } => {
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
                    .collect::<Vec<_>>();
                let duration_ms = total_duration(&entries, album.track_count);
                self.models.library.tracks_generation =
                    self.models.library.tracks_generation.next();
                let detail = AlbumDetail {
                    header: album_header(album),
                    tracks: CollectionTracks {
                        revision: self.models.library.tracks_generation,
                        entries,
                        duration_ms,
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
                    let count = listed.data.track_count.or(detail.header.track_count);
                    listed.data = detail.header.clone();
                    listed.data.track_count = count;
                    // 刷新会先丢弃曲目。保留目录中最近一次核实的时长，直到新快照到达。
                    listed.data.duration_ms =
                        CollectionRef::Album(listed).duration_ms(Some(&detail.tracks));
                }
                self.ui.channel_search.apply_album_detail(id, &detail);
                self.models.library.album_details.insert(id.clone(), detail);
                self.ui.browse.invalidate_expansions();
                self.apply_pending_restore(&CollectionId::Album(id.clone()));
            }
            LibraryEvent::AlbumDetailFailed { id } => {
                self.models
                    .library
                    .fail_album(id.clone(), self.ui.browse.nav.last_sel_change);
                self.ui
                    .channel_search
                    .fail_detail(&DetailFetch::AlbumDetail(id.clone()));
            }
            LibraryEvent::SavedAlbumsSnapshot { albums } => {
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
        }
    }
}
