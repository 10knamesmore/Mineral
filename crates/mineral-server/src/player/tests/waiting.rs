//! 为后台播放任务让出执行时间，并以限时轮询观察异步状态。

use std::time::{Duration, Instant};

use tokio::sync::oneshot::error::RecvError;

use crate::player::{PlayerCore, PlayerHandle};

/// 让出执行时间，给后台任务运行的机会。
pub(super) async fn drain_spawned() {
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
}

/// 轮询播放 actor，区分条件超时与 actor 未回复。
pub(super) async fn wait_until(
    player: &PlayerHandle,
    pred: impl Fn(&mut PlayerCore) -> bool + Clone + Send + 'static,
) -> Result<bool, RecvError> {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if player.request(pred.clone()).await? {
            return Ok(true);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(false)
}
