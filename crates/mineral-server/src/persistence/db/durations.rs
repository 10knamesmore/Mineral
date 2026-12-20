//! 目录只取每个集合的曲目数和总时长，不重建曲目和艺人。

use mineral_model::{Album, Playlist, SourceKind};
use rustc_hash::FxHashMap;
use sea_orm::sea_query::ExprTrait;
use sea_orm::{ColumnTrait, DbErr, EntityTrait, JoinType, QueryFilter, QuerySelect};

use crate::persistence::ServerStore;
use crate::persistence::entity::album_cache::{albums, tracks};
use crate::persistence::entity::{playlist_entries, song_meta, user_playlist_entries};

type DurationRow = (String, i64, i64, Option<i64>);

impl ServerStore {
    pub(crate) async fn fill_playlist_durations(
        &self,
        source: SourceKind,
        playlists: &mut [Playlist],
    ) {
        let Some(db) = self.pool() else {
            return;
        };
        if !playlists
            .iter()
            .any(|p| p.source() == source && p.duration_ms.is_none())
        {
            return;
        }
        // 按条目计数，重复歌曲计入每一次出现。LEFT JOIN 保留尚无元数据的条目。
        let rows = if source == SourceKind::MINERAL {
            user_playlist_entries::Entity::find()
                .join(
                    JoinType::LeftJoin,
                    user_playlist_entries::Entity::belongs_to(song_meta::Entity)
                        .from((
                            user_playlist_entries::Column::SongNamespace,
                            user_playlist_entries::Column::SongValue,
                        ))
                        .to((song_meta::Column::Namespace, song_meta::Column::SongValue))
                        .into(),
                )
                .select_only()
                .column(user_playlist_entries::Column::PlaylistId)
                .column_as(user_playlist_entries::Column::Position.count(), "entries")
                .column_as(song_meta::Column::DurationMs.count(), "known")
                .column_as(song_meta::Column::DurationMs.sum(), "total")
                .group_by(user_playlist_entries::Column::PlaylistId)
                .into_tuple::<DurationRow>()
                .all(db)
                .await
        } else {
            playlist_entries::Entity::find()
                .filter(playlist_entries::Column::PlaylistNamespace.eq(source.name()))
                .join(
                    JoinType::LeftJoin,
                    playlist_entries::Entity::belongs_to(song_meta::Entity)
                        .from((
                            playlist_entries::Column::SongNamespace,
                            playlist_entries::Column::SongValue,
                        ))
                        .to((song_meta::Column::Namespace, song_meta::Column::SongValue))
                        .into(),
                )
                .select_only()
                .column(playlist_entries::Column::PlaylistValue)
                .column_as(playlist_entries::Column::CollectionIndex.count(), "entries")
                .column_as(song_meta::Column::DurationMs.count(), "known")
                .column_as(song_meta::Column::DurationMs.sum(), "total")
                .group_by(playlist_entries::Column::PlaylistValue)
                .into_tuple::<DurationRow>()
                .all(db)
                .await
        };
        let totals = complete_totals(source, rows);
        for playlist in playlists {
            if playlist.source() == source
                && playlist.duration_ms.is_none()
                && let Some(&(count, duration)) = totals.get(playlist.id.value())
                && playlist.track_count == count
            {
                playlist.duration_ms = Some(duration);
            }
        }
    }

    pub(crate) async fn fill_album_durations(&self, source: SourceKind, albums: &mut [Album]) {
        let Some(db) = self.pool() else {
            return;
        };
        if !albums
            .iter()
            .any(|a| a.source() == source && a.duration_ms.is_none())
        {
            return;
        }
        // 过期专辑仍可用于目录预览。详情头和收藏目录各自提供的曲目数都要与缓存一致。
        let rows = tracks::Entity::find()
            .join(
                JoinType::InnerJoin,
                tracks::Entity::belongs_to(albums::Entity)
                    .from((tracks::Column::Namespace, tracks::Column::AlbumId))
                    .to((albums::Column::Namespace, albums::Column::AlbumId))
                    .into(),
            )
            .filter(tracks::Column::Namespace.eq(source.name()))
            .select_only()
            .column(tracks::Column::AlbumId)
            .column_as(tracks::Column::CollectionIndex.count(), "entries")
            .column_as(tracks::Column::DurationMs.count(), "known")
            .column_as(tracks::Column::DurationMs.sum(), "total")
            .group_by(tracks::Column::AlbumId)
            .having(
                albums::Column::TrackCount
                    .is_null()
                    .or(tracks::Column::CollectionIndex
                        .count()
                        .eq(albums::Column::TrackCount.into_expr())),
            )
            .into_tuple::<DurationRow>()
            .all(db)
            .await;
        let totals = complete_totals(source, rows);
        for album in albums {
            if album.source() == source
                && album.duration_ms.is_none()
                && let Some(&(count, duration)) = totals.get(album.id.value())
                && album.track_count.is_none_or(|expected| expected == count)
            {
                album.duration_ms = Some(duration);
            }
        }
    }
}

// SUM 跳过 NULL。只要一首缺时长，合计就不能作整张时长。
fn complete_totals(
    source: SourceKind,
    rows: Result<Vec<DurationRow>, DbErr>,
) -> FxHashMap<String, (u64, u64)> {
    let rows = rows.unwrap_or_else(|error| {
        mineral_log::warn!(target: "library", source = source.name(), error = mineral_log::chain(&error), "从缓存汇总曲目时长失败");
        Vec::new()
    });
    rows.into_iter()
        .filter(|(_, count, known, _)| count == known)
        .filter_map(|(id, count, _, total)| {
            Some((id, (count.try_into().ok()?, total?.try_into().ok()?)))
        })
        .collect()
}
