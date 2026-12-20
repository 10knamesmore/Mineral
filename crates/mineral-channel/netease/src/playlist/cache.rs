//! 同一次加载的旧预览和版本检查共用一份歌单关系与歌曲详情。

use mineral_channel_core::store::{NamespaceStore, PlaylistCacheEntry};
use mineral_model::{Playlist, PlaylistId, Song, SongId};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::convert::playlist_entries_from_order;

pub(super) struct CachedPlaylist {
    pub entry: PlaylistCacheEntry,

    pub songs: FxHashMap<SongId, Song>,
}

impl CachedPlaylist {
    pub async fn load(store: &dyn NamespaceStore, id: &PlaylistId) -> Option<Self> {
        let entry = store.get_playlist_cache(id).await.unwrap_or_else(|error| {
            mineral_log::warn!(target: "netease", playlist = %id,
                error = mineral_log::chain(&error), "读取歌单缓存失败");
            None
        })?;
        let mut seen = FxHashSet::default();
        let ids = entry
            .entries
            .iter()
            .map(|entry| &entry.song_id)
            .filter(|id| id.namespace() == store.source() && seen.insert(*id))
            .cloned()
            .collect::<Vec<_>>();
        let songs = store.get_meta_batch(&ids).await.unwrap_or_else(|error| {
            mineral_log::warn!(target: "netease", playlist = %id,
                error = mineral_log::chain(&error), "读取歌单歌曲详情失败");
            FxHashMap::default()
        });
        Some(Self { entry, songs })
    }

    pub fn preview(&self, id: &PlaylistId) -> Option<Playlist> {
        let entries = playlist_entries_from_order(&self.entry.entries, &self.songs);
        let count = u64::try_from(self.entry.entries.len()).ok()?;
        (!entries.is_empty()).then(|| {
            Playlist::builder()
                .id(id.clone())
                .name(self.entry.name.clone().unwrap_or_default())
                .web_url(self.entry.web_url.clone())
                .track_count(count)
                .entries(entries)
                .build()
        })
    }
}

fn cache_is_current(cached: Option<i64>, remote: Option<i64>) -> bool {
    // 旧缓存可能把缺失的 trackUpdateTime 保存为 0。
    remote.is_some_and(|time| time > 0) && cached == remote
}

pub(super) fn current(
    cached: Option<CachedPlaylist>,
    remote: Option<i64>,
) -> Option<CachedPlaylist> {
    cached.filter(|cache| cache_is_current(cache.entry.track_update_time, remote))
}

#[cfg(test)]
mod tests {
    use mineral_channel_core::store::CachedPlaylistEntry;
    use mineral_model::{CollectionIndex, PlaylistEntry, PlaylistId, SongId, SourceKind};
    use mineral_server::ServerStore;

    use super::{CachedPlaylist, cache_is_current, current};
    use crate::convert::{playlist_entries_from_order, playlist_order};
    use crate::wire::playlist::TrackId;

    /// 写入指定版本及曲目，供缓存重建测试使用。
    async fn seed_cache(
        persist: &ServerStore,
        id: &PlaylistId,
        name: Option<&str>,
        version: Option<i64>,
        entries: &[PlaylistEntry],
    ) -> Result<(), mineral_server::StoreError> {
        for entry in entries {
            persist
                .scope(entry.song.source())
                .upsert_meta_batch(&[&entry.song])
                .await?;
        }
        let relations = entries
            .iter()
            .map(|entry| CachedPlaylistEntry {
                index: entry.index,
                song_id: entry.song.id.clone(),
            })
            .collect::<Vec<_>>();
        persist
            .scope(SourceKind::NETEASE)
            .put_playlist_cache(id, name, None, version, &relations)
            .await
    }

