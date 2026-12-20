//! 从 client 订阅镜像同步 App 状态,并把操作完成事件收敛成 UI 反馈。
//!
//! 每帧一次纯本地内存读,不产生 IPC;版本一致时连队列重段都不构造(直接跳过),
//! UI 自有状态不被推送覆盖。

use mineral_client::operation::{Outcome, SubmitError};
use mineral_model::RefreshScope;
use mineral_protocol::{QueueEditOutcome, ReadIntent, SubscriptionTopic};

use crate::components::toast::notifications::{TextTint, tinted_text_item};
use crate::runtime::backend::Completion;
use crate::runtime::prefetch::read_detail;
use crate::runtime::state::{DetailFetch, LibraryUpdate};

use super::App;

impl App {
    /// Explicit operations report local rejection instead of waiting for an unsent request.
    pub(crate) fn report_submit_error(&mut self, error: SubmitError) {
        let message = match error {
            SubmitError::QueueFull | SubmitError::InFlightLimit => {
                "Request not submitted: client is busy"
            }
            SubmitError::Disconnected => "Request not submitted: daemon disconnected",
        };
        self.notifications
            .flash(tinted_text_item(message.to_owned(), TextTint::Error));
    }

    /// 把镜像当前状态灌进 App 状态(每帧调一次,纯本地读)。
    pub(super) fn sync_from_backend(&mut self) {
        self.state
            .models
            .playback
            .apply_audio_snapshot(self.client.display_snapshot());

        self.sync_player();

        if let Some(reads) = self.client.read_activity() {
            self.state.models.reads = reads;
        }
        let summary = self.client.downloads_summary();
        self.download_notifier
            .feed(&mut self.notifications, &summary);
        self.state.models.downloads_summary = summary;
        self.sync_downloads_subscription();
    }

    /// Downloads 浮层生命周期 ↔ 明细订阅生命周期。
    fn sync_downloads_subscription(&mut self) {
        let open = self.overlays.has_downloads();
        if open == self.downloads_subscribed {
            if open {
                self.client.with_downloads_detail(&mut |detail| {
                    if self.downloads_revision != Some(detail.revision()) {
                        self.downloads_revision = Some(detail.revision());
                        self.state.models.downloads = detail.rows();
                        self.overlays.clamp_downloads(detail.len());
                    }
                });
            }
            return;
        }
        let result = if open {
            self.client
                .subscribe(SubscriptionTopic::DownloadsDetail)
                .map(|_id| ())
        } else {
            self.client.unsubscribe(&SubscriptionTopic::DownloadsDetail)
        };
        if result.is_err() {
            return;
        }
        self.downloads_subscribed = open;
        if !open {
            self.downloads_revision = None;
            self.state.models.downloads.clear();
        }
    }

    /// 取走操作完成事件并给出 UI 反馈。
    pub(super) fn drain_completions(&mut self) {
        for completion in self.client.completions().drain() {
            self.apply_completion(completion);
        }
    }

