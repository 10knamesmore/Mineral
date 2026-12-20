//! 接入会话、验证握手并维护唯一 writer 与有界出口。
//!
//! 同一 client 的播放和队列操作按到达顺序执行；慢查询并发执行，以请求 id 配对。
//! writer 合并当前可用消息后发送，慢 client 只对自己的会话施加背压。

use std::sync::Arc;

use mineral_protocol::{
    CloseReason, MessageBatch, OperationResult, RejectReason, Request, ServerHello, SessionMessage,
    SessionRequest, SessionResult, SocketWire, Wire, WireSink, WireSource,
};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Notify, mpsc};

use super::connections::{ConnectionCounters, ConnectionLifetime};
use super::dispatch;
use super::subscriptions::Subscriptions;
use crate::client::ClientHandle;
use crate::config::ConfigHost;
use crate::download::DownloadManager;
use crate::pcm_relay::{PcmRelay, PcmSubscription};
use crate::player::PlayerCore;
use crate::publisher::DomainPublishers;

/// Connection failure after the listener accepts a client.
#[derive(Debug, thiserror::Error)]
enum ConnectionError {
    /// The session could not send its handshake response.
    #[error("IPC handshake send failed")]
    Handshake(#[from] mineral_protocol::WireError),
}

/// 每连接待发消息队列上限(有界出口)。
const OUTBOUND_CAPACITY: usize = 512;

/// daemon writer 单批最多合并的消息数。
const OUTBOUND_BATCH: usize = 64;

/// 每条连接只排 PCM 订阅令牌，样本不占用有序应答队列。
const PCM_READY_CAPACITY: usize = 8;

/// 会话处理所需的服务集合。
pub(crate) struct SessionServices {
    /// 连接 ID 分配与在线数量。
    pub(crate) connections: Arc<ConnectionCounters>,

    /// 领域发布器。
    pub(crate) publishers: DomainPublishers,

    pub(crate) downloads: DownloadManager,

    pub(crate) config: Arc<ConfigHost>,

