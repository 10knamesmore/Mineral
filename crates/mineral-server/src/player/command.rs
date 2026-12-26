//! 各入口只描述播放意图。相对跳转、上一首和播放模式在命令执行时读取当前状态。

use mineral_model::{Song, SongId};
use mineral_protocol::{PlayMode, Repeat};
use mineral_stats::Actor;
use tokio::sync::oneshot::error::RecvError;

use super::{PlayerCore, PlayerHandle};

pub(crate) enum PlayerCommand {
    Pause,

    Resume,

    Toggle,

    Stop,

    Next,

    Previous,

    SeekTo(u64),

    SeekBy(i64),

    SetVolume(u8),

    SetMode(PlayMode),

    CycleMode,

    Shuffle(bool),

    Repeat(Repeat),

    Play(Box<Song>),

    PlayFromQueue(SongId),
}

impl PlayerHandle {
    /// 平台与脚本回调不等待播放循环。
    pub(crate) fn send(&self, actor: Actor, command: PlayerCommand) {
        self.post(move |core| core.execute(actor, command));
    }

    /// 同一连接的下一条有序请求可以观察到本次操作提交的状态。
    pub(crate) async fn execute(&self, command: PlayerCommand) -> Result<(), RecvError> {
        self.request(move |core| core.execute(Actor::User, command))
            .await
    }

    pub(crate) async fn restore_mode(&self, mode: PlayMode) -> Result<(), RecvError> {
        self.request(move |core| core.restore_play_mode(mode)).await
    }
}

impl PlayerCore {
    fn execute(&mut self, actor: Actor, command: PlayerCommand) {
        match command {
            PlayerCommand::Pause => self.pause_playback(actor),
            PlayerCommand::Resume => self.resume_playback(actor),
            PlayerCommand::Toggle => self.toggle_playback(actor),
            PlayerCommand::Stop => self.stop_playback(),
            PlayerCommand::Next => self.next_song(actor),
            PlayerCommand::Previous => self.prev_or_restart(actor),
            PlayerCommand::SeekTo(ms) => self.seek_playback(ms, actor),
            PlayerCommand::SeekBy(delta_ms) => {
                let position = self.handle.audio_snapshot().position_ms;
                self.seek_playback(position.saturating_add_signed(delta_ms), actor);
            }
            PlayerCommand::SetVolume(pct) => self.set_playback_volume(pct, actor),
            PlayerCommand::SetMode(mode) => self.set_play_mode(mode, actor),
            PlayerCommand::CycleMode => self.cycle_play_mode(actor),
            PlayerCommand::Shuffle(on) => {
                self.set_play_mode(self.state.play_mode.with_shuffle(on), actor)
            }
            PlayerCommand::Repeat(mode) => {
                self.set_play_mode(self.state.play_mode.with_repeat(mode), actor)
            }
            PlayerCommand::Play(song) => self.play_song(&song),
            PlayerCommand::PlayFromQueue(id) => self.play_script_song(&id),
        }
    }
}
