//! 本地播放状态、读取活动与 PCM，以及播放镜像就绪等待。

use std::sync::Arc;
use std::time::Duration;

use mineral_model::AudioSnapshot;
use mineral_protocol::ReadActivity;

use super::Client;
use crate::state::{PcmBatch, PlayerMirror};

impl Client {
    /// 等待播放镜像就绪(首个 Player 快照到达;断连立即返回)。
    ///
    /// # Params:
    ///   - `timeout`: 最长等待
    pub async fn wait_player_ready(&self, timeout: Duration) {
        let mirror = Arc::clone(self.mirror());
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if mirror.read_player(PlayerMirror::queue_ready) || !self.connected() {
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// 当前播放锚点(本地镜像;未收到为默认值)。
    #[must_use]
    pub fn playback_snapshot(&self) -> AudioSnapshot {
        self.mirror()
            .read_playback(|playback| playback.anchor().clone())
    }

    /// 展示用播放位置(本地单调钟推进)。
    #[must_use]
    pub fn playback_position_ms(&self) -> u64 {
        self.mirror()
            .read_playback(|playback| playback.position_ms(std::time::Instant::now()))
    }

    /// daemon 正在执行和排队的读取；尚未收到为 `None`。
    #[must_use]
    pub fn read_activity(&self) -> Option<ReadActivity> {
        self.mirror().read_activity()
    }

    /// 一次取走 PCM 近期窗口、对应的采样率和断续标记。
    #[must_use]
    pub fn drain_pcm(&self) -> PcmBatch {
        self.mirror().drain_pcm()
    }
}
