//! 命令、异步完成事件与自动续播共用播放循环。只有关停会等待磁盘写入。

use std::sync::Arc;
use std::time::Duration;

use mineral_model::{Envelope, Lyrics, SongId};
use tokio::sync::{mpsc, oneshot};

use super::{Inner, PlayerCore, PlayerHandle};
use crate::playback_instance::{PlaybackInstanceId, PlaybackSlot};
use crate::state::State;
use crate::{gapless, playback};

pub(super) enum Message {
    Command(Box<dyn FnOnce(&mut PlayerCore) + Send>),

    Playback(Box<playback::Completion>),

    Lyrics(PlaybackInstanceId, SongId, Lyrics),

    Envelope(PlaybackInstanceId, SongId, Envelope),

    Tick,

    Shutdown(oneshot::Sender<()>),
}

impl PlayerHandle {
    pub(super) fn start(inner: Arc<Inner>, state: State, maintenance: bool) -> Self {
        let (commands, inbox) = mpsc::unbounded_channel();
        let handle = Self { inner, commands };
        let core = PlayerCore {
            handle: handle.clone(),
            state,
        };
        handle
            .inner
            .spawner
            .spawn("player", core.run(inbox, maintenance));
        handle
    }

    /// 同步回调只投递命令。关停后接收端关闭，迟到的回调随命令一起释放。
    pub(super) fn post(&self, command: impl FnOnce(&mut PlayerCore) + Send + 'static) {
        let _ = self.commands.send(Message::Command(Box::new(command)));
    }

    /// 在播放循环内完成一次同步操作。应答只确认状态提交，音源解析继续在后台运行。
    pub(super) async fn request<R: Send + 'static>(
        &self,
        command: impl FnOnce(&mut PlayerCore) -> R + Send + 'static,
    ) -> Result<R, oneshot::error::RecvError> {
        let (reply, result) = oneshot::channel();
        self.post(move |core| {
            let _ = reply.send(command(core));
        });
        result.await
    }

    /// 在前面已入队的命令执行后读取同一时刻的播放状态。
    pub(crate) async fn query<R: Send + 'static>(
        &self,
        read: impl FnOnce(&State) -> R + Send + 'static,
    ) -> Result<R, oneshot::error::RecvError> {
        self.request(move |core| read(&core.state)).await
    }

    pub(crate) fn inspect(&self, read: impl FnOnce(&State, &Self) + Send + 'static) {
        self.post(move |core| read(&core.state, &core.handle));
    }

    #[cfg(test)]
    pub(crate) async fn flush_session(&self) {
        if let Ok(Some(pending)) = self.request(|core| core.state.session_save.take()).await {
            let _ = pending.await;
        }
    }

    pub(crate) fn playback_completed(&self, result: playback::Completion) {
        let _ = self.commands.send(Message::Playback(Box::new(result)));
    }

    pub(super) fn lyrics_ready(&self, id: PlaybackInstanceId, song: SongId, lyrics: Lyrics) {
        let _ = self.commands.send(Message::Lyrics(id, song, lyrics));
    }

    pub(crate) fn envelope_ready(&self, slot: PlaybackSlot, envelope: Envelope) {
        let _ = self
            .commands
            .send(Message::Envelope(slot.instance_id, slot.song_id, envelope));
    }

    pub(crate) async fn shutdown(&self) -> Result<(), oneshot::error::RecvError> {
        let (reply, done) = oneshot::channel();
        let _ = self.commands.send(Message::Shutdown(reply));
        done.await
    }
}

impl PlayerCore {
    async fn run(mut self, mut inbox: mpsc::UnboundedReceiver<Message>, maintenance: bool) {
        let mut tick =
            tokio::time::interval(Duration::from_millis(self.handle.inner.player_tick_ms));
        loop {
            let message = tokio::select! {
                _ = tick.tick(), if maintenance => {
                    // 曲终推进排在已收到的预取裁决之后，避免越过队列中的 Skip。
                    let _ = self.handle.commands.send(Message::Tick);
                    continue;
                }
                message = inbox.recv() => message,
            };
            match message {
                Some(Message::Command(apply)) => apply(&mut self),
                Some(Message::Playback(result)) => result.apply(&mut self),
                Some(Message::Lyrics(id, song, lyrics)) => {
                    self.state.adopt_lyrics(id, &song, lyrics);
                }
                Some(Message::Envelope(id, song, envelope)) => {
                    self.state.adopt_envelope(id, &song, envelope);
                }
                Some(Message::Tick) => {
                    gapless::check_advance(&mut self);
                    gapless::check_prefetch(&mut self);
                    self.check_props();
                    self.check_session_save();
                }
                Some(Message::Shutdown(done)) => {
                    drop(inbox);
                    self.handle.stop_audio(&mut self.state);
                    if let Some(save) = self.state.session_save.take() {
                        let _ = save.await;
                    }
                    let _ = done.send(());
                    break;
                }
                None => break,
            }
        }
    }
}
