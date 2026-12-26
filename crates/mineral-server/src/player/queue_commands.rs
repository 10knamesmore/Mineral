use mineral_common::revision::Revision;
use mineral_model::{Song, SongId};
use mineral_protocol::{
    FailureNotice, PlayQueueError, PlayerSync, PlayerVersions, QueueEditOutcome, QueueOp,
};
use mineral_stats::{Actor, BehaviorEvent, QueueContext, QueueOp as StatsQueueOp};
use tokio::sync::oneshot::error::RecvError;

use super::PlayerHandle;

impl PlayerHandle {
    pub(crate) async fn queue_songs(&self) -> Result<Vec<Song>, RecvError> {
        self.request(|core| core.queue_songs()).await
    }

    pub(crate) async fn player_sync(&self, known: PlayerVersions) -> Result<PlayerSync, RecvError> {
        self.request(move |core| core.sync(known)).await
    }

    pub(crate) async fn play_queue(
        &self,
        songs: Vec<Song>,
        target: usize,
        context: QueueContext,
    ) -> Result<Result<(), PlayQueueError>, RecvError> {
        self.request(move |core| {
            let count = songs.len();
            core.play_queue(songs, target, context)?;
            core.handle
                .record_queue_op(Actor::User, StatsQueueOp::Set, None, count);
            Ok(())
        })
        .await
    }

    pub(crate) async fn queue_insert_next(
        &self,
        songs: Vec<Song>,
        context: QueueContext,
    ) -> Result<(), RecvError> {
        self.request(move |core| {
            let count = songs.len();
            let song = single_song_id(&songs);
            if core.queue_insert_next(songs, context) {
                core.handle
                    .record_queue_op(Actor::User, StatsQueueOp::InsertNext, song, count);
            }
        })
        .await
    }

    pub(crate) async fn queue_append(
        &self,
        songs: Vec<Song>,
        context: QueueContext,
    ) -> Result<(), RecvError> {
        self.request(move |core| {
            let count = songs.len();
            let song = single_song_id(&songs);
            if core.queue_append(songs, context) {
                core.handle
                    .record_queue_op(Actor::User, StatsQueueOp::Append, song, count);
            }
        })
        .await
    }

    /// Lua 在播放循环外执行，提交变换时校验快照版本，避免覆盖并发编辑。
    pub(crate) async fn queue_edit(
        &self,
        op: QueueOp,
        stats_op: StatsQueueOp,
        song: Option<SongId>,
    ) -> Result<QueueEditOutcome, RecvError> {
        let QueueOp::ApplyTransform { name, selected } = op else {
            return self
                .request(move |core| {
                    let before = core.queue_len();
                    let outcome = core.queue_edit(&op);
                    if matches!(outcome, QueueEditOutcome::Applied { .. }) {
                        // 纯重排记一条，批量清理记实际删除条数。
                        let count = before.abs_diff(core.queue_len()).max(1);
                        core.handle
                            .record_queue_op(Actor::User, stats_op, song, count);
                    }
                    outcome
                })
                .await;
        };

        let (queue, current, version) = self.request(|core| core.queue_snapshot()).await?;
        let count = queue.len();
        let ids = match self
            .queue_transform(name.clone(), queue, version, current, selected)
            .await
        {
            Ok(ids) => ids,
            Err(error) => {
                mineral_log::warn!(target: "script", name, error = mineral_log::chain(&error), "queue transform failed, leaving the queue untouched");
                self.notify().failure(FailureNotice::QueueTransformFailed);
                return Ok(QueueEditOutcome::NoOp);
            }
        };
        self.request(move |core| {
            let outcome = core.queue_reorder(Some(version), &ids);
            if matches!(outcome, QueueEditOutcome::Applied { .. }) {
                core.handle
                    .record_queue_op(Actor::User, stats_op, song, count);
            }
            outcome
        })
        .await
    }

    /// 投递脚本重排命令，不等待播放循环回执。
    pub(crate) fn reorder_from_script(&self, ids: Vec<SongId>, version: Option<Revision>) {
        self.post(move |core| {
            let before = core.queue_len();
            if matches!(
                core.queue_reorder(version, &ids),
                QueueEditOutcome::Applied { .. }
            ) {
                let after = core.queue_len();
                core.handle
                    .record_queue_op(Actor::Script, StatsQueueOp::Transform, None, after);
                mineral_log::debug!(target: "script", before, after, "queue reordered by script");
            }
        });
    }

    fn record_queue_op(&self, actor: Actor, op: StatsQueueOp, song: Option<SongId>, count: usize) {
        self.record_behavior(
            actor,
            BehaviorEvent::QueueOp {
                op,
                song,
                count: i64::try_from(count).unwrap_or(i64::MAX),
            },
        );
    }
}

fn single_song_id(songs: &[Song]) -> Option<SongId> {
    match songs {
        [song] => Some(song.id.clone()),
        _ => None,
    }
}
