//! 歌单订阅持有独立的累计前缀。缓存仅供预览，Next 等到新鲜前缀才暂停。

use futures_util::StreamExt;
use mineral_channel_core::Error;
use mineral_model::PlaylistId;
use mineral_protocol::{LibraryEvent, ReadKind, SubscriptionDemand};

use super::subscriptions::LibrarySubscription;
use crate::reads::SourceReads;

pub(super) async fn pump_playlist(
    reads: SourceReads,
    mut subscription: LibrarySubscription,
    id: PlaylistId,
) {
    let mut stream = reads.playlist_stream(id.clone());
    while let Some(request) = subscription.demands.recv().await {
        loop {
            let result = reads
                .run(
                    id.namespace(),
                    ReadKind::PlaylistDetail,
                    Some(id.qualified()),
                    request.intent,
                    async {
                        stream.next().await.ok_or(Error::InvalidData {
                            field: "playlist stream ended before complete",
                        })?
                    },
                )
                .await;
            let snapshot = match result {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    mineral_log::warn!(target: "ipc", playlist = %id,
                        error = mineral_log::chain(&error), "playlist stream failed before completion");
                    let _ = subscription
                        .send(LibraryEvent::PlaylistDetailFailed { id })
                        .await;
                    return;
                }
            };
            let fresh = snapshot.is_fresh();
            let detail = snapshot.into_value();
            let complete = fresh && detail.complete;
            let event = LibraryEvent::PlaylistDetailFetched {
                id: id.clone(),
                fresh,
                detail: Box::new(detail),
            };
            if subscription.send(event).await.is_err() || complete {
                return;
            }
            if fresh && request.demand == SubscriptionDemand::Next {
                break;
            }
        }
    }
}
