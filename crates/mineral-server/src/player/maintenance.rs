//! 周期收割任务结果、自动续播、预排与会话保存。

use std::time::Duration;

use super::PlayerCore;
use crate::gapless;

impl PlayerCore {
    /// 长跑后台 loop:每 tick 一次 events drain + auto-next + prefetch 检查。
    pub(super) async fn background_loop(self) {
        let mut tick = tokio::time::interval(Duration::from_millis(self.inner.player_tick_ms));
        loop {
            tick.tick().await;
            self.consume_events_once();
            gapless::check_advance(&self);
            gapless::check_prefetch(&self);
            self.check_props();
            self.check_session_save();
        }
    }
}
