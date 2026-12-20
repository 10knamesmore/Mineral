//! 目录按来源注册顺序合并，脚本查询和客户端重放使用同一份变换后的快照。

use std::mem;
use std::sync::Arc;
use std::time::Duration;

use mineral_model::{Album, Playlist, PlaylistId, SourceKind};
use mineral_protocol::{Event, LibraryEvent};
use mineral_script::{
    CurateOutcome, CuratedEntry, PlaylistBrief, QueryId, ResolveValue, ScriptSender,
};
use parking_lot::Mutex;
use rustc_hash::{FxHashMap, FxHashSet};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

use super::favorites::{Backfill, FavoriteImports};
use crate::StatsRecorder;
use crate::notify::Notifier;
use crate::persistence::ServerStore;
use crate::reads::SourceReads;

#[derive(Clone)]
pub(crate) struct Library {
    pub(super) inner: Arc<Inner>,
}

pub(super) struct Inner {
    reads: SourceReads,

    pub(super) persist: ServerStore,

    pub(super) notify: Notifier,

    pub(super) stats: StatsRecorder,

    pub(super) backfill: Backfill,

    hook_timeout: Duration,

    pub(super) favorites_lock: AsyncMutex<FavoriteImports>,

    /// 启动、收藏变更和自建歌单写入都可能重读同一份 Mineral 目录。
    pub(super) aggregate_rebuild: AsyncMutex<()>,

    /// 串行发布目录，避免脚本变换或本地查询期间被另一份来源更新插队。
    pipeline: AsyncMutex<()>,

    pub(super) catalog: Mutex<Catalog>,
}

#[derive(Default)]
pub(super) struct Catalog {
    /// 换代时取消旧读取；发布前在同一把锁内检查代次，覆盖脚本返回与刷新并发的情况。
    pub(super) playlists_generation: CancellationToken,

    pub(super) albums_generation: CancellationToken,

    pub(super) favorites_generation: CancellationToken,

    saved_albums: FxHashMap<SourceKind, Vec<Album>>,

    playlists: FxHashMap<SourceKind, SourcePlaylists>,

    /// 本轮尚未发布首份歌单列表或失败结论的来源。
    pub(super) pending: FxHashSet<SourceKind>,

    parked: Vec<QueryId>,

    snapshot: Option<Vec<Playlist>>,
}

struct SourcePlaylists {
    raw: Vec<Playlist>,

    /// 脚本透传时直接使用原列表，隐藏和改名只影响展示。
    curated: Option<Vec<Playlist>>,
}

impl Catalog {
    fn new(sources: impl IntoIterator<Item = SourceKind>) -> Self {
        let pending = FxHashSet::from_iter(sources);
        Self {
            snapshot: pending.is_empty().then(Vec::new),
            pending,
            ..Self::default()
        }
    }

    /// 查询只在本轮最后一个来源的变换结果已经写入快照后恢复。
    fn conclude(
        &mut self,
        source: SourceKind,
        update: Option<SourcePlaylists>,
        snapshot: Vec<Playlist>,
    ) -> Vec<QueryId> {
        if let Some(update) = update {
            self.playlists.insert(source, update);
        }
        self.snapshot = Some(snapshot);
        self.pending.remove(&source);
        if self.pending.is_empty() {
            mem::take(&mut self.parked)
        } else {
            Vec::new()
        }
    }
}

impl Library {
    pub(crate) fn new(
        reads: SourceReads,
        persist: ServerStore,
        notify: Notifier,
        stats: StatsRecorder,
        backfill: Backfill,
        hook_timeout: Duration,
    ) -> Self {
        let catalog = Catalog::new(reads.channels().iter().map(|channel| channel.source()));
        Self {
            inner: Arc::new(Inner {
                reads,
                persist,
                notify,
                stats,
                backfill,
                hook_timeout,
                favorites_lock: AsyncMutex::default(),
                aggregate_rebuild: AsyncMutex::default(),
                pipeline: AsyncMutex::default(),
                catalog: Mutex::new(catalog),
            }),
        }
    }

    pub(crate) fn reads(&self) -> &SourceReads {
        &self.inner.reads
    }

    pub(super) fn sources(&self) -> impl Iterator<Item = SourceKind> {
        self.reads()
            .channels()
            .iter()
            .map(|channel| channel.source())
    }

