//! 自动续播、预排、属性变更与会话保存。

use std::time::Duration;

use super::PlayerCore;
use crate::gapless;

impl PlayerCore {
    pub(super) async fn background_loop(self) {
        let mut tick = tokio::time::interval(Duration::from_millis(self.inner.player_tick_ms));
        loop {
            tick.tick().await;
            gapless::check_advance(&self);
            gapless::check_prefetch(&self);
            self.check_props();
            self.check_session_save();
        }
    }
}
