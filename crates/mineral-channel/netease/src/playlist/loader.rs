//! 网易歌单流保留身份顺序与已获取详情，每次消费推进一个请求窗口。

use async_stream::try_stream;
use futures_util::stream::BoxStream;
use futures_util::{StreamExt, TryStreamExt, stream};
use mineral_channel_core::store::{CachedPlaylistEntry, NamespaceStore};
use mineral_channel_core::{FetchSnapshot, PlaylistDetail};
use mineral_model::{CachePolicy, PlaylistId, Song, SongId};
use rustc_hash::{FxHashMap, FxHashSet};

use super::cache::{self, CachedPlaylist};
use crate::Result;
use crate::config::PlaylistFetchConfig;
use crate::convert;
use crate::{api, transport::Transport};

/// 请求窗口参数；每份流独占自己的进度，不在暂停期间持有共享锁。
pub(crate) struct PlaylistLoader {
    /// 构造期注入的请求批次参数。
    config: PlaylistFetchConfig,
}

impl PlaylistLoader {
    /// 与 channel 共用请求批次配置。
    pub(crate) fn new(config: &PlaylistFetchConfig) -> Self {
        Self {
            config: config.clone(),
        }
    }

    /// 先展示已有曲目，再按需检查当前远端顺序；只有最后一份新鲜快照完整。
    pub(crate) fn load<'a>(
        &'a self,
        transport: &'a Transport,
        persist: Option<&'a dyn NamespaceStore>,
        id: &'a PlaylistId,
        cache: CachePolicy,
    ) -> BoxStream<'a, Result<FetchSnapshot<PlaylistDetail>>> {
        Box::pin(try_stream! {
            let cached = match (cache, persist) {
                (CachePolicy::UseCache, Some(store)) => {
                    CachedPlaylist::load(store, id).await
                }
                _ => None,
            };
            if let Some(playlist) = cached.as_ref().and_then(|cache| cache.preview(id)) {
                yield FetchSnapshot::Cached(PlaylistDetail {
                    playlist,
                    complete: false,
                });
            }
            let mut pages = fetch(transport, persist, &self.config, id, cache, cached);
            while let Some(detail) = pages.try_next().await? {
                yield FetchSnapshot::Fresh(detail);
            }
        })
    }
}

