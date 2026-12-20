//! 用 mineral-client 会话实现 TUI 后端，交付订阅更新和异步操作结论。

use std::sync::Arc;

use mineral_client::Client;
use mineral_client::operation::{Outcome, Pending, SubmitError, UnknownReason};
use mineral_client::state::{DownloadsDetailMirror, PcmBatch, PlaybackMirror, PlayerMirror};
use mineral_common::revision::Revision;
use mineral_model::{AlbumId, ArtistId, AudioSnapshot, OutputTarget, RefreshScope, Song, SongId};
use mineral_protocol::{
    AdvanceSubscription, DownloadId, DownloadTarget, Event, QueueContextWire, QueueOp,
    ReadActivity, ReadIntent, Request, SubscriptionId, SubscriptionTopic,
};

use super::completion::{Completion, CompletionQueue};
use super::port::{Backend, PlaybackCommand};

/// 持有 TUI 会话和操作回执。
pub(crate) struct ClientBackend {
    /// 会话 client。
    client: Client,

    /// 完成事件队列。
    completions: Arc<CompletionQueue>,
}

impl ClientBackend {
    /// 接管已建立订阅的客户端会话。
    #[must_use]
    pub(crate) fn new(client: Client) -> Self {
        Self {
            client,
            completions: CompletionQueue::new(),
        }
    }

    /// 把一条 pending 转成完成事件(在 tokio 任务里等待)。
    fn spawn_pending<T, F>(&self, pending: Result<Pending<T>, SubmitError>, wrap: F)
    where
        T: Send + 'static,
        F: FnOnce(Outcome<T>) -> Completion + Send + 'static,
    {
        let queue = Arc::clone(&self.completions);
        match pending {
            Ok(pending) => {
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        queue.push(wrap(pending.outcome().await));
                    });
                } else {
                    // 没有 runtime 就无法等待结果;丢弃结果句柄并记录警告。
                    mineral_log::warn!(target: "tui", "无 tokio runtime,操作结论无法回流");
                }
            }
            Err(error) => {
                queue.push(wrap(Outcome::Unknown {
                    reason: UnknownReason::NotSubmitted(error),
                }));
            }
        }
    }
}

impl Backend for ClientBackend {
    fn refresh_collections(&self, scope: RefreshScope) {
        let pending = self.client.refresh_collections(scope.clone());
        self.spawn_pending(pending, move |outcome| Completion::Refresh {
            scope,
            outcome,
        });
    }

    fn invalidate_collection_reads(&self, scope: &RefreshScope) {
        self.client.invalidate_collection_reads(scope);
    }
    fn playlist_operation(&self, op: mineral_protocol::PlaylistOp) {
        match op.clone() {
            mineral_protocol::PlaylistOp::SaveQueue { name } => {
                self.spawn_pending(self.client.save_queue_as_playlist(name), move |outcome| {
                    Completion::Playlist {
                        op,
                        outcome: outcome.map(|_| ()),
                    }
                })
            }
            mineral_protocol::PlaylistOp::Rename { id, name } => self
                .spawn_pending(self.client.rename_playlist(id, name), move |outcome| {
                    Completion::Playlist { op, outcome }
                }),
            mineral_protocol::PlaylistOp::Delete { id } => self
                .spawn_pending(self.client.delete_playlist(id), move |outcome| {
                    Completion::Playlist { op, outcome }
                }),
        }
    }

    fn audio_outputs(&self) {
        self.spawn_pending(self.client.audio_outputs(), Completion::AudioOutputs);
    }

    fn set_audio_output(&self, target: OutputTarget) {
        self.spawn_pending(
            self.client.set_audio_output(target),
            Completion::AudioOutputSelected,
        );
    }

    fn completions(&self) -> &Arc<CompletionQueue> {
        &self.completions
    }

    fn connected(&self) -> bool {
        self.client.connected()
    }

    fn drain_events(&self) -> Vec<Event> {
        self.client.mirror().drain_events()
    }

    fn events_dropped(&self) -> u64 {
        self.client.mirror().events_dropped()
    }

