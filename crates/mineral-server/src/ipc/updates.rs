//! 按订阅转发领域状态与事件，维护版本、分片和重同步快照。
//!
//! 每个订阅消费共享发布器的 watch 或 broadcast，按自己的版本发送增量。
//! 事件积压后补发可重放快照；下载明细按本订阅上次发送的内容计算变化。

use std::sync::Arc;

use mineral_common::revision::Revision;
use mineral_model::AudioSnapshot;
use mineral_protocol::{
    DOWNLOAD_DETAIL_PART_ROWS, PlayerVersions, ReadActivity, SessionMessage, SongDownloadView,
    SubscriptionId, UpdateEnvelope, UpdatePayload, fragment_download_detail,
    fragment_player_update,
};
use tokio::sync::{Notify, broadcast, mpsc, watch};

use crate::client::ClientHandle;
use crate::download::DownloadSnapshot;
use crate::publisher::diff_downloads;

/// 播放订阅泵:订阅即发一帧(版本门控),之后按领域变更推增量。
pub(super) async fn pump_player(
    client: ClientHandle,
    id: SubscriptionId,
    mut known: PlayerVersions,
    resync: Arc<Notify>,
    out: mpsc::Sender<SessionMessage>,
) {
    let mut changes = client.state_changes();
    let mut version = Revision::default();
    loop {
        let Ok(sync) = client.player_sync(known).await else {
            return;
        };
        known = sync.versions;
        version = version.next();
        for message in fragment_player_update(id, version, sync) {
            if out.send(message).await.is_err() {
                return;
            }
        }
        tokio::select! {
            changed = changes.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            () = resync.notified() => {
                // 重同步：清已知版本并重置更新序列，重发完整快照。
                known = PlayerVersions::default();
                version = Revision::default();
            }
        }
    }
}

/// 单值 watch 泵:订阅即发当前值,变化即发(积压由 watch 合并为最新值)。
async fn pump_watch<T, F>(
    mut rx: watch::Receiver<T>,
    id: SubscriptionId,
    out: mpsc::Sender<SessionMessage>,
    wrap: F,
) where
    T: Clone + Send + Sync + 'static,
    F: Fn(T) -> UpdatePayload + Send + 'static,
{
    let mut version = Revision::default();
    loop {
        let value = rx.borrow_and_update().clone();
        version = version.next();
        let message = SessionMessage::Update(UpdateEnvelope {
            subscription: id,
            version,
            parts: 1,
            index: 0,
            payload: wrap(value),
        });
        if out.send(message).await.is_err() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

/// 播放锚点泵。
pub(super) async fn pump_playback(
    rx: watch::Receiver<AudioSnapshot>,
    id: SubscriptionId,
    out: mpsc::Sender<SessionMessage>,
) {
    pump_watch(rx, id, out, |snapshot| {
        UpdatePayload::Playback(Box::new(snapshot))
    })
    .await;
}

pub(super) async fn pump_reads(
    rx: watch::Receiver<ReadActivity>,
    id: SubscriptionId,
    out: mpsc::Sender<SessionMessage>,
) {
    pump_watch(rx, id, out, |activity| {
        UpdatePayload::Reads(Box::new(activity))
    })
    .await;
}

/// 下载摘要泵。
pub(super) async fn pump_downloads_summary(
    rx: watch::Receiver<Arc<mineral_protocol::DownloadSummary>>,
    id: SubscriptionId,
    out: mpsc::Sender<SessionMessage>,
) {
    pump_watch(rx, id, out, |summary| {
        UpdatePayload::DownloadsSummary(summary.as_ref().clone())
    })
    .await;
}

/// watch 可合并多次变化。每次以上一份已入本连接发送队列的列表为基线。
pub(super) async fn pump_downloads_detail(
    mut snapshots: watch::Receiver<DownloadSnapshot>,
    id: SubscriptionId,
    resync: Arc<Notify>,
    out: mpsc::Sender<SessionMessage>,
) {
    let mut version = Revision::default();
    let mut previous: Option<Arc<Vec<SongDownloadView>>> = None;
    loop {
        let rows = Arc::clone(&snapshots.borrow_and_update().rows);
        // 大歌单入队时直接走快照分片，避免单个增量携带整张歌单。
        let delta = previous
            .as_ref()
            .filter(|old| old.len().abs_diff(rows.len()) <= DOWNLOAD_DETAIL_PART_ROWS)
            .map(|old| diff_downloads(old, &rows))
            .filter(|delta| delta.changes.len() <= DOWNLOAD_DETAIL_PART_ROWS);
        if let Some(delta) = delta {
            if delta.order.is_some() || !delta.changes.is_empty() {
                version = version.next();
                let message = SessionMessage::Update(UpdateEnvelope {
                    subscription: id,
                    version,
                    parts: 1,
                    index: 0,
                    payload: UpdatePayload::DownloadsDetailDelta(delta),
                });
                if out.send(message).await.is_err() {
                    return;
                }
            }
        } else {
            version = version.next();
            for message in fragment_download_detail(id, version, rows.as_ref().clone()) {
                if out.send(message).await.is_err() {
                    return;
                }
            }
        }
        previous = Some(rows);
        tokio::select! {
            changed = snapshots.changed() => if changed.is_err() {
                return;
            },
            () = resync.notified() => previous = None,
        }
    }
}

/// 按类别转发广播。订阅开始和广播积压时补发服务能力或曲库快照。
pub(super) async fn pump_events(
    mut rx: broadcast::Receiver<mineral_protocol::Event>,
    category: mineral_protocol::Subscription,
    id: SubscriptionId,
    client: ClientHandle,
    out: mpsc::Sender<SessionMessage>,
) {
    let mut version = Revision::default();
    let replay = client.replay_frames(category).await;
    if send_events(replay, id, &mut version, &out).await.is_err() {
        return;
    }
    loop {
        match rx.recv().await {
            Ok(event) => {
                if event.subscription() != category {
                    continue;
                }
                if send_events([event], id, &mut version, &out).await.is_err() {
                    return;
                }
            }
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                mineral_log::warn!(
                    target: "ipc",
                    category = ?category,
                    skipped,
                    "事件积压,尝试补发当前快照"
                );
                let replay = client.replay_frames(category).await;
                if send_events(replay, id, &mut version, &out).await.is_err() {
                    return;
                }
            }
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

/// 把一批事件按当前版本号连续发出;发送失败返回 `Err`。
///
/// # Params:
///   - `events`: 待发事件
///   - `id`: 目标订阅
///   - `version`: 该订阅的版本计数器(就地递增)
///   - `out`: 会话出口
async fn send_events(
    events: impl IntoIterator<Item = mineral_protocol::Event>,
    id: SubscriptionId,
    version: &mut Revision,
    out: &mpsc::Sender<SessionMessage>,
) -> Result<(), mpsc::error::SendError<SessionMessage>> {
    for event in events {
        *version = version.next();
        let message = SessionMessage::Update(UpdateEnvelope {
            subscription: id,
            version: *version,
            parts: 1,
            index: 0,
            payload: UpdatePayload::Event(Box::new(event)),
        });
        out.send(message).await?;
    }
    Ok(())
}