/// 从最新歌单顺序生成结果；完整请求失败时保留已写入的批次，供下次补拉复用。
fn fetch<'a>(
    transport: &'a Transport,
    persist: Option<&'a dyn NamespaceStore>,
    config: &'a PlaylistFetchConfig,
    id: &'a PlaylistId,
    policy: CachePolicy,
    cached: Option<CachedPlaylist>,
) -> BoxStream<'a, Result<PlaylistDetail>> {
    Box::pin(try_stream! {
        let meta = api::playlist::detail(transport, id, 0).await?.playlist;
        let mut playlist = convert::playlist_info_to_model(&meta, Vec::new())?;
        let order = convert::playlist_order(&meta.track_ids);
        let version = meta.track_update_time.filter(|time| *time > 0);
        let cached = cache::current(cached, version);
        let unchanged = cached.as_ref().is_some_and(|cached| {
            cached.entry.name.as_ref() == Some(&playlist.name)
                && cached.entry.web_url == playlist.web_url
                && cached.entry.entries == order
        });
        // 只写完整顺序，避免首批结果截短歌单。
        if !unchanged && let Some(scope) = persist
            && let Err(error) = scope.put_playlist_cache(
                id, Some(&playlist.name), playlist.web_url.as_ref(), version, &order,
            ).await
        {
            if policy == CachePolicy::Reload {
                Err(error)?;
            } else {
                mineral_log::warn!(target: "netease", playlist = %id, error = mineral_log::chain(&error), "写入歌单身份顺序失败");
            }
        }
        let mut songs = cached.map(|cache| cache.songs).unwrap_or_default();
        let mut checked: usize = 0;
        let mut requested_details = FxHashSet::default();
        let window = config.batch_size().get().saturating_mul(config.max_concurrent().get());
        let last_missing = order.iter().rposition(|entry| !songs.contains_key(&entry.song_id));
        loop {
            let mut end = checked.saturating_add(window).min(order.len());
            // 窗口之后已全命中时，本次就可以交付完整歌单。
            if last_missing.is_none_or(|index| index < end) {
                end = order.len();
            }
            let missing = missing_songs(&order[checked..end], &songs, &mut requested_details);
            let batches = missing.chunks(config.batch_size().get())
                .map(<[SongId]>::to_vec)
                .collect::<Vec<_>>();
            let mut requests = stream::iter(batches.into_iter().enumerate().map(
                |(batch, ids)| async move {
                    let result = api::song::songs_detail(transport, &ids).await;
                    (batch, ids.len(), result)
                },
            )).buffer_unordered(config.max_concurrent().get());
            while let Some((batch, requested, result)) = requests.next().await {
                let tracks = match result {
                    Ok(tracks) => tracks,
                    Err(error) => {
                        mineral_log::warn!(target: "netease", playlist = %id, batch, requested,
                            error = mineral_log::chain(&error), "歌单歌曲详情批次失败，保留已有缓存");
                        Err(error)?
                    }
                };
                let fetched = tracks.into_iter()
                    .map(convert::album_song_to_model)
                    .collect::<Result<Vec<_>>>()?;
                mineral_log::debug!(target: "netease", playlist = %id, batch, requested, returned = fetched.len(), "歌单歌曲详情批次完成");
                if fetched.len() != requested {
                    mineral_log::warn!(target: "netease", playlist = %id, batch, requested, returned = fetched.len(),
                        "部分歌单身份未返回歌曲详情，保留原始位置缺口");
                }
                let refs = fetched.iter().collect::<Vec<_>>();
                if let Some(scope) = persist
                    && let Err(error) = scope.upsert_meta_batch(&refs).await
                {
                    if policy == CachePolicy::Reload {
                        Err(error)?;
                    } else {
                        mineral_log::warn!(target: "netease", playlist = %id, batch, error = mineral_log::chain(&error), "缓存歌单歌曲详情失败");
                    }
                }
                songs.extend(fetched.into_iter().map(|song| (song.id.clone(), song)));
            }
            playlist.entries.extend(convert::playlist_entries_from_order(&order[checked..end], &songs));
            checked = end;
            let complete = checked == order.len();
            mineral_log::info!(target: "netease", playlist = %id, total = order.len(), loaded = playlist.entries.len(), complete,
                "歌单曲目批次完成");
            if complete {
                yield PlaylistDetail::complete(playlist);
                break;
            }
            yield PlaylistDetail { playlist: playlist.clone(), complete };
        }
    })
}

/// 相同歌曲在歌单中可重复出现，但缺失详情只请求一次；请求顺序保留首次出现位置。
fn missing_songs(
    order: &[CachedPlaylistEntry],
    cached: &FxHashMap<SongId, Song>,
    requested: &mut FxHashSet<SongId>,
) -> Vec<SongId> {
    order
        .iter()
        .map(|entry| &entry.song_id)
        .filter(|id| !cached.contains_key(*id) && requested.insert((*id).clone()))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use rustc_hash::{FxHashMap, FxHashSet};

    use super::missing_songs;
    use crate::convert::playlist_order;
    use crate::wire::playlist::TrackId;

    #[test]
    fn missing_details_reuse_cache_without_losing_duplicate_positions() {
        let cached_song = mineral_test::song("1");
        let other = mineral_test::song("2");
        let order = playlist_order(&[1, 2, 2].map(|id| TrackId { id }));
        let cached = FxHashMap::from_iter([(cached_song.id.clone(), cached_song)]);
        assert_eq!(
            missing_songs(&order, &cached, &mut FxHashSet::default()),
            vec![other.id]
        );
    }
}
