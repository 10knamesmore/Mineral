//! 点播、切歌结算、歌词读取与媒体信息富化。

use mineral_model::{PlaybackMediaInfo, Song, SongId};
use mineral_protocol::{
    AdvanceKind, FinishReason, PlayCursor, PlayMode, PlayQueueError, PlaybackOrigin, ReadIntent,
    ReadKind,
};
use mineral_stats::{
    Actor, FinishReason as StatsFinishReason, PlayAudioSnapshot, PlayOrigin, QueueContext,
};

use super::{PlayerCore, PlayerHandle};
use crate::playback;
use crate::playback_instance::PlaybackSlot;
use crate::queue::{QUEUE_CAP, enter_shuffle, entries};
use crate::state::State;
use crate::{pending_from_start, stats_play_mode};

impl PlayerCore {
    /// 整队点播。校验失败时保留当前播放、队列、预排和撤销记录。
    pub fn play_queue(
        &mut self,
        songs: Vec<Song>,
        target: usize,
        context: QueueContext,
    ) -> Result<(), PlayQueueError> {
        let len = songs.len();
        if len == 0 {
            return Err(PlayQueueError::Empty);
        }
        if len > QUEUE_CAP {
            return Err(PlayQueueError::CapacityExceeded {
                len,
                cap: QUEUE_CAP,
            });
        }
        let song = songs
            .get(target)
            .cloned()
            .ok_or(PlayQueueError::TargetOutOfBounds { target, len })?;
        let queue = entries(songs);
        let st = &mut self.state;
        self.handle.settle_interrupted(st);
        st.queue = queue;
        st.cursor = PlayCursor::InQueue(target);
        st.queue_context = context;
        st.queue_undo = None;
        st.original_queue = None;
        if st.play_mode == PlayMode::Shuffle {
            enter_shuffle(st);
        } else {
            st.bump_queue();
        }
        st.advance = Some(AdvanceKind::RandomAccess);
        self.handle
            .start_song(st, song, PlayOrigin::Explicit, Actor::User);
        Ok(())
    }

    /// 单曲点播允许队列外歌曲；已有同曲游标时保留这一次入队的位置。
    pub fn play_song(&mut self, song: &Song) {
        let st = &mut self.state;
        self.handle.settle_interrupted(st);
        if let Some(index) = locate_song(st, &song.id) {
            st.cursor = PlayCursor::InQueue(index);
        }
        st.advance = Some(AdvanceKind::RandomAccess);
        self.handle
            .start_song(st, song.clone(), PlayOrigin::Explicit, Actor::User);
    }

    /// Lua 只提交 ID，歌曲和位置取自同一份队列。
    pub(crate) fn play_script_song(&mut self, id: &SongId) {
        let st = &mut self.state;
        let Some(index) = locate_song(st, id) else {
            mineral_log::warn!(target: "script", song_id = id.qualified(), "play: 不在当前队列,忽略");
            return;
        };
        let Some(entry) = st.queue.get(index) else {
            return;
        };
        let song = entry.song.clone();
        self.handle.settle_interrupted(st);
        st.cursor = PlayCursor::InQueue(index);
        st.advance = Some(AdvanceKind::RandomAccess);
        self.handle
            .start_song(st, song, PlayOrigin::Script, Actor::Script);
    }
}

impl PlayerHandle {
    pub(super) fn settle_interrupted(&self, st: &State) {
        if let Some(song) = &st.current_song {
            self.record_play_end(StatsFinishReason::Skip, self.audio_snapshot().position_ms);
            self.notify().track_finished(song, FinishReason::Skip);
        }
    }

    /// 先撤销实例再停音频，迟到的媒体完成事件无法再提交 Play。
    pub(crate) fn stop_audio(&self, st: &mut State) {
        if let Some(current) = st.current_slot.take() {
            current.cancel();
        }
        st.invalidate_prefetch();
        self.audio().stop();
        self.set_last_seen_finished_seq(self.audio_snapshot().track_finished_seq);
    }

    /// 旧曲已按入口结算，游标和切歌方向已经确定。媒体解析由新实例异步执行。
    pub(crate) fn start_song(&self, st: &mut State, song: Song, origin: PlayOrigin, actor: Actor) {
        mineral_log::info!(target: "player", song_id = song.id.as_str(), title = %song.name, "play song");
        self.stop_audio(st);
        let slot = PlaybackSlot::new(song.id.clone());
        st.current_slot = Some(slot.clone());
        st.current_song = Some(song.clone());
        st.media_info = None;
        st.direct_media = None;
        st.play_origin = None;
        st.bump_current();
        self.on_play_start(st, origin, actor);
        self.save_session(st);
        playback::start_current(self, song, slot);
    }

    /// 普通起播和无缝轮转都在实例成为当前曲时记账并读取歌词。
    pub(crate) fn on_play_start(&self, st: &State, origin: PlayOrigin, actor: Actor) {
        let (Some(song), Some(slot)) = (&st.current_song, &st.current_slot) else {
            return;
        };
        if let Some(pending) = pending_from_start(
            song.clone(),
            stats_play_mode(st.play_mode),
            song.duration_ms.and_then(|d| i64::try_from(d).ok()),
            st.play_origin.unwrap_or(PlaybackOrigin::Remote),
            origin,
            actor,
            st.take_play_context(&song.id),
        ) {
            self.inner.stats.play_started(pending);
        }
        if let (Some(info), Some(origin)) = (&st.media_info, st.play_origin) {
            self.enrich_from_media_info(info, origin);
        }
        self.load_lyrics(slot);
    }

    fn load_lyrics(&self, slot: &PlaybackSlot) {
        let instance_id = slot.instance_id;
        let song_id = slot.song_id.clone();
        let cancellation = slot.cancellation.clone();
        let player = self.clone();
        self.inner.spawner.spawn("player-lyrics", async move {
            let source = song_id.namespace();
            let reads = player.library().reads();
            let Some(channel) = reads.channel_for(source) else {
                return;
            };
            let read = reads.run(
                source,
                ReadKind::Lyrics,
                Some(song_id.qualified()),
                ReadIntent::Foreground,
                channel.lyrics(&song_id),
            );
            match cancellation.run_until_cancelled(read).await {
                Some(Ok(lyrics)) => {
                    player.lyrics_ready(instance_id, song_id, lyrics);
                }
                Some(Err(error)) => {
                    mineral_log::debug!(
                        target: "player",
                        song_id = %song_id.qualified(),
                        instance_id = %instance_id,
                        error = mineral_log::chain(&error),
                        "读取歌词失败"
                    );
                }
                None => {}
            }
        });
    }

    pub(crate) fn enrich_from_media_info(&self, info: &PlaybackMediaInfo, origin: PlaybackOrigin) {
        self.inner.stats.enrich_play_audio(
            PlayAudioSnapshot {
                audio_format: info.format.clone(),
                bitrate_bps: info.bitrate_bps.map(i64::from),
                quality: Some(self.inner.playback_quality),
                bit_depth: info.bit_depth.map(i64::from),
                substituted: info.substituted,
            },
            origin,
        );
    }

    pub(crate) fn record_play_end(&self, reason: StatsFinishReason, listen_ms: u64) {
        self.inner
            .stats
            .play_ended(reason, i64::try_from(listen_ms).unwrap_or(i64::MAX));
    }
}

fn locate_song(st: &State, id: &SongId) -> Option<usize> {
    st.cursor
        .queue_index()
        .filter(|&at| st.queue.get(at).is_some_and(|entry| entry.song.id == *id))
        .or_else(|| st.queue.iter().position(|entry| entry.song.id == *id))
}
