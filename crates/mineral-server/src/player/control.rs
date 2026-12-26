//! 队列编辑、播放模式和手动切歌。

use mineral_channel_core::ChannelCaps;
use mineral_common::revision::Revision;
use mineral_model::{Song, SongId, SourceKind};
use mineral_protocol::{FailureNotice, PlayMode, QueueEditOutcome, QueueOp};
use mineral_stats::{Actor, BehaviorEvent, PlayOrigin, QueueContext};

use super::{PlayerCore, PlayerHandle};
use crate::queue::{self, advance_next, advance_prev, apply_play_mode, next_in_queue};
use crate::state::State;
use crate::stats_play_mode;

impl PlayerCore {
    /// 悬空时插在接续点前。空批次或容量不足时整批跳过。
    pub fn queue_insert_next(&mut self, songs: Vec<Song>, context: QueueContext) -> bool {
        self.enqueue(|st| queue::insert_next(st, songs, context))
    }

    /// 保序追加到队尾。空批次或容量不足时整批跳过。
    pub fn queue_append(&mut self, songs: Vec<Song>, context: QueueContext) -> bool {
        self.enqueue(|st| queue::append(st, songs, context))
    }

    fn enqueue(&mut self, insert: impl FnOnce(&mut State) -> bool) -> bool {
        let st = &mut self.state;
        if !insert(st) {
            return false;
        }
        st.invalidate_prefetch();
        self.handle.audio().clear_next();
        st.notify_subscribers();
        self.handle.save_session(st);
        true
    }

    /// 删除、移动、批量清理或撤销。
    pub fn queue_edit(&mut self, op: &QueueOp) -> QueueEditOutcome {
        self.finish_edit(|st| queue::apply(st, op))
    }

    /// Lua 在播放循环外执行，只能修改读取时的那个队列版本。
    pub fn queue_reorder(&mut self, version: Option<Revision>, ids: &[SongId]) -> QueueEditOutcome {
        if version.is_some_and(|v| v != self.state.queue_version) {
            return QueueEditOutcome::Stale;
        }
        let outcome = self.finish_edit(|st| queue::apply_order(st, ids));
        if outcome == QueueEditOutcome::Stale {
            self.handle
                .notify()
                .failure(if ids.len() > queue::QUEUE_CAP {
                    FailureNotice::QueueTransformFailed
                } else {
                    FailureNotice::QueueTransformInvalidSong
                });
        }
        outcome
    }

    fn finish_edit(
        &mut self,
        edit: impl FnOnce(&mut State) -> QueueEditOutcome,
    ) -> QueueEditOutcome {
        let st = &mut self.state;
        let previous = next_in_queue(st).cloned();
        let outcome = edit(st);
        if matches!(outcome, QueueEditOutcome::Applied { .. }) {
            if st.revalidate_prefetch_after_edit(previous.as_ref()) {
                self.handle.audio().clear_next();
            }
            st.notify_subscribers();
            self.handle.save_session(st);
        }
        outcome
    }
}

impl PlayerHandle {
    /// 全部已注册 channel 的能力声明(按注册顺序)。
    pub fn channel_caps(&self) -> Vec<(SourceKind, ChannelCaps)> {
        self.channels()
            .iter()
            .map(|ch| (ch.source(), ch.caps()))
            .collect()
    }
}

impl PlayerCore {
    pub fn cycle_play_mode(&mut self, actor: Actor) {
        self.change_mode(actor, PlayMode::cycle);
    }

    pub fn set_play_mode(&mut self, mode: PlayMode, actor: Actor) {
        self.change_mode(actor, |_| mode);
    }

    fn change_mode(&mut self, actor: Actor, select: impl FnOnce(PlayMode) -> PlayMode) {
        let st = &mut self.state;
        let from = st.play_mode;
        let to = select(from);
        if from == to {
            return;
        }
        let previous = next_in_queue(st).cloned();
        apply_play_mode(st, to);
        if st.revalidate_prefetch_after_edit(previous.as_ref()) {
            self.handle.audio().clear_next();
        }
        self.handle.record_behavior(
            actor,
            BehaviorEvent::ModeChange {
                from_mode: stats_play_mode(from),
                to_mode: stats_play_mode(to),
            },
        );
        self.handle.save_session(st);
    }

    /// 启动时只恢复模式标志，保留磁盘上其余的会话字段。
    pub fn restore_play_mode(&mut self, mode: PlayMode) {
        self.state.play_mode = mode;
    }

    /// 进度超过阈值时回到开头，不计跳过。
    pub fn prev_or_restart(&mut self, actor: Actor) {
        let st = &mut self.state;
        if st.current_song.is_none() {
            return;
        }
        if self.handle.audio_snapshot().position_ms > self.handle.inner.prev_restart_threshold_ms {
            self.handle.audio().seek(0);
        } else if let Some(song) = advance_prev(st) {
            self.handle.settle_interrupted(st);
            self.handle
                .start_song(st, song, PlayOrigin::AutoAdvance, actor);
        }
    }

    pub fn next_song(&mut self, actor: Actor) {
        self.handle.skip_to_next(&mut self.state, actor);
    }
}

impl PlayerHandle {
    pub(crate) fn skip_to_next(&self, st: &mut State, actor: Actor) {
        if let Some(song) = advance_next(st) {
            self.settle_interrupted(st);
            self.start_song(st, song, PlayOrigin::AutoAdvance, actor);
        }
    }
}