    /// 在同一份目录快照上重放歌单和专辑，释放目录锁后读取本地时长和收藏。
    pub(crate) async fn replay(&self) -> Vec<Event> {
        let mut events = Vec::new();
        let (albums, playlists) = {
            let catalog = self.inner.catalog.lock();
            (
                (!catalog.saved_albums.is_empty()).then(|| self.merged_albums(&catalog)),
                catalog.snapshot.clone(),
            )
        };
        if let Some(albums) = albums {
            events.push(Event::Library(Box::new(self.album_snapshot(albums).await)));
        }
        if let Some(playlists) = playlists {
            events.push(Event::Library(Box::new(
                self.playlist_snapshot(playlists).await,
            )));
        }
        for source in self.sources() {
            if let Some(ids) = self.load_favorited_ids(source).await {
                events.push(Event::Library(Box::new(
                    LibraryEvent::LikedSongIdsFetched { source, ids },
                )));
            }
        }
        events
    }

    // 详情缓存可独立于目录更新。只给发出的快照补时长，避免重放或其他来源刷新时带回旧值。
    async fn playlist_snapshot(&self, mut playlists: Vec<Playlist>) -> LibraryEvent {
        for source in self.sources() {
            self.inner
                .persist
                .fill_playlist_durations(source, &mut playlists)
                .await;
        }
        LibraryEvent::LibrarySnapshot { playlists }
    }

    async fn album_snapshot(&self, mut albums: Vec<Album>) -> LibraryEvent {
        for source in self.sources() {
            self.inner
                .persist
                .fill_album_durations(source, &mut albums)
                .await;
        }
        LibraryEvent::SavedAlbumsSnapshot { albums }
    }

    fn merged_albums(&self, catalog: &Catalog) -> Vec<Album> {
        self.sources()
            .filter_map(|source| catalog.saved_albums.get(&source))
            .flatten()
            .cloned()
            .collect()
    }

    pub(super) async fn publish_albums(
        &self,
        source: SourceKind,
        albums: Vec<Album>,
        generation: &CancellationToken,
    ) {
        let _serial = self.inner.pipeline.lock().await;
        let merged = {
            let mut catalog = self.inner.catalog.lock();
            if generation.is_cancelled() {
                return;
            }
            catalog.saved_albums.insert(source, albums);
            self.merged_albums(&catalog)
        };
        let event = self.album_snapshot(merged).await;
        let _publication = self.inner.catalog.lock();
        if !generation.is_cancelled() {
            self.inner.notify.library_event(event);
        }
    }

    /// 所有来源均已给出结果时立即返回，否则在最后一次提交时回复脚本。
    pub(crate) fn library_snapshot_or_park(&self, query: QueryId) -> Option<Vec<Playlist>> {
        let mut catalog = self.inner.catalog.lock();
        if catalog.pending.is_empty() {
            catalog.snapshot.clone()
        } else {
            catalog.parked.push(query);
            None
        }
    }

    pub(super) async fn publish_playlists(
        &self,
        source: SourceKind,
        raw: Option<Vec<Playlist>>,
        generation: &CancellationToken,
    ) {
        let _serial = self.inner.pipeline.lock().await;
        if generation.is_cancelled() {
            return;
        }
        let update = match raw {
            Some(raw) => Some(SourcePlaylists {
                curated: self.curate(Some(source), &raw).await,
                raw,
            }),
            // 缓存已发布后刷新失败，保留缓存，避免重复执行跨来源变换。
            None if !self.inner.catalog.lock().pending.contains(&source) => return,
            None => None,
        };
        let merged = {
            let catalog = self.inner.catalog.lock();
            if generation.is_cancelled() {
                return;
            }
            self.sources()
                .filter_map(|src| {
                    if src == source
                        && let Some(list) = &update
                    {
                        return Some(list);
                    }
                    catalog.playlists.get(&src)
                })
                .flat_map(|list| list.curated.as_ref().unwrap_or(&list.raw))
                .cloned()
                .collect::<Vec<_>>()
        };
        let snapshot = self.curate(None, &merged).await.unwrap_or(merged);
        let event = self.playlist_snapshot(snapshot.clone()).await;
        let mut catalog = self.inner.catalog.lock();
        if generation.is_cancelled() {
            return;
        }
        let parked = catalog.conclude(source, update, snapshot);
        self.inner.notify.library_event(event);
        if !parked.is_empty()
            && let Some(sender) = self.inner.notify.script_sender()
        {
            let briefs = catalog
                .snapshot
                .iter()
                .flatten()
                .map(PlaylistBrief::from)
                .collect::<Vec<_>>();
            for query in parked {
                sender.resolve(query, ResolveValue::Playlists(briefs.clone()));
            }
        }
    }

    async fn curate(&self, source: Option<SourceKind>, list: &[Playlist]) -> Option<Vec<Playlist>> {
        let sender = self
            .inner
            .notify
            .script_sender()
            .filter(ScriptSender::is_attached)?;
        let briefs = list.iter().map(PlaylistBrief::from).collect();
        match sender
            .curate_playlists(source, briefs, self.inner.hook_timeout)
            .await
        {
            CurateOutcome::Identity => None,
            CurateOutcome::Curated(entries) => Some(apply_curated(list.to_vec(), entries)),
        }
    }
}

