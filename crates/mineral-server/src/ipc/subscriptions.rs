//! 每条连接独立登记订阅，按订阅 ID 推进和交付曲库读取。

use std::sync::Arc;

use futures_util::{Stream, StreamExt};
use mineral_channel_core::{Error, Result as ChannelResult};
use mineral_common::revision::Revision;
use mineral_model::{RefreshScope, SourceKind};
use mineral_protocol::{
    AdvanceSubscription, Event, LibraryEvent, ReadKind, SessionMessage, SubscribeRequest,
    SubscriptionDemand, SubscriptionId, SubscriptionTopic, UpdateEnvelope, UpdatePayload,
};
use rustc_hash::FxHashMap;
use tokio::sync::mpsc::error::SendError;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;

use super::artist_albums::pump_artist_albums;
use super::details::{Detail, Details};
use super::playlist::pump_playlist;
use super::search::pump_search;
use super::session::SessionServices;
use super::updates::{
    pump_downloads_detail, pump_downloads_summary, pump_events, pump_playback, pump_player,
    pump_reads,
};
use crate::client::ClientHandle;
use crate::pcm_relay::{PcmRelay, PcmSubscription};
use crate::reads::SourceReads;

struct Pump {
    topic: SubscriptionTopic,

    handle: JoinHandle<()>,

    resync: Arc<Notify>,

    advance: Option<mpsc::UnboundedSender<AdvanceSubscription>>,
}

pub(super) struct Subscriptions {
    pumps: FxHashMap<SubscriptionId, Pump>,

    /// PCM 由 writer 按需取样，无需转发任务。
    pcm: FxHashMap<SubscriptionId, PcmSubscription>,

    details: Arc<Details>,
}

impl Subscriptions {
    pub(super) fn new(details: Arc<Details>) -> Self {
        Self {
            pumps: FxHashMap::default(),
            pcm: FxHashMap::default(),
            details,
        }
    }

    pub(super) fn subscribe(
        &mut self,
        request: &SubscribeRequest,
        client: &ClientHandle,
        services: &SessionServices,
        out: &mpsc::Sender<SessionMessage>,
        pcm_ready: &mpsc::Sender<PcmSubscription>,
    ) {
        if self.pumps.contains_key(&request.id) || self.pcm.contains_key(&request.id) {
            mineral_log::warn!(
                target: "ipc",
                subscription = request.id.value(),
                "重复订阅 id,忽略"
            );
            return;
        }
        let resync = Arc::new(Notify::new());
        let mut advance = None;
        let mut library = || {
            let (tx, demands) = mpsc::unbounded_channel();
            advance = Some(tx);
            LibrarySubscription {
                id: request.id,
                version: Revision::default(),
                demands,
                out: out.clone(),
            }
        };
        let spawner = client.spawner();
        let handle = match &request.topic {
            SubscriptionTopic::Album(id) => spawner.spawn(
                "server.ipc.album",
                Arc::clone(&self.details).pump(
                    client.reads().clone(),
                    library(),
                    Detail::Album(id.clone()),
                ),
            ),
            SubscriptionTopic::Artist(id) => spawner.spawn(
                "server.ipc.artist",
                Arc::clone(&self.details).pump(
                    client.reads().clone(),
                    library(),
                    Detail::Artist(id.clone()),
                ),
            ),
            SubscriptionTopic::ArtistAlbums(id) => spawner.spawn(
                "server.ipc.artist_albums",
                pump_artist_albums(client.reads().clone(), library(), id.clone()),
            ),
            SubscriptionTopic::Search {
                source,
                kind,
                query,
            } => spawner.spawn(
                "server.ipc.search",
                pump_search(client.clone(), library(), *source, *kind, query.clone()),
            ),
            SubscriptionTopic::Playlist(id) => spawner.spawn(
                "server.ipc.playlist",
                pump_playlist(client.reads().clone(), library(), id.clone()),
            ),
            SubscriptionTopic::Player => spawner.spawn(
                "server.ipc.player",
                pump_player(
                    client.clone(),
                    request.id,
                    request.known_player.unwrap_or_default(),
                    Arc::clone(&resync),
                    out.clone(),
                ),
            ),
            SubscriptionTopic::Playback => spawner.spawn(
                "server.ipc.playback",
                pump_playback(services.publishers.playback(), request.id, out.clone()),
            ),
            SubscriptionTopic::Reads => spawner.spawn(
                "server.ipc.reads",
                pump_reads(services.publishers.reads(), request.id, out.clone()),
            ),
            SubscriptionTopic::DownloadsSummary => spawner.spawn(
                "server.ipc.downloads_summary",
                pump_downloads_summary(
                    services.publishers.downloads_summary(),
                    request.id,
                    out.clone(),
                ),
            ),
            SubscriptionTopic::DownloadsDetail => spawner.spawn(
                "server.ipc.downloads_detail",
                pump_downloads_detail(
                    services.downloads.snapshots(),
                    request.id,
                    Arc::clone(&resync),
                    out.clone(),
                ),
            ),
            SubscriptionTopic::Pcm => {
                let token = services
                    .publishers
                    .pcm()
                    .subscribe(request.id, pcm_ready.clone());
                self.pcm.insert(request.id, token);
                return;
            }
            SubscriptionTopic::Events(category) => spawner.spawn(
                "server.ipc.events",
                pump_events(
                    services.publishers.events(),
                    *category,
                    request.id,
                    client.clone(),
                    out.clone(),
                ),
            ),
        };
        self.pumps.insert(
            request.id,
            Pump {
                topic: request.topic.clone(),
                handle,
                resync,
                advance,
            },
        );
    }

