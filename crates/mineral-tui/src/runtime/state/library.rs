//! server 数据的 client 端镜像/拉取缓存域:歌单、曲目、歌词,以及 ♥/本地完整播放次数装饰数据。
//!
//! 曲库订阅和单曲统计回执分别更新内容和装饰数据。

use std::collections::hash_map::Entry;
use std::time::Instant;

use mineral_client::operation::SubmitError;
use mineral_common::revision::Revision;
use mineral_model::{Album, AlbumId, AlbumTrack, ArtistId, Lyrics, PlaylistId, SongId, SourceKind};
use mineral_protocol::{ReadIntent, SubscriptionDemand};
use rustc_hash::{FxHashMap, FxHashSet};

use super::ArtistAlbumListing;
use super::playlist_tracks::{CollectionTracks, PlaylistRequests};
use crate::runtime::collection::CollectionId;
use crate::runtime::view_model::{AlbumView, PlaylistView};

/// 数据镜像/缓存域([`AppState`](crate::runtime::state::AppState) 的数据域)。
pub struct LibraryData {
    /// 保留的艺人详情共用一份专辑列表与订阅；最后一帧离开后释放。
    pub(crate) artist_albums: FxHashMap<ArtistId, ArtistAlbumListing>,

    /// 服务端合并后的收藏专辑列表。
    pub albums: Vec<AlbumView>,

    /// 收藏列表与搜索详情按完整专辑 ID 共用正文。
    pub(crate) album_details: FxHashMap<AlbumId, AlbumDetail>,

    /// 已提交的详情请求；失败后离开并重新选择才重试。
    pub(crate) albums_requested: FxHashMap<AlbumId, AlbumRequest>,

    /// 已加载的歌单(跨 channel 合并;按到达顺序 append)。
    pub playlists: Vec<PlaylistView>,

    /// 歌单 id → 曲目;不在 map 里表示还没拉到。
    pub tracks: FxHashMap<PlaylistId, CollectionTracks>,

    /// 曲库列表和曲目更新序号，给新内容分配集合版本，并通知集合列表重绘。
    /// 用户装饰不修改它。
    pub tracks_generation: Revision,

    /// 歌单订阅与已提交的读取需求。
    pub tracks_requested: FxHashMap<PlaylistId, PlaylistRequests>,

    /// 歌曲 id → 完整结构化歌词(原文 / 逐字 / 翻译 / 罗马音);不在 map 里表示还没拉到 /
    /// 拉失败。channel 层已清洗,client 直接收整份,渲染时按需取各字段。
    pub lyrics: FxHashMap<SongId, Lyrics>,

    /// 各 channel 当前用户喜欢(♥)的歌曲 ID 集合;装饰 entry Song 用。
    /// 缺 source 时该 source 的歌全部按 `loved=false` 渲染。
    pub liked_ids: FxHashMap<SourceKind, FxHashSet<SongId>>,

    /// Mineral 本地自然播完次数及其 selection-scoped 查询状态。
    pub(crate) local_play_counts: LocalPlayCounts,
}

/// 专辑元数据不含曲目。曲目只保留带原始位置和用户装饰的投影。
pub(crate) struct AlbumDetail {
    pub header: Album,

    pub tracks: CollectionTracks,
}

impl AlbumDetail {
    /// Lua 模板需要模型中的曲目关系，按需还原来源提供的位置（包括缺号）。
    pub(crate) fn to_album(&self) -> Album {
        let mut album = self.header.clone();
        album.tracks = self
            .tracks
            .iter()
            .map(|entry| {
                AlbumTrack::builder()
                    .index(entry.data.index)
                    .song(entry.data.song.clone())
                    .build()
            })
            .collect();
        album
    }
}

/// 专辑详情请求的生命周期，失败只在下一次导航后重试。
pub(crate) enum AlbumRequest {
    /// 已提交的最高优先级；选中后台请求时只提交一次升级。
    Loading(ReadIntent),

    /// 当前光标停留期间已经失败。
    Failed(Instant),
}

impl LibraryData {
    /// 尚未确认有效的详情可以首次提交或提升在途优先级；失败后等待新的导航。
    pub(crate) fn needs_album(
        &self,
        id: &AlbumId,
        intent: ReadIntent,
        changed_at: Instant,
    ) -> bool {
        !self
            .album_details
            .get(id)
            .is_some_and(|detail| detail.tracks.fresh)
            && match self.albums_requested.get(id) {
                None => true,
                Some(AlbumRequest::Loading(submitted)) => {
                    *submitted == ReadIntent::Prefetch && intent == ReadIntent::Foreground
                }
                Some(AlbumRequest::Failed(at)) => {
                    intent == ReadIntent::Foreground && *at != changed_at
                }
            }
    }