    /// 来源句柄只能重建自己的歌曲；保留重复 relation 和跳过外来源后的 index 缺口。
    #[tokio::test]
    async fn batch_rebuild_preserves_duplicates_without_reading_foreign_sources()
    -> color_eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let persist = ServerStore::open(&dir.path().join("test.db")).await?;
        let id = PlaylistId::new(SourceKind::NETEASE, "555");
        let netease = mineral_test::with_name(mineral_test::song("42"), "网易歌曲");
        let bilibili = mineral_test::with_source(
            mineral_test::with_name(mineral_test::song("42"), "视频音轨"),
            SourceKind::BILIBILI,
        );
        let entries = [(4, netease.clone()), (8, bilibili), (12, netease)]
            .into_iter()
            .map(|(index, song)| {
                PlaylistEntry::builder()
                    .index(CollectionIndex::new(index))
                    .song(song)
                    .build()
            })
            .collect::<Vec<_>>();
        seed_cache(&persist, &id, Some("混源歌单"), Some(700), &entries).await?;
        let rebuilt = CachedPlaylist::load(&persist.scope(SourceKind::NETEASE), &id)
            .await
            .and_then(|cached| cached.preview(&id))
            .ok_or_else(|| color_eyre::eyre::eyre!("已写入歌单应能重建"))?;
        assert_eq!(
            rebuilt.entries,
            entries
                .into_iter()
                .filter(|entry| entry.song.source() == SourceKind::NETEASE)
                .collect::<Vec<_>>(),
            "只重建当前来源，保留坐标和重复次数"
        );
        Ok(())
    }

    /// 版本戳完全相等才复用缓存。
    #[test]
    fn current_only_when_equal() {
        assert!(cache_is_current(Some(100), Some(100)));
        assert!(!cache_is_current(Some(99), Some(100)));
        assert!(!cache_is_current(Some(101), Some(100)));
    }

    /// 旧库缓存无版本戳(None)一律不复用,由上层补版本戳。
    #[test]
    fn none_version_never_current() {
        assert!(!cache_is_current(None, Some(100)));
        assert!(!cache_is_current(None, None));
        assert!(!cache_is_current(Some(0), Some(0)));
    }

    /// 版本一致时按【远端 trackIds 顺序】重建,而非本地缓存写入时的顺序。
    #[tokio::test]
    async fn rebuild_uses_remote_order_when_version_matches() -> color_eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let persist = ServerStore::open(&dir.path().join("test.db")).await?;
        let id = PlaylistId::new(SourceKind::NETEASE, "555");

        // 写入时顺序 1,2,3,版本戳 700
        let songs = vec![
            mineral_test::song("10001"),
            mineral_test::song("10002"),
            mineral_test::song("10003"),
        ];
        let entries = PlaylistEntry::enumerate(songs);
        seed_cache(&persist, &id, Some("我的歌单"), Some(700), &entries).await?;

        // 远端版本一致,但 trackIds 给出新顺序 3,1,2 → 重建应跟远端
        let remote_order = playlist_order(&[10003, 10001, 10002].map(|id| TrackId { id }));
        let cached = CachedPlaylist::load(&persist.scope(SourceKind::NETEASE), &id).await;
        let current = current(cached, Some(700))
            .ok_or_else(|| color_eyre::eyre::eyre!("版本一致应命中缓存"))?;
        let rebuilt = playlist_entries_from_order(&remote_order, &current.songs);
        let got = rebuilt
            .iter()
            .map(|entry| entry.song.id.value().to_owned())
            .collect::<Vec<String>>();
        assert_eq!(
            got,
            ["10003", "10001", "10002"],
            "应按远端 trackIds 顺序重建"
        );
        Ok(())
    }

    /// 版本不一致时返回 None(上层按加载意图取数)。
    #[tokio::test]
    async fn version_mismatch_misses() -> color_eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let persist = ServerStore::open(&dir.path().join("test.db")).await?;
        let id = PlaylistId::new(SourceKind::NETEASE, "555");
        seed_cache(
            &persist,
            &id,
            Some("我的歌单"),
            Some(700),
            &PlaylistEntry::enumerate(vec![mineral_test::song("10001")]),
        )
        .await?;
        // 远端版本戳变成 800
        let cached = CachedPlaylist::load(&persist.scope(SourceKind::NETEASE), &id).await;
        assert!(
            current(cached, Some(800)).is_none(),
            "版本变更不得复用旧歌单快照"
        );
        Ok(())
    }

    /// 完全无缓存时返回 None。
    #[tokio::test]
    async fn rebuild_miss_returns_none() -> color_eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let persist = ServerStore::open(&dir.path().join("test.db")).await?;
        let id = PlaylistId::new(SourceKind::NETEASE, "999");
        assert!(
            CachedPlaylist::load(&persist.scope(SourceKind::NETEASE), &id)
                .await
                .is_none(),
            "无缓存应 miss"
        );
        Ok(())
    }

    /// 远端检查前按缓存自身顺序重建预览。
    #[tokio::test]
    async fn stale_rebuilds_in_cached_order() -> color_eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let persist = ServerStore::open(&dir.path().join("test.db")).await?;
        let id = PlaylistId::new(SourceKind::NETEASE, "555");
        let songs = vec![mineral_test::song("10001"), mineral_test::song("10002")];
        let entries = PlaylistEntry::enumerate(songs);
        seed_cache(&persist, &id, Some("我的歌单"), Some(700), &entries).await?;

        let Some(rebuilt) = CachedPlaylist::load(&persist.scope(SourceKind::NETEASE), &id)
            .await
            .and_then(|cache| cache.preview(&id))
        else {
            return Err(color_eyre::eyre::eyre!("有缓存应能降级重建"));
        };
        let got = rebuilt
            .entries
            .iter()
            .map(|entry| entry.song.id.value().to_owned())
            .collect::<Vec<String>>();
        assert_eq!(got, vec!["10001", "10002"], "降级按缓存顺序重建");
        Ok(())
    }

    /// Missing metadata 只留下 index gap，不把后续 authoritative index 压紧。
    #[tokio::test]
    async fn rebuild_preserves_gap_when_metadata_is_missing() -> color_eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let persist = ServerStore::open(&dir.path().join("test.db")).await?;
        let id = PlaylistId::new(SourceKind::NETEASE, "555");
        let scope = persist.scope(SourceKind::NETEASE);
        scope.upsert_meta(&mineral_test::song("10001")).await?;
        scope.upsert_meta(&mineral_test::song("10003")).await?;
        scope
            .put_playlist_cache(
                &id,
                Some("我的歌单"),
                None,
                Some(700),
                &[
                    CachedPlaylistEntry {
                        index: CollectionIndex::new(0),
                        song_id: SongId::new(SourceKind::NETEASE, "10001"),
                    },
                    CachedPlaylistEntry {
                        index: CollectionIndex::new(1),
                        song_id: SongId::new(SourceKind::NETEASE, "10002"),
                    },
                    CachedPlaylistEntry {
                        index: CollectionIndex::new(2),
                        song_id: SongId::new(SourceKind::NETEASE, "10003"),
                    },
                ],
            )
            .await?;
        let Some(rebuilt) = CachedPlaylist::load(&scope, &id)
            .await
            .and_then(|cache| cache.preview(&id))
        else {
            return Err(color_eyre::eyre::eyre!("有剩余 metadata 应能重建"));
        };
        assert_eq!(
            rebuilt
                .entries
                .iter()
                .map(|entry| entry.index.get())
                .collect::<Vec<u64>>(),
            vec![0, 2]
        );
        Ok(())
    }
}