/// 按脚本返回的顺序保留歌单，只允许覆盖名称和简介。忽略未知或重复的 ID。
fn apply_curated(originals: Vec<Playlist>, entries: Vec<CuratedEntry>) -> Vec<Playlist> {
    let mut by_id = originals
        .into_iter()
        .map(|p| (p.id.clone(), p))
        .collect::<FxHashMap<PlaylistId, Playlist>>();
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        let Some(mut playlist) = by_id.remove(&entry.id) else {
            mineral_log::warn!(
                target: "library",
                id = entry.id.qualified(),
                "curate 返回未知或重复 id,丢弃该条"
            );
            continue;
        };
        if let Some(name) = entry.name {
            playlist.name = name;
        }
        if let Some(description) = entry.description {
            playlist.description = description;
        }
        out.push(playlist);
    }
    out
}

#[cfg(test)]
mod tests {
    use mineral_model::{Playlist, PlaylistId, SourceKind};
    use mineral_script::CuratedEntry;
    use pretty_assertions::assert_eq;

    use super::{Catalog, SourcePlaylists, apply_curated};

    /// 极简歌单(netease 源,名字即 id 便于断言)。
    fn pl(id: &str, name: &str) -> Playlist {
        Playlist::builder()
            .id(PlaylistId::new(SourceKind::NETEASE, id))
            .name(name.to_owned())
            .build()
    }

    /// 采纳条目(可选 name 覆盖)。
    fn entry(id: &str, name: Option<&str>) -> CuratedEntry {
        CuratedEntry {
            id: PlaylistId::new(SourceKind::NETEASE, id),
            name: name.map(str::to_owned),
            description: None,
        }
    }

    /// id 对回:省略 = 隐藏,顺序 = 展示序,name/description 覆盖生效。
    #[test]
    fn apply_curated_maps_ids_back_in_order() {
        let originals = vec![pl("a", "甲"), pl("b", "乙"), pl("c", "丙")];
        let entries = vec![entry("c", None), entry("a", Some("甲改"))];
        let out = apply_curated(originals, entries);
        let got = out
            .iter()
            .map(|p| (p.id.value(), p.name.as_str()))
            .collect::<Vec<(&str, &str)>>();
        assert_eq!(
            got,
            vec![("c", "丙"), ("a", "甲改")],
            "b 被省略即隐藏;顺序按返回序;name 覆盖"
        );
    }

    /// 未知 id 丢弃(warn),重复 id 取首见——两者都不炸、不复制。
    #[test]
    fn apply_curated_drops_unknown_and_duplicate_ids() {
        let originals = vec![pl("a", "甲"), pl("b", "乙")];
        let entries = vec![
            entry("a", None),
            entry("ghost", None),
            entry("a", Some("重复")),
            entry("b", None),
        ];
        let out = apply_curated(originals, entries);
        let got = out
            .iter()
            .map(|p| (p.id.value(), p.name.as_str()))
            .collect::<Vec<(&str, &str)>>();
        assert_eq!(
            got,
            vec![("a", "甲"), ("b", "乙")],
            "未知 id 与重复 id 都被丢弃,首见生效"
        );
    }

    /// 初始完备:全部源结论过一次才算;parked 只在完备时刻取走。
    #[test]
    fn complete_only_after_all_sources_concluded() {
        let mut catalog = Catalog::new([SourceKind::NETEASE, SourceKind::BILIBILI]);
        assert!(!catalog.pending.is_empty());
        let raw = vec![pl("a", "甲")];
        catalog.conclude(
            SourceKind::NETEASE,
            Some(SourcePlaylists {
                raw: raw.clone(),
                curated: None,
            }),
            raw.clone(),
        );
        assert!(!catalog.pending.is_empty(), "还有源在途");
        catalog.conclude(SourceKind::BILIBILI, None, raw);
        assert!(catalog.pending.is_empty(), "失败/不支持也是结论(空贡献)");
    }

    /// 重拉失败(None 结论)不得清掉已有原始数据。
    #[test]
    fn failure_conclusion_keeps_existing_raw() {
        let mut catalog = Catalog::new([SourceKind::NETEASE]);
        let raw = vec![pl("a", "甲")];
        catalog.conclude(
            SourceKind::NETEASE,
            Some(SourcePlaylists {
                raw: raw.clone(),
                curated: None,
            }),
            raw.clone(),
        );
        catalog.conclude(SourceKind::NETEASE, None, raw);
        assert_eq!(
            catalog
                .playlists
                .get(&SourceKind::NETEASE)
                .map(|list| list.raw.len()),
            Some(1),
            "失败结论只是空贡献兜底,不清已有数据"
        );
    }
}