    /// 深搜逐张补齐，离开专辑搜索后没有整批等候中的请求。
    pub(crate) fn next_album_to_index(&self, changed_at: Instant) -> Option<&AlbumId> {
        if self
            .albums_requested
            .values()
            .any(|request| matches!(request, AlbumRequest::Loading(ReadIntent::Prefetch)))
        {
            return None;
        }
        self.albums
            .iter()
            .map(|album| &album.data.id)
            .find(|id| self.needs_album(id, ReadIntent::Prefetch, changed_at))
    }

    /// 专辑详情失败时给界面结构化状态，不暴露后端错误文本。
    pub(crate) fn collection_load_failed(&self, id: &CollectionId) -> bool {
        match id {
            CollectionId::Album(id) => {
                matches!(self.albums_requested.get(id), Some(AlbumRequest::Failed(_)))
            }
            CollectionId::Playlist(_) => false,
        }
    }

    /// 提交详情后登记在途状态。
    pub(crate) fn request_album(&mut self, id: AlbumId, intent: ReadIntent) {
        self.albums_requested
            .insert(id, AlbumRequest::Loading(intent));
    }

    /// 失败收束后，在当前导航位置停止重试。
    pub(crate) fn fail_album(&mut self, id: AlbumId, changed_at: Instant) {
        self.albums_requested
            .insert(id, AlbumRequest::Failed(changed_at));
    }

    /// 正在补齐的歌单与专辑数；歌单预览不计入索引进度。
    pub(crate) fn completing_collections(&self) -> usize {
        self.tracks_requested
            .values()
            .filter(|requests| requests.completing())
            .count()
            + self
                .albums_requested
                .values()
                .filter(|request| matches!(request, AlbumRequest::Loading(_)))
                .count()
    }

    /// 判断现有数据与在途请求是否已经覆盖加载意图。
    pub(crate) fn needs_playlist(
        &self,
        id: &PlaylistId,
        demand: SubscriptionDemand,
        retry_failed: bool,
    ) -> bool {
        if self.tracks.get(id).is_some_and(|tracks| {
            tracks.fresh && (tracks.complete || demand == SubscriptionDemand::Next)
        }) {
            return false;
        }
        self.tracks_requested
            .get(id)
            .is_none_or(|requests| requests.can_request(demand, retry_failed))
    }

    /// 光标接近末行时检查续页；失败仅在下一次导航动作后重试。
    pub(crate) fn needs_playlist_page(
        &mut self,
        id: &PlaylistId,
        changed_at: std::time::Instant,
    ) -> bool {
        let retry = self
            .tracks_requested
            .entry(id.clone())
            .or_default()
            .observe_page_navigation(changed_at);
        self.tracks
            .get(id)
            .is_some_and(|tracks| tracks.fresh && !tracks.complete)
            && self
                .tracks_requested
                .get(id)
                .is_none_or(|requests| requests.can_request(SubscriptionDemand::Next, retry))
    }

    /// 登记一次提交；与后端按加载意图生成的去重键一致。
    pub(crate) fn request_playlist(&mut self, id: PlaylistId, demand: SubscriptionDemand) {
        self.tracks_requested
            .entry(id)
            .or_default()
            .requested(demand);
    }

    /// 收束对应请求，数据更新由 AppState 统一处理。
    pub(crate) fn finish_playlist(&mut self, id: &PlaylistId, complete: bool, success: bool) {
        self.tracks_requested
            .entry(id.clone())
            .or_default()
            .finished(complete, success);
    }

    /// 整张操作只消费已确认有效的完整结果，空歌单同样可以满足条件。
    pub(crate) fn playlist_complete(&self, id: &PlaylistId) -> bool {
        self.tracks
            .get(id)
            .is_some_and(|tracks| tracks.complete && tracks.fresh)
    }

    /// 构造空数据域(全部缓存为空,等 server 事件增量填充)。
    pub(crate) fn new() -> Self {
        Self {
            artist_albums: FxHashMap::default(),
            playlists: Vec::new(),
            albums: Vec::new(),
            album_details: FxHashMap::default(),
            albums_requested: FxHashMap::default(),
            tracks: FxHashMap::default(),
            tracks_generation: Revision::default(),
            tracks_requested: FxHashMap::default(),
            lyrics: FxHashMap::default(),
            liked_ids: FxHashMap::default(),
            local_play_counts: LocalPlayCounts::new(),
        }
    }
}

/// 本地完播次数，以及每首歌对应的后台查询状态。
pub(crate) struct LocalPlayCounts {
    /// 歌曲 id → 已缓存值或在飞查询状态；缺 id 表示还没查到或查询失败。
    entries: FxHashMap<SongId, LocalPlayCountEntry>,

    /// 上一 tick 已检查的 selection；变化后才允许重试缺失值。
    selected: Option<SongId>,

