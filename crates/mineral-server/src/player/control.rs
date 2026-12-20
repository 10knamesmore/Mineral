//! 队列编辑、播放模式和手动切歌。

use mineral_channel_core::ChannelCaps;
use mineral_common::revision::Revision;
use mineral_model::{Song, SongId, SourceKind};
use mineral_protocol::{FailureNotice, PlayMode, QueueEditOutcome, QueueOp};
use mineral_stats::{Actor, BehaviorEvent, PlayOrigin, QueueContext};

use super::PlayerCore;
use crate::queue::{self, advance_next, advance_prev, apply_play_mode, next_in_queue};
use crate::state::State;
use crate::stats_play_mode;

impl PlayerCore {
    /// 悬空时插在接续点前。空批次或容量不足时整批跳过。
    pub fn queue_insert_next(&self, songs: Vec<Song>, context: QueueContext) -> bool {
        self.enqueue(|st| queue::insert_next(st, songs, context))
    }

    /// 保序追加到队尾。空批次或容量不足时整批跳过。
    pub fn queue_append(&self, songs: Vec<Song>, context: QueueContext) -> bool {
        self.enqueue(|st| queue::append(st, songs, context))
    }

    fn enqueue(&self, insert: impl FnOnce(&mut State) -> bool) -> bool {
        let mut st = self.inner.state.lock();
        if !insert(&mut st) {
            return false;
        }
        st.invalidate_prefetch();
        self.audio().clear_next();
        st.notify_subscribers();
        self.save_session(&mut st);
        true
    }

    /// 删除、移动、批量清理或撤销。
    pub fn queue_edit(&self, op: &QueueOp) -> QueueEditOutcome {
        self.finish_edit(|st| queue::apply(st, op))
    }

    /// Lua 在状态锁外执行，只能修改读取时的那个队列版本。
    pub fn queue_reorder(&self, version: Option<Revision>, ids: &[SongId]) -> QueueEditOutcome {
        self.finish_edit(|st| {
            if version.is_some_and(|v| v != st.queue_version) {
                return QueueEditOutcome::Stale;
            }
            let outcome = queue::apply_order(st, ids);
            if outcome == QueueEditOutcome::Stale {
                self.notify().failure(if ids.len() > queue::QUEUE_CAP {
                    FailureNotice::QueueTransformFailed
                } else {
                    FailureNotice::QueueTransformInvalidSong
                });
            }
            outcome
        })
    }

    fn finish_edit(&self, edit: impl FnOnce(&mut State) -> QueueEditOutcome) -> QueueEditOutcome {
        let mut st = self.inner.state.lock();
        let previous = next_in_queue(&st).cloned();
        let outcome = edit(&mut st);
        if matches!(outcome, QueueEditOutcome::Applied { .. }) {
            if st.revalidate_prefetch_after_edit(previous.as_ref()) {
                self.audio().clear_next();
            }
            st.notify_subscribers();
            self.save_session(&mut st);
        }
        outcome
    }

    /// 全部已注册 channel 的能力声明(按注册顺序)。
    pub fn channel_caps(&self) -> Vec<(SourceKind, ChannelCaps)> {
        self.inner
            .channels
            .iter()
            .map(|ch| (ch.source(), ch.caps()))
            .collect()
    }

    pub fn cycle_play_mode(&self, actor: Actor) {
        self.change_mode(actor, PlayMode::cycle);
    }

    pub fn set_play_mode(&self, mode: PlayMode, actor: Actor) {
        self.change_mode(actor, |_| mode);
    }

    fn change_mode(&self, actor: Actor, select: impl FnOnce(PlayMode) -> PlayMode) {
        let mut st = self.inner.state.lock();
        let from = st.play_mode;
        let to = select(from);
        if from == to {
            return;
        }
        let previous = next_in_queue(&st).cloned();
        apply_play_mode(&mut st, to);
        if st.revalidate_prefetch_after_edit(previous.as_ref()) {
            self.audio().clear_next();
        }
        self.record_behavior(
            actor,
            BehaviorEvent::ModeChange {
                from_mode: stats_play_mode(from),
                to_mode: stats_play_mode(to),
            },
        );
        self.save_session(&mut st);
    }

    /// 启动时只恢复模式标志，保留磁盘上其余的会话字段。
    pub fn restore_play_mode(&self, mode: PlayMode) {
        self.inner.state.lock().play_mode = mode;
    }

    /// 进度超过阈值时回到开头，不计跳过。
    pub fn prev_or_restart(&self, actor: Actor) {
        let mut st = self.inner.state.lock();
        if st.current_song.is_none() {
            return;
        }
        if self.audio_snapshot().position_ms > self.inner.prev_restart_threshold_ms {
            self.audio().seek(0);
        } else if let Some(song) = advance_prev(&mut st) {
            self.settle_interrupted(&st);
            self.start_song(&mut st, song, PlayOrigin::AutoAdvance, actor);
        }
    }

    pub fn next_song(&self, actor: Actor) {
        self.skip_to_next(&mut self.inner.state.lock(), actor);
    }

    pub(crate) fn skip_to_next(&self, st: &mut State, actor: Actor) {
        if let Some(song) = advance_next(st) {
            self.settle_interrupted(st);
            self.start_song(st, song, PlayOrigin::AutoAdvance, actor);
        }
    }
}
