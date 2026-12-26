//! 来源只分配读取名额。调用方持有实际请求、结果和分页进度，等下一页时不占名额。

use std::future::Future;
use std::sync::Arc;
use std::time::Instant;

use mineral_channel_core::{Error, MusicChannel, Result};
use mineral_model::SourceKind;
use mineral_protocol::{ReadActivity, ReadIntent, ReadKind};
use mineral_runtime::Spawner;
use mineral_stats::{Actor, BehaviorEvent, FetchKind, FetchOutcome, FetchTrigger, StatsEvent};
use rustc_hash::FxHashMap;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};

use super::collection::DetailCache;
use crate::StatsRecorder;
use crate::persistence::ServerStore;

#[derive(Clone)]
pub(crate) struct SourceReads {
    pub(super) inner: Arc<Inner>,
}

pub(super) struct Inner {
    spawner: Spawner,

    channels: Vec<Arc<dyn MusicChannel>>,

    limits: FxHashMap<SourceKind, Slots>,

    pub(super) cache: DetailCache,

    pub(super) persist: ServerStore,

    activity: watch::Sender<ReadActivity>,

    stats: StatsRecorder,
}

impl SourceReads {
    pub(crate) fn new(
        spawner: Spawner,
        channels: Vec<Arc<dyn MusicChannel>>,
        workers_per_source: usize,
        persist: ServerStore,
        stats: StatsRecorder,
    ) -> Self {
        let limits = channels
            .iter()
            .map(|channel| (channel.source(), Slots::new(&spawner, workers_per_source)))
            .collect();
        Self {
            inner: Arc::new(Inner {
                spawner,
                channels,
                limits,
                cache: DetailCache::default(),
                persist,
                activity: watch::Sender::new(ReadActivity::default()),
                stats,
            }),
        }
    }

    pub(crate) fn spawner(&self) -> &Spawner {
        &self.inner.spawner
    }

    pub(crate) fn channels(&self) -> &[Arc<dyn MusicChannel>] {
        &self.inner.channels
    }

    pub(crate) fn channel_for(&self, source: SourceKind) -> Option<&Arc<dyn MusicChannel>> {
        self.channels()
            .iter()
            .find(|channel| channel.source() == source)
    }

    pub(crate) fn activity(&self) -> watch::Receiver<ReadActivity> {
        self.inner.activity.subscribe()
    }

    /// 取消等待或执行中的读取都会结束计数。调用方只须取消自己的 future。
    pub(crate) async fn run<T>(
        &self,
        source: SourceKind,
        kind: ReadKind,
        target: Option<String>,
        intent: ReadIntent,
        operation: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        self.run_with_promotion(source, kind, target, intent, None, operation)
            .await
    }

    /// 提级仅改变排队顺序。已开始的读取继续执行，只记录一次耗时和结果。
    pub(crate) async fn run_with_promotion<T>(
        &self,
        source: SourceKind,
        kind: ReadKind,
        target: Option<String>,
        intent: ReadIntent,
        foreground: Option<&Notify>,
        operation: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let slots = self.inner.limits.get(&source).ok_or(Error::NotSupported)?;
        let mut read = ActiveRead {
            owner: &self.inner,
            kind,
            source,
            target,
            intent,
            start: Instant::now(),
            permit: None,
            outcome: FetchOutcome::Cancelled,
        };
        self.inner.activity.send_modify(|counts| {
            counts.queued += 1;
            *counts.by_kind.entry(kind).or_default() += 1;
        });
        read.permit = Some(match foreground {
            Some(signal) if intent == ReadIntent::Prefetch => tokio::select! {
                biased;
                () = signal.notified() => {
                    read.intent = ReadIntent::Foreground;
                    slots.acquire(read.intent).await?
                }
                permit = slots.acquire(intent) => permit?,
            },
            _ => slots.acquire(intent).await?,
        });
        self.inner.activity.send_modify(|counts| {
            counts.queued -= 1;
            counts.running += 1;
        });
        let result = operation.await;
        read.outcome = match &result {
            Ok(_) => FetchOutcome::Ok,
            Err(Error::Cancelled) => FetchOutcome::Cancelled,
            Err(_) => FetchOutcome::Failed,
        };
        result
    }
}

type Waiter = oneshot::Sender<OwnedSemaphorePermit>;

struct Slots {
    foreground: mpsc::UnboundedSender<Waiter>,

    prefetch: mpsc::UnboundedSender<Waiter>,
}

impl Slots {
    fn new(spawner: &Spawner, limit: usize) -> Self {
        let (foreground, mut users) = mpsc::unbounded_channel::<Waiter>();
        let (prefetch, mut previews) = mpsc::unbounded_channel::<Waiter>();
        let permits = Arc::new(Semaphore::new(limit));
        spawner.spawn("server.reads.slots", async move {
            // 先等名额，再挑请求。等待名额时到达的前台请求可以排到预取之前。
            while let Ok(permit) = permits.clone().acquire_owned().await {
                let Some(waiter) = (tokio::select! {
                    biased;
                    waiter = users.recv() => waiter,
                    waiter = previews.recv() => waiter,
                }) else {
                    break;
                };
                let _ = waiter.send(permit);
            }
        });
        Self {
            foreground,
            prefetch,
        }
    }

    async fn acquire(&self, intent: ReadIntent) -> Result<OwnedSemaphorePermit> {
        let (tx, rx) = oneshot::channel();
        let queue = match intent {
            ReadIntent::Foreground => &self.foreground,
            ReadIntent::Prefetch => &self.prefetch,
        };
        queue.send(tx).map_err(|_closed| Error::Cancelled)?;
        rx.await.map_err(|_closed| Error::Cancelled)
    }
}

struct ActiveRead<'a> {
    owner: &'a Inner,

    source: SourceKind,

    kind: ReadKind,

    target: Option<String>,

    intent: ReadIntent,

    start: Instant,

    permit: Option<OwnedSemaphorePermit>,

    outcome: FetchOutcome,
}

impl Drop for ActiveRead<'_> {
    fn drop(&mut self) {
        self.owner.activity.send_modify(|counts| {
            if self.permit.is_some() {
                counts.running -= 1;
            } else {
                counts.queued -= 1;
            }
            if let Some(count) = counts.by_kind.get_mut(&self.kind) {
                *count -= 1;
                if *count == 0 {
                    counts.by_kind.remove(&self.kind);
                }
            }
        });
        let (actor, trigger) = match self.intent {
            ReadIntent::Foreground => (Actor::User, FetchTrigger::User),
            ReadIntent::Prefetch => (Actor::System, FetchTrigger::System),
        };
        let fetch_kind = match self.kind {
            ReadKind::MyAlbums => FetchKind::MyAlbums,
            ReadKind::MyPlaylists => FetchKind::MyPlaylists,
            ReadKind::PlaylistDetail => FetchKind::PlaylistDetail,
            ReadKind::Lyrics => FetchKind::Lyrics,
            ReadKind::Search => FetchKind::Search,
            ReadKind::ArtistDetail => FetchKind::ArtistDetail,
            ReadKind::ArtistAlbums => FetchKind::ArtistAlbums,
            ReadKind::AlbumDetail => FetchKind::AlbumDetail,
        };
        self.owner.stats.event(StatsEvent::Behavior {
            actor,
            event: BehaviorEvent::Fetch {
                fetch_kind,
                source: self.source,
                target_ref: self.target.take(),
                trigger,
                outcome: self.outcome,
                latency_ms: i64::try_from(self.start.elapsed().as_millis()).unwrap_or(i64::MAX),
            },
        });
    }
}