    /// 本地队列压力导致未提交时，允许下一帧再试一次。
    retry_unsent: bool,

    /// 统计采集范围变化后，旧回执不能覆盖新查询。
    generation: Revision,
}

/// 一首歌在本地完播次数 cache 中的完整状态。
#[derive(Clone, Copy)]
enum LocalPlayCountEntry {
    /// 已提交查询，尚未收到 completion event。
    Loading,

    /// 查询期间发生过 eof，随后到达的旧 response 必须丢弃。
    StaleInFlight,

    /// Mineral 本地已记录的自然播完次数。
    Ready(u32),
}

impl LocalPlayCounts {
    /// 构造空缓存。
    fn new() -> Self {
        Self {
            entries: FxHashMap::default(),
            selected: None,
            retry_unsent: false,
            generation: Revision::default(),
        }
    }

    /// 读取一首歌已缓存的自然播完次数。
    ///
    /// # Params:
    ///   - `song_id`: 目标歌曲
    ///
    /// # Return:
    ///   已查询到的次数；无值或查询失败时为 `None`
    pub(crate) fn get(&self, song_id: &SongId) -> Option<&u32> {
        match self.entries.get(song_id) {
            Some(LocalPlayCountEntry::Ready(count)) => Some(count),
            Some(LocalPlayCountEntry::Loading | LocalPlayCountEntry::StaleInFlight) | None => None,
        }
    }

    /// 当前是否没有任何已查询到的值。
    ///
    /// # Return:
    ///   没有缓存值时为 `true`
    #[cfg(test)]
    pub(crate) fn has_no_cached_values(&self) -> bool {
        self.entries
            .values()
            .all(|entry| !matches!(entry, LocalPlayCountEntry::Ready(_)))
    }

    pub(crate) fn generation(&self) -> Revision {
        self.generation
    }

    /// 缓存命中或查询在途时复用；已提交的失败请求等待重新选中后再查。
    pub(crate) fn request(
        &mut self,
        song_id: SongId,
        submit: impl FnOnce(SongId, Revision) -> Result<(), SubmitError>,
    ) {
        let reselected = self.selected.as_ref() != Some(&song_id);
        if !reselected && !self.retry_unsent {
            return;
        }
        self.selected = Some(song_id.clone());
        self.retry_unsent = false;
        let Entry::Vacant(entry) = self.entries.entry(song_id.clone()) else {
            return;
        };
        match submit(song_id, self.generation) {
            Ok(()) => {
                entry.insert(LocalPlayCountEntry::Loading);
            }
            Err(error) => {
                self.retry_unsent = reselected && error != SubmitError::Disconnected;
                mineral_log::warn!(target: "prefetch", ?error, retry = self.retry_unsent, "播放统计查询未提交");
            }
        }
    }

    /// 离开可查询的歌曲 selection。
    pub(crate) fn leave_selection(&mut self) {
        self.selected = None;
    }

    /// 收束一首歌的后台查询，把有效结果转成 cache，并过滤过期或意外 response。
    ///
    /// # Params:
    ///   - `song_id`: completion event 关联的歌曲
    ///   - `count`: 查询返回的自然播完次数
    ///
    /// # Return:
    ///   新值已写入 cache 时为 `true`
    pub(crate) fn complete(&mut self, song_id: &SongId, count: Option<u32>) -> bool {
        match self.entries.entry(song_id.clone()) {
            Entry::Vacant(_) => false,
            Entry::Occupied(mut entry) => match *entry.get() {
                LocalPlayCountEntry::Loading => {
                    let Some(count) = count else {
                        entry.remove();
                        return false;
                    };
                    entry.insert(LocalPlayCountEntry::Ready(count));
                    true
                }
                LocalPlayCountEntry::StaleInFlight => {
                    entry.remove();
                    false
                }
                LocalPlayCountEntry::Ready(_) => false,
            },
        }
    }

    /// 记录一次自然播完：已有 cache 原地加一，在飞查询标成过期。
    ///
    /// # Params:
    ///   - `song_id`: 自然播完的歌曲
    ///
    /// # Return:
    ///   已有 cache 被更新时为 `true`；尚无基数时为 `false`
    pub(crate) fn note_eof(&mut self, song_id: &SongId) -> bool {
        let Some(entry) = self.entries.get_mut(song_id) else {
            return false;
        };
        match entry {
            LocalPlayCountEntry::Loading => {
                *entry = LocalPlayCountEntry::StaleInFlight;
                false
            }
            LocalPlayCountEntry::StaleInFlight => false,
            LocalPlayCountEntry::Ready(count) => {
                *count = count.saturating_add(1);
                true
            }
        }
    }

    /// 清空所有值与 selection-scoped 查询状态。
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.selected = None;
        self.retry_unsent = false;
        self.generation = self.generation.next();
    }
}