    /// 应用一条完成事件。
    fn apply_completion(&mut self, completion: Completion) {
        if let Completion::QueueEdit(outcome) = &completion {
            self.complete_queue_edit(outcome);
        }
        match completion {
            Completion::Refresh { scope, outcome } => {
                log_completion_failure(&outcome, "invalidate collection cache");
                if outcome.is_success() {
                    self.client.invalidate_collection_reads(&scope);
                    self.invalidate_pending_collection_playback(&scope);
                    let mut update = LibraryUpdate::default();
                    update.record(&self.state);
                    self.state.invalidate_collections(&scope);
                    update.finish(&mut self.state);
                    let fetch = match scope {
                        RefreshScope::Collections(_) => return,
                        RefreshScope::Playlist(id) => DetailFetch::PlaylistDetail(id),
                        RefreshScope::Album(id) => DetailFetch::AlbumDetail(id),
                    };
                    if let Err(error) = read_detail(
                        self.client.as_ref(),
                        &mut self.state.models.library,
                        fetch,
                        ReadIntent::Foreground,
                    ) {
                        self.report_submit_error(error);
                    }
                }
            }
            Completion::SongStats {
                id,
                generation,
                outcome,
            } => {
                if generation == self.state.models.library.local_play_counts.generation() {
                    log_completion_failure(&outcome, "query local song statistics");
                    let count = outcome
                        .into_success()
                        .flatten()
                        .map(|stats| stats.play_count);
                    self.state.apply_local_play_count(&id, count);
                }
            }
            Completion::Playlist { op, outcome } => {
                use mineral_protocol::{FailureKind, PlaylistOp};
                log_completion_failure(&outcome, "playlist operation");
                let message = match &outcome {
                    Outcome::Applied(()) | Outcome::Accepted(()) => match op {
                        PlaylistOp::SaveQueue { .. } => "Playlist saved",
                        PlaylistOp::Rename { .. } => "Playlist renamed",
                        PlaylistOp::Delete { .. } => "Playlist deleted",
                    },
                    Outcome::Failed { kind, .. } => match kind {
                        FailureKind::Invalid => "Check the playlist name and queue",
                        FailureKind::NotFound => "Playlist no longer exists",
                        FailureKind::Unavailable => "Playlist operation unavailable",
                        FailureKind::Conflict => "Playlist changed elsewhere",
                        FailureKind::Internal => "Could not update playlist",
                    },
                    Outcome::Unknown { .. } => {
                        "Playlist result unknown; check the library before retrying"
                    }
                };
                let tint = if outcome.is_success() {
                    TextTint::Normal
                } else {
                    TextTint::Error
                };
                self.notifications
                    .flash(tinted_text_item(message.to_owned(), tint));
            }
            Completion::AudioOutputs(outcome) => {
                if let Some(popup) = self.overlays.audio_settings_mut() {
                    popup.apply_devices(outcome, &self.state.models.playback.output.as_deref());
                }
            }
            Completion::AudioOutputSelected(outcome) => {
                if let Some(popup) = self.overlays.audio_settings_mut() {
                    popup.apply_selection(&outcome);
                } else if !outcome.is_success() {
                    self.notifications.flash(tinted_text_item(
                        "Audio output switch was not confirmed".to_owned(),
                        TextTint::Error,
                    ));
                }
            }
            Completion::PlayQueue(outcome) => match outcome {
                // Applied 只承载成功;业务失败在 client 侧已归一 `Failed`。
                failure @ (Outcome::Failed { .. } | Outcome::Unknown { .. }) => {
                    log_completion_failure(&failure, "play queue failed");
                    self.notifications.flash(tinted_text_item(
                        "Could not play queue".to_owned(),
                        TextTint::Error,
                    ));
                }
                Outcome::Applied(_) | Outcome::Accepted(_) => {}
            },
            Completion::QueueEdit(outcome) => match outcome {
                Outcome::Applied(QueueEditOutcome::Stale)
                | Outcome::Accepted(QueueEditOutcome::Stale) => {
                    self.notifications.flash(tinted_text_item(
                        "queue changed elsewhere, nothing done".to_owned(),
                        TextTint::Error,
                    ));
                }
                failure @ (Outcome::Failed { .. } | Outcome::Unknown { .. }) => {
                    log_completion_failure(&failure, "queue edit failed");
                    self.notifications.flash(tinted_text_item(
                        "Could not change queue".to_owned(),
                        TextTint::Error,
                    ));
                }
                Outcome::Applied(_) | Outcome::Accepted(_) => {}
            },
            Completion::Love { song_id, outcome } => {
                if let Outcome::Applied(loved) | Outcome::Accepted(loved) = outcome {
                    self.state.apply_loved(song_id, loved);
                } else {
                    log_completion_failure(&outcome, "喜欢切换未成功");
                    mineral_log::warn!(target: "tui", song_id = song_id.as_str(), "喜欢切换未成功");
                    self.notifications.flash(tinted_text_item(
                        "Could not update favorite".to_owned(),
                        TextTint::Error,
                    ));
                }
            }
            Completion::StopDownload(outcome) => {
                if let Some(message) = completion_failure(&outcome, "Could not stop download") {
                    self.notifications
                        .flash(tinted_text_item(message.to_owned(), TextTint::Error));
                }
            }
        }
    }
}

/// 完成结论 → 前端失败文案(`Applied` / `Accepted` 为 `None`)。
fn completion_failure<T>(outcome: &Outcome<T>, message: &'static str) -> Option<&'static str> {
    match outcome {
        failure @ (Outcome::Failed { .. } | Outcome::Unknown { .. }) => {
            log_completion_failure(failure, "operation failed");
            Some(message)
        }
        Outcome::Applied(_) | Outcome::Accepted(_) => None,
    }
}

/// 记录操作类别及 daemon 诊断，不把内部文本作为 UI 文案。
fn log_completion_failure<T>(outcome: &Outcome<T>, operation: &'static str) {
    match outcome {
        Outcome::Failed { kind, detail } => {
            mineral_log::warn!(target: "tui", operation, ?kind, detail, "operation failed");
        }
        Outcome::Unknown { reason } => {
            mineral_log::warn!(target: "tui", operation, error = mineral_log::chain(reason), "operation result unavailable");
        }
        Outcome::Applied(_) | Outcome::Accepted(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use mineral_protocol::{PlayCursor, PlayMode, PlaybackOrigin};

    use crate::test_support::app_with_queue;

    /// 重段版本相同时仍从后端镜像刷新轻量状态,并保留已有队列与当前曲。
    #[test]
    fn backend_sync_refreshes_light_state_without_section_changes() -> color_eyre::Result<()> {
        let mut app = app_with_queue(3, /*current_idx*/ 0)?;
        let queue_before = app.state.models.queue.songs.clone();
        let current_before = app.state.models.playback.track.clone();
        let versions_before = app.state.models.versions;
        app.state.models.playback.mode = PlayMode::RepeatOne;
        app.state.models.playback.play_origin = Some(PlaybackOrigin::Remote);
        app.state.models.queue.cursor = PlayCursor::InQueue(2);

        // 测试后端的镜像是顺序播放,与 UI 持有相同的重段版本。
        app.client.with_player(&mut |player| {
            assert_eq!(player.versions(), versions_before);
            assert_eq!(player.play_mode(), PlayMode::Sequential);
        });
        app.sync_from_backend();

        assert_eq!(app.state.models.playback.mode, PlayMode::Sequential);
        assert_eq!(app.state.models.playback.play_origin, None);
        assert_eq!(app.state.models.queue.cursor, PlayCursor::InQueue(0));
        assert_eq!(app.state.models.versions, versions_before);
        assert_eq!(app.state.models.queue.songs, queue_before);
        assert_eq!(app.state.models.playback.track, current_before);
        Ok(())
    }
}
