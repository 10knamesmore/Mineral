//! 记录搜索批次与播放地址解析结果。

use mineral_model::{SearchKind, SongId, SourceKind};
use mineral_protocol::SearchPayload;
use mineral_stats::{
    Actor, SearchOutcome, SearchTargetKind, StatsEvent, StreamOutcome, SystemEvent,
};

use crate::player::PlayerHandle;

impl PlayerHandle {
    pub(crate) fn record_search_result(
        &self,
        source: SourceKind,
        kind: SearchKind,
        query: &str,
        batch: u64,
        payload: &SearchPayload,
    ) {
        let target = match kind {
            SearchKind::Song => SearchTargetKind::Song,
            SearchKind::Album => SearchTargetKind::Album,
            SearchKind::Artist => SearchTargetKind::Artist,
            SearchKind::Playlist => SearchTargetKind::Playlist,
            SearchKind::User => return,
        };
        let count = match payload {
            SearchPayload::Songs(v) => v.len(),
            SearchPayload::Albums(v) => v.len(),
            SearchPayload::Playlists(v) => v.len(),
            SearchPayload::Artists(v) => v.len(),
        };
        self.inner.stats.record_search(
            Actor::User,
            query,
            target,
            source,
            i64::try_from(batch).unwrap_or(i64::MAX),
            Some(i64::try_from(count).unwrap_or(i64::MAX)),
            SearchOutcome::Ok,
        );
    }

    pub(crate) fn record_stream_resolution(
        &self,
        song: &SongId,
        outcome: StreamOutcome,
        for_prefetch: bool,
    ) {
        self.inner
            .stats
            .event(StatsEvent::System(SystemEvent::StreamResolution {
                song: song.clone(),
                quality_requested: self.playback_quality().as_str().to_owned(),
                outcome,
                for_prefetch,
            }));
    }
}
