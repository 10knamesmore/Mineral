//! 真实 socket 上的详情提交、队列背压与恢复。

use std::time::Duration;

use color_eyre::eyre::eyre;
use mineral_client::Client;
use mineral_client::connection::ClientConfig;
use mineral_client::operation::SubmitError;
use mineral_common::revision::Revision;
use mineral_model::{Album, AlbumId, SourceKind};
use mineral_protocol::{
    Event, LibraryEvent, MessageBatch, ReadIntent, ServerHello, SessionMessage, SocketWire,
    Subscription, SubscriptionDemand, SubscriptionId, SubscriptionTopic, UpdateEnvelope,
    UpdatePayload, Wire,
};
use mineral_runtime::Spawner;
use tokio::net::UnixStream;
use tokio::time::timeout;

use super::{Backend, ClientBackend};

async fn receive(wire: &mut SocketWire) -> color_eyre::Result<Vec<SessionMessage>> {
    Ok(timeout(Duration::from_secs(5), wire.recv())
        .await??
        .ok_or_else(|| eyre!("client disconnected"))?
        .messages)
}

fn update(subscription: SubscriptionId, version: Revision, event: Event) -> SessionMessage {
    SessionMessage::Update(UpdateEnvelope {
        subscription,
        version,
        parts: 1,
        index: 0,
        payload: UpdatePayload::Event(Box::new(event)),
    })
}

/// 单个待发位置可以建立并推进详情；前台升级未提交时，容量恢复后能复用原订阅重试。
#[tokio::test]
async fn album_read_recovers_after_socket_backpressure() -> color_eyre::Result<()> {
    let (client_socket, server_socket) = UnixStream::pair()?;
    let spawner = Spawner::current();
    let client = spawner.spawn("tui.test.album_read", async move {
        Client::from_wire(
            Box::new(SocketWire::from_stream(client_socket)),
            "album-read",
            ClientConfig {
                outbound_capacity: 1,
                event_capacity: 1,
                ..ClientConfig::default()
            },
        )
        .await
    });
    let mut wire = SocketWire::from_stream(server_socket);
    receive(&mut wire).await?;
    wire.send(MessageBatch::one(SessionMessage::Welcome(
        ServerHello::accept(),
    )))
    .await?;
    let backend = ClientBackend::new(client.await??, spawner);
    let notices = backend.subscribe(SubscriptionTopic::Events(Subscription::Toast))?;
    receive(&mut wire).await?;

    let id = AlbumId::new(SourceKind::NETEASE, "album");
    backend.request_album(id.clone(), ReadIntent::Prefetch)?;
    backend.request_album(id.clone(), ReadIntent::Prefetch)?;
    assert_eq!(
        backend.request_album(id.clone(), ReadIntent::Foreground),
        Err(SubmitError::QueueFull)
    );
    let first = receive(&mut wire).await?;
    let [
        SessionMessage::Subscribe(request),
        SessionMessage::Advance(initial),
    ] = first.as_slice()
    else {
        return Err(eyre!("missing initial album read"));
    };
    assert_eq!(request.topic, SubscriptionTopic::Album(id.clone()));
    assert_eq!(initial.subscription, request.id);
    assert_eq!(initial.demand, SubscriptionDemand::Complete);
    assert_eq!(initial.intent, ReadIntent::Prefetch);
    backend.request_album(id.clone(), ReadIntent::Foreground)?;
    backend.request_album(id.clone(), ReadIntent::Foreground)?;
    let upgrade = receive(&mut wire).await?;
    let [SessionMessage::Advance(advance)] = upgrade.as_slice() else {
        return Err(eyre!("expected a single foreground upgrade"));
    };
    assert_eq!(advance.subscription, request.id);
    assert_eq!(advance.intent, ReadIntent::Foreground);

    let cached = Event::Library(Box::new(LibraryEvent::AlbumDetailFetched {
        id: id.clone(),
        fresh: false,
        album: Box::new(
            Album::builder()
                .id(id.clone())
                .name("cached".to_owned())
                .build(),
        ),
    }));
    let failed = Event::Library(Box::new(LibraryEvent::AlbumDetailFailed { id: id.clone() }));
    let first = Revision::default().next();
    let notice = Event::DismissToast { id: "hint".into() };
    wire.send(MessageBatch {
        messages: vec![
            update(request.id, first, cached.clone()),
            update(notices, first, notice.clone()),
            update(request.id, first.next(), failed.clone()),
            update(notices, first.next(), notice.clone()),
        ],
    })
    .await?;
    let release = receive(&mut wire).await?;
    assert!(matches!(
        release.as_slice(),
        [SessionMessage::Unsubscribe(released)] if *released == request.id
    ));
    assert_eq!(backend.drain_events(), vec![cached, failed, notice]);
    assert_eq!(backend.events_dropped(), 1);
    backend.request_album(id, ReadIntent::Foreground)?;
    let retry = receive(&mut wire).await?;
    assert!(matches!(
        retry.as_slice(),
        [SessionMessage::Subscribe(retry), SessionMessage::Advance(_)] if retry.id != request.id
    ));
    Ok(())
}
