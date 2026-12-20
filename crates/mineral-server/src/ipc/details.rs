//! 专辑和艺人详情只合并在途读取。每个订阅独立交付，最后一个订阅退出时取消读取。

use std::pin::pin;
use std::sync::Arc;

use futures_util::TryStreamExt;
use mineral_channel_core::{Error, Result};
use mineral_model::{AlbumId, ArtistId, CollectionCategory, RefreshScope};
use mineral_protocol::{LibraryEvent, ReadIntent, ReadKind};
use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use tokio::sync::{Notify, oneshot, watch};
use tokio::task::AbortHandle;

use super::subscriptions::LibrarySubscription;
use crate::reads::SourceReads;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) enum Detail {
    Album(AlbumId),

    Artist(ArtistId),
}

#[derive(Default)]
pub(crate) struct Details {
    active: Mutex<FxHashMap<Detail, InFlight>>,
}

struct InFlight {
    updates: watch::Sender<Snapshots>,

    foreground: Arc<Notify>,

    task: AbortHandle,
}

/// 缓存和最终结果可能在订阅者下次运行前先后到达，两者按顺序交付。
#[derive(Clone, Default)]
struct Snapshots {
    preview: Option<Arc<LibraryEvent>>,

    result: Option<Arc<LibraryEvent>>,
}

impl Details {
    pub(super) async fn pump(
        self: Arc<Self>,
        reads: SourceReads,
        mut subscription: LibrarySubscription,
        detail: Detail,
    ) {
        let Some(request) = subscription.demands.recv().await else {
            return;
        };
        let (mut updates, foreground) = self.join(reads, &detail, request.intent);
        let mut preview_sent = false;
        loop {
            let snapshots = updates.borrow_and_update().clone();
            if !preview_sent && let Some(preview) = snapshots.preview {
                if subscription.send(preview.as_ref().clone()).await.is_err() {
                    return;
                }
                preview_sent = true;
            }
            if let Some(result) = snapshots.result {
                let _ = subscription.send(result.as_ref().clone()).await;
                return;
            }
            tokio::select! {
                changed = updates.changed() => {
                    if changed.is_err() {
                        // 另一条连接刷新了这张专辑，本连接也需要结束等待。
                        let _ = subscription.send(detail.failed()).await;
                        return;
                    }
                }
                request = subscription.demands.recv() => {
                    let Some(request) = request else {
                        return;
                    };
                    if request.intent == ReadIntent::Foreground {
                        foreground.notify_one();
                    }
                }
            }
        }
    }

    fn join(
        self: &Arc<Self>,
        reads: SourceReads,
        detail: &Detail,
        intent: ReadIntent,
    ) -> (watch::Receiver<Snapshots>, Arc<Notify>) {
        let mut active = self.active.lock();
        if let Some(read) = active.get(detail) {
            if intent == ReadIntent::Foreground {
                read.foreground.notify_one();
            }
            return (read.updates.subscribe(), Arc::clone(&read.foreground));
        }

        let (updates, receiver) = watch::channel(Snapshots::default());
        let foreground = Arc::new(Notify::new());
        if intent == ReadIntent::Foreground {
            foreground.notify_one();
        }
        let task = tokio::spawn(Arc::clone(self).read(
            reads,
            detail.clone(),
            updates.clone(),
            Arc::clone(&foreground),
        ));
        active.insert(
            detail.clone(),
            InFlight {
                updates,
                foreground: Arc::clone(&foreground),
                task: task.abort_handle(),
            },
        );
        (receiver, foreground)
    }

    async fn read(
        self: Arc<Self>,
        reads: SourceReads,
        detail: Detail,
        updates: watch::Sender<Snapshots>,
        foreground: Arc<Notify>,
    ) {
        let mut operation = pin!(detail.read(&reads, &updates, &foreground));
        loop {
            let result = tokio::select! {
                biased;
                () = updates.closed() => None,
                result = &mut operation => Some(result),
            };
            let mut active = self.active.lock();
            // 失效后同一 ID 可能已经有新的读取。
            if !active
                .get(&detail)
                .is_some_and(|read| read.updates.same_channel(&updates))
            {
                return;
            }
            // 最后一个订阅退出到取得锁之间，其他连接可能已经加入。
            if result.is_none() && updates.receiver_count() > 0 {
                continue;
            }
            active.remove(&detail);
            let Some(result) = result else {
                return;
            };
            let event = result.unwrap_or_else(|error| {
                mineral_log::warn!(target: "ipc", ?detail, error = mineral_log::chain(&error),
                    "detail read failed");
                detail.failed()
            });
            updates.send_modify(|snapshots| snapshots.result = Some(Arc::new(event)));
            return;
        }
    }

    pub(super) fn invalidate(&self, scope: &RefreshScope) {
        self.active.lock().retain(|detail, read| {
            let affected = match (detail, scope) {
                (Detail::Album(_), RefreshScope::Collections(CollectionCategory::Albums)) => true,
                (Detail::Album(id), RefreshScope::Album(target)) => id == target,
                _ => false,
            };
            if affected {
                read.task.abort();
            }
            !affected
        });
    }
}

impl Detail {
    async fn read(
        &self,
        reads: &SourceReads,
        updates: &watch::Sender<Snapshots>,
        foreground: &Notify,
    ) -> Result<LibraryEvent> {
        let (source, kind, target) = match self {
            Self::Album(id) => (id.namespace(), ReadKind::AlbumDetail, id.qualified()),
            Self::Artist(id) => (id.namespace(), ReadKind::ArtistDetail, id.qualified()),
        };
        let mut operation = pin!(self.fetch(reads, updates));
        {
            // 来源开始执行后保留已取得的名额。只有仍在排队的预取需要改排前台。
            let (started, running) = oneshot::channel();
            let mut prefetch = pin!(reads.run(
                source,
                kind,
                Some(target.clone()),
                ReadIntent::Prefetch,
                async {
                    let _ = started.send(());
                    operation.as_mut().await
                },
            ));
            tokio::select! {
                biased;
                _ = running => return prefetch.await,
                () = foreground.notified() => {}
                result = prefetch.as_mut() => return result,
            }
        }
        reads
            .run(
                source,
                kind,
                Some(target),
                ReadIntent::Foreground,
                operation,
            )
            .await
    }

    async fn fetch(
        &self,
        reads: &SourceReads,
        updates: &watch::Sender<Snapshots>,
    ) -> Result<LibraryEvent> {
        match self {
            Self::Album(id) => {
                let mut stream = reads.album_stream(id.clone());
                while let Some(snapshot) = stream.try_next().await? {
                    let fresh = snapshot.is_fresh();
                    let event = LibraryEvent::AlbumDetailFetched {
                        id: id.clone(),
                        fresh,
                        album: Box::new(snapshot.into_value()),
                    };
                    if fresh {
                        return Ok(event);
                    }
                    updates.send_modify(|snapshots| snapshots.preview = Some(Arc::new(event)));
                }
                Err(Error::InvalidData {
                    field: "album stream ended before fresh detail",
                })
            }
            Self::Artist(id) => {
                let channel = reads
                    .channel_for(id.namespace())
                    .ok_or(Error::NotSupported)?;
                let artist = channel.artist_detail(id).await?;
                Ok(LibraryEvent::ArtistDetailFetched {
                    id: id.clone(),
                    artist: Box::new(artist),
                })
            }
        }
    }

    fn failed(&self) -> LibraryEvent {
        match self {
            Self::Album(id) => LibraryEvent::AlbumDetailFailed { id: id.clone() },
            Self::Artist(id) => LibraryEvent::ArtistDetailFailed { id: id.clone() },
        }
    }
}