    fn with_player(&self, f: &mut dyn FnMut(&PlayerMirror)) {
        self.client.mirror().read_player(|player| f(player));
    }

    fn display_snapshot(&self) -> AudioSnapshot {
        self.client
            .mirror()
            .read_playback(PlaybackMirror::display_snapshot)
    }

    fn read_activity(&self) -> Option<ReadActivity> {
        self.client.read_activity()
    }

    fn downloads_summary(&self) -> mineral_protocol::DownloadSummary {
        self.client
            .mirror()
            .read_downloads_summary(mineral_protocol::DownloadSummary::clone)
    }

    fn with_downloads_detail(&self, f: &mut dyn FnMut(&DownloadsDetailMirror)) {
        self.client.mirror().read_downloads_detail(|detail| {
            if let Some(detail) = detail {
                f(detail);
            }
        });
    }

    fn subscribe(&self, topic: SubscriptionTopic) -> Result<SubscriptionId, SubmitError> {
        self.client.subscribe(topic)
    }

    fn unsubscribe(&self, topic: &SubscriptionTopic) -> Result<(), SubmitError> {
        self.client.unsubscribe(topic)
    }

    fn advance(&self, request: AdvanceSubscription) -> Result<(), SubmitError> {
        self.client.advance(request)
    }

    fn drain_pcm(&self) -> PcmBatch {
        self.client.drain_pcm()
    }

    fn playback(&self, command: PlaybackCommand) {
        self.client.fire(match command {
            PlaybackCommand::Pause => Request::Pause,
            PlaybackCommand::Resume => Request::Resume,
            PlaybackCommand::Seek(ms) => Request::Seek(ms),
            PlaybackCommand::SetVolume(pct) => Request::SetVolume(pct),
            PlaybackCommand::CyclePlayMode => Request::CyclePlayMode,
            PlaybackCommand::PrevOrRestart => Request::PrevOrRestart,
            PlaybackCommand::NextSong => Request::NextSong,
            PlaybackCommand::PlaySong(song) => Request::PlaySong(song),
            PlaybackCommand::InsertNext(songs, context) => {
                Request::QueueInsertNext { songs, context }
            }
            PlaybackCommand::Append(songs, context) => Request::QueueAppend { songs, context },
        });
    }

    fn play_queue(&self, songs: Vec<Song>, target: usize, context: QueueContextWire) {
        self.spawn_pending(
            self.client.play_queue(songs, target, context),
            Completion::PlayQueue,
        );
    }

    fn queue_edit(&self, op: QueueOp) {
        self.spawn_pending(self.client.queue_edit_pending(op), Completion::QueueEdit);
    }

    fn request_album(&self, id: AlbumId, intent: ReadIntent) -> Result<(), SubmitError> {
        self.client.request_album(id, intent)
    }

    fn request_artist(&self, id: ArtistId, intent: ReadIntent) -> Result<(), SubmitError> {
        self.client.request_artist(id, intent)
    }

    fn download(&self, target: DownloadTarget) {
        self.client.fire(Request::Download(target));
    }

    fn stop_download(&self, id: DownloadId) {
        self.spawn_pending(
            self.client.stop_download_pending(id),
            Completion::StopDownload,
        );
    }

    fn toggle_love(&self, song: Song) {
        let song_id = song.id.clone();
        self.spawn_pending(self.client.toggle_love(song), move |outcome| {
            Completion::Love { song_id, outcome }
        });
    }

    fn request_song_stats(&self, id: SongId, generation: Revision) -> Result<(), SubmitError> {
        let pending = self.client.request_song_stats(id.clone())?;
        self.spawn_pending(Ok(pending), move |outcome| Completion::SongStats {
            id,
            generation,
            outcome,
        });
        Ok(())
    }

    fn report_terminal_state(&self, rows: u16, cols: u16, fullscreen: bool, focused: bool) {
        self.client.fire(Request::TerminalState {
            rows,
            cols,
            fullscreen,
            focused,
        });
    }

    fn request_daemon_shutdown(&self) {
        self.client.fire(Request::Shutdown);
    }
}
