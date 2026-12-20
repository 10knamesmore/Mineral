//! 会话快照的组装、即时 / 节流落盘与读取。
//!
//! 启动接线只把快照中的播放模式应用到 player;队列、进度与音量仍保留在快照中,
//! 但不自动应用。
//!
//! 本模块实现 `PlayerCore` 的会话方法,并在 crate 内读取 `Inner` 状态。

use std::time::Instant;

use crate::persistence::{Error, SessionSnapshot};
use crate::player::PlayerCore;
use crate::state::State;

impl PlayerCore {
    /// 在状态锁内取完整快照。Stop 异步执行，新曲提交到音频引擎前进度从零开始。
    pub(crate) fn snapshot_session(&self, st: &State) -> SessionSnapshot {
        let audio = self.inner.audio.snapshot();
        SessionSnapshot {
            current: st.current_song.as_ref().map(|s| s.id.clone()),
            position_ms: if st.media_info.is_some() {
                audio.position_ms
            } else {
                0
            },
            play_mode: st.play_mode.name().to_owned(),
            volume: f64::from(audio.volume_pct) / 100.0,
            queue: st.queue.iter().map(|entry| entry.song.id.clone()).collect(),
        }
    }

    /// 与状态变更一起提交。连续点播可能落在同一个 IPC 批次，异步任务的调度
    /// 顺序没有保证，因此每次写入都在前一次事务结束后开始。
    pub(crate) fn save_session(&self, st: &mut State) {
        let snap = self.snapshot_session(st);
        let persist = self.inner.persist.clone();
        let previous = st.session_save.take();
        st.session_save = Some(tokio::spawn(async move {
            if let Some(previous) = previous {
                let _ = previous.await;
            }
            if let Err(e) = persist.session().save(&snap).await {
                mineral_log::warn!(target: "player", error = mineral_log::chain(&e), "会话保存失败");
            }
        }));
    }

    /// 停止接收新操作后，等待最后一次会话保存。
    pub(crate) async fn flush_session(&self) {
        let pending = self.inner.state.lock().session_save.take();
        if let Some(pending) = pending {
            let _ = pending.await;
        }
    }

    /// 读回上次会话快照;本方法不修改播放状态。
    ///
    /// # Return:
    ///   上次会话;无历史 / 降级 persist 返回 `Ok(None)`。
    pub(crate) async fn load_session(&self) -> Result<Option<SessionSnapshot>, Error> {
        self.inner.persist.session().load().await
    }

    /// 节流落盘:距上次周期 save 超过配置的 `session_save` 间隔才 save 一次(主要刷新 position)。
    /// 状态变化时调用 [`Self::save_session`]，此处只补周期进度。
    ///
    /// **空态守卫**:无当前曲且队列为空(如 daemon 刚启动还没人播)不落盘——空态没有
    /// 进度可刷,落盘只会用空快照覆盖上次非空会话的队列与进度。
    pub(crate) fn check_session_save(&self) {
        {
            let mut last = self.inner.last_session_save.lock();
            if last.elapsed() < self.inner.session_save {
                return;
            }
            *last = Instant::now();
        }
        let mut st = self.inner.state.lock();
        if st.current_song.is_some() || !st.queue.is_empty() {
            self.save_session(&mut st);
        }
    }
}