    /// daemon 级关停通知。
    pub(crate) shutdown: Arc<Notify>,
}

/// Accept loop。返回 `Ok(())` 仅在 listener 被外部关闭时;否则一直循环。
pub(crate) async fn run(
    listener: UnixListener,
    player: &PlayerCore,
    services: Arc<SessionServices>,
) -> Result<(), crate::Error> {
    loop {
        let (stream, _addr) = listener.accept().await?;
        let mut connection = services.connections.connect(player, &services.config);
        let conn_id = connection.id;
        mineral_log::info!(target: "ipc", conn_id, "client connected");
        let services = Arc::clone(&services);
        tokio::spawn(async move {
            if let Err(e) = handle_connection(stream, &mut connection, &services).await {
                mineral_log::warn!(target: "ipc", conn_id, error = mineral_log::chain(&e), "connection ended with error");
            }
        });
    }
}

/// 一条连接的完整生命周期:握手 → 拆半 → 读循环 + 发布泵 → 收尾。
async fn handle_connection(
    stream: UnixStream,
    connection: &mut ConnectionLifetime,
    services: &SessionServices,
) -> Result<(), ConnectionError> {
    let mut wire = Box::new(SocketWire::from_stream(stream));
    let Some(info) = handshake(&mut *wire, &connection.client).await? else {
        return Ok(());
    };
    connection.identity = Some(info);
    let (sink, source) = wire.split();
    let (out_tx, out_rx) = mpsc::channel(OUTBOUND_CAPACITY);
    let (pcm_tx, pcm_rx) = mpsc::channel(PCM_READY_CAPACITY);
    let writer = tokio::spawn(writer_loop(
        sink,
        out_rx,
        services.publishers.pcm().clone(),
        pcm_rx,
    ));
    read_loop(source, &connection.client, services, &out_tx, &pcm_tx).await;
    drop(out_tx);
    // writer 在全部发送端放掉后自行排空退出;不无限等待(慢 client 的写可能阻塞)。
    writer.abort();
    Ok(())
}

/// 握手守门:期待首帧 [`SessionMessage::Hello`],版本不匹配回拒绝。
///
/// # Return:
///   `Some(client 身份)` = 握手通过;`None` = 连接就此关闭。
async fn handshake(
    wire: &mut dyn Wire,
    client: &ClientHandle,
) -> Result<Option<mineral_protocol::ClientInfo>, ConnectionError> {
    let batch = match wire.recv().await {
        Ok(Some(batch)) => batch,
        Ok(None) => return Ok(None),
        Err(error) => {
            mineral_log::warn!(target: "ipc", error = mineral_log::chain(&error), "握手读失败");
            return Ok(None);
        }
    };
    let info = batch.messages.into_iter().find_map(|message| {
        if let SessionMessage::Hello(info) = message {
            Some(info)
        } else {
            None
        }
    });
    let Some(info) = info else {
        mineral_log::warn!(target: "ipc", "首帧不是 Hello,断开");
        return Ok(None);
    };
    if !info.version_matches() {
        mineral_log::warn!(
            target: "ipc",
            client_version = %info.version,
            "client 版本不匹配,拒绝连接"
        );
        client.record_connection_reject(mineral_stats::RejectReason::VersionMismatch);
        let _ = wire
            .send(MessageBatch {
                messages: vec![
                    SessionMessage::Welcome(ServerHello::reject(RejectReason::VersionMismatch)),
                    SessionMessage::Goodbye(CloseReason::Protocol {
                        detail: "版本不匹配".to_owned(),
                    }),
                ],
            })
            .await;
        return Ok(None);
    }
    wire.send(MessageBatch::one(SessionMessage::Welcome(
        ServerHello::accept(),
    )))
    .await?;
    mineral_log::debug!(target: "ipc", client = %info.name, "handshake accepted");
    Ok(Some(info))
}

/// 前一批写完才取 PCM，慢连接恢复后直接读取中继的最新窗口。
async fn writer_loop(
    mut sink: Box<dyn WireSink>,
    mut rx: mpsc::Receiver<SessionMessage>,
    pcm: PcmRelay,
    mut ready: mpsc::Receiver<PcmSubscription>,
) {
    let mut buf = Vec::with_capacity(OUTBOUND_BATCH);
    loop {
        tokio::select! {
            count = rx.recv_many(&mut buf, OUTBOUND_BATCH) => {
                if count == 0 {
                    break;
                }
            }
            Some(token) = ready.recv() => {
                let Some(update) = pcm.take(token) else { continue };
                buf.push(SessionMessage::Update(update));
            }
        }
        let batch = MessageBatch {
            messages: std::mem::take(&mut buf),
        };
        if let Err(error) = sink.send(batch).await {
            mineral_log::warn!(target: "ipc", error = mineral_log::chain(&error), "会话写失败,writer 退出");
            break;
        }
    }
    let _ = sink.close().await;
}

/// 读循环:按到达次序处理请求 / 订阅管理,直到 client 关闭。
async fn read_loop(
    mut source: Box<dyn WireSource>,
    client: &ClientHandle,
    services: &SessionServices,
    out: &mpsc::Sender<SessionMessage>,
    pcm_ready: &mpsc::Sender<PcmSubscription>,
) {
    let mut subscriptions = Subscriptions::default();
    loop {
        let batch = match source.recv().await {
            Ok(Some(batch)) => batch,
            Ok(None) => break,
            Err(error) => {
                mineral_log::warn!(target: "ipc", error = mineral_log::chain(&error), "会话读失败");
                break;
            }
        };
        for message in batch.messages {
            match message {
                SessionMessage::Requests(requests) => {
                    for request in requests {
                        handle_request(request, client, out, services, &mut subscriptions).await;
                    }
                }
                SessionMessage::Subscribe(request) => {
                    subscriptions.subscribe(&request, client, services, out, pcm_ready);
                }
                SessionMessage::Unsubscribe(id) => {
                    subscriptions.unsubscribe(id, services.publishers.pcm());
                }
                SessionMessage::Resync(id) => subscriptions.resync(id),
                SessionMessage::Advance(request) => subscriptions.advance(request),
                SessionMessage::Close(_reason) => {
                    subscriptions.shutdown(services.publishers.pcm());
                    return;
                }
                other => {
                    mineral_log::warn!(target: "ipc", message = ?other, "忽略意外会话消息");
                }
            }
        }
    }
    subscriptions.shutdown(services.publishers.pcm());
}

/// 处理一条请求:有序同步内联;队列编辑内联 await;慢操作并发。
async fn handle_request(
    request: SessionRequest,
    client: &ClientHandle,
    out: &mpsc::Sender<SessionMessage>,
    services: &SessionServices,
    subscriptions: &mut Subscriptions,
) {
    let id = request.id;
    if let Some(slow) = dispatch::async_request(&request.request) {
        let client = client.clone();
        let out = out.clone();
        tokio::spawn(async move {
            let result = dispatch::execute_async(&client, slow).await;
            let _ = out
                .send(SessionMessage::Results(vec![SessionResult { id, result }]))
                .await;
        });
        return;
    }
    let result = match request.request {
        Request::Download(target) => {
            services.downloads.submit(target);
            OperationResult::Accepted
        }
        Request::StopDownload(id) => {
            dispatch::execute_stop_download(&services.downloads, &id).await
        }
        Request::SetAudioOutput(target) => match client.set_audio_output(target).await {
            Ok(()) => mineral_protocol::OperationResult::Applied,
            Err(error) => dispatch::failure(&error, dispatch::audio_failure_kind(&error)),
        },
        Request::Playlist { op } => match client.playlist_operation(op).await {
            Ok(Some(id)) => dispatch::query(mineral_protocol::Response::PlaylistSaved { id }),
            Ok(None) => mineral_protocol::OperationResult::Applied,
            Err(error) => dispatch::failure(&error, error.kind()),
        },
        Request::QueueEdit { op } => dispatch::execute_queue_edit(client, op).await,
        other => {
            if let Request::RefreshCollections(scope) = &other {
                subscriptions.invalidate(scope).await;
            }
            let is_shutdown = matches!(other, Request::Shutdown);
            let invalidates_collections = matches!(other, Request::RefreshCollections(_));
            let result = dispatch::execute_sync(client, other);
            if invalidates_collections {
                subscriptions.flush_task_events().await;
            }
            if is_shutdown {
                // ack 先入队、再唤醒关停:给 writer 把应答写出去的机会。
                let _ = out
                    .send(SessionMessage::Results(vec![SessionResult {
                        id,
                        result: result.clone(),
                    }]))
                    .await;
                services.shutdown.notify_one();
                return;
            }
            result
        }
    };
    let _ = out
        .send(SessionMessage::Results(vec![SessionResult { id, result }]))
        .await;
}