    pub(super) fn unsubscribe(&mut self, id: SubscriptionId, pcm: &PcmRelay) {
        if let Some(token) = self.pcm.remove(&id) {
            pcm.unsubscribe(token);
        } else if let Some(pump) = self.pumps.remove(&id) {
            pump.handle.abort();
        }
    }

    pub(super) fn resync(&self, id: SubscriptionId) {
        if let Some(pump) = self.pumps.get(&id) {
            pump.resync.notify_one();
        }
    }

    pub(super) fn advance(&self, request: AdvanceSubscription) {
        if let Some(sender) = self
            .pumps
            .get(&request.subscription)
            .and_then(|pump| pump.advance.as_ref())
        {
            let _ = sender.send(request);
        }
    }

    /// 等待本连接的旧读取退出，避免旧结果在刷新回执之后进入出口。
    pub(super) async fn invalidate(&mut self, scope: &RefreshScope) {
        for (_, pump) in self
            .pumps
            .extract_if(|_, pump| pump.topic.affected_by(scope))
        {
            pump.handle.abort();
            let _ = pump.handle.await;
        }
        self.details.invalidate(scope);
    }

    pub(super) fn shutdown(&mut self, pcm: &PcmRelay) {
        for (_id, pump) in self.pumps.drain() {
            pump.handle.abort();
        }
        for (_id, token) in self.pcm.drain() {
            pcm.unsubscribe(token);
        }
    }
}

/// 业务批次序号只在成功后递增，订阅版本则覆盖每一次交付（包括失败）。
pub(super) struct LibrarySubscription {
    id: SubscriptionId,

    version: Revision,

    pub(super) demands: mpsc::UnboundedReceiver<AdvanceSubscription>,

    out: mpsc::Sender<SessionMessage>,
}

impl LibrarySubscription {
    pub(super) async fn send(
        &mut self,
        event: LibraryEvent,
    ) -> Result<(), SendError<SessionMessage>> {
        self.version = self.version.next();
        self.out
            .send(SessionMessage::Update(UpdateEnvelope {
                subscription: self.id,
                version: self.version,
                parts: 1,
                index: 0,
                payload: UpdatePayload::Event(Box::new(Event::Library(Box::new(event)))),
            }))
            .await
    }

    pub(super) async fn pump_pages<T>(
        mut self,
        reads: &SourceReads,
        source: SourceKind,
        kind: ReadKind,
        target: Option<String>,
        mut pages: impl Stream<Item = ChannelResult<(T, bool)>> + Unpin,
        event: impl Fn(u64, ChannelResult<(T, bool)>) -> LibraryEvent,
    ) {
        let mut batch = 0;
        while let Some(request) = self.demands.recv().await {
            loop {
                let result = reads
                    .run(source, kind, target.clone(), request.intent, async {
                        pages.next().await.ok_or(Error::InvalidData {
                            field: "page stream ended before complete",
                        })?
                    })
                    .await;
                let complete = result.as_ref().ok().map(|(_, complete)| *complete);
                if self.send(event(batch, result)).await.is_err() {
                    return;
                }
                match complete {
                    Some(true) => return,
                    Some(false) => batch += 1,
                    None => break,
                }
                if request.demand == SubscriptionDemand::Next {
                    break;
                }
            }
        }
    }
}
