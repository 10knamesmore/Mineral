//! 请求分派：同一连接按到达顺序等待播放和队列操作，慢查询并发执行。
//!
//! 跨连接的播放操作由播放器按接收顺序执行。脚本变换和歌单写入只阻塞发起连接。

use mineral_protocol::{
    DownloadId, FailureKind, OperationFailure, OperationResult, Request, Response,
};
use tokio::sync::oneshot::error::RecvError;

use crate::client::ClientHandle;
use crate::download::{DownloadManager, StopError};
use crate::player::PlayerCommand;

/// 需要并发执行的慢请求(自带业务语义)。
pub(crate) enum AsyncRequest {
    /// Output enumeration may call the system audio service.
    AudioOutputs,

    /// 读 per-song 持久值。
    StoreGet {
        /// 目标歌。
        song: mineral_model::SongId,

        /// 开放键。
        key: String,
    },

    /// 写 per-song 持久值。
    StoreSet {
        /// 目标歌。
        song: mineral_model::SongId,

        /// 开放键。
        key: String,

        /// 标量值。
        value: mineral_protocol::StoreValue,
    },

    /// 喜欢切换。
    ToggleLove(Box<mineral_model::Song>),

    /// 本地播放统计查询。
    QuerySongStats(mineral_model::SongId),
}

/// 把请求归入并发慢路径;返回 `None` 表示走有序路径。
///
/// # Params:
///   - `request`: 业务请求
pub(crate) fn async_request(request: &Request) -> Option<AsyncRequest> {
    match request {
        Request::AudioOutputs => Some(AsyncRequest::AudioOutputs),
        Request::StoreGet { song, key } => Some(AsyncRequest::StoreGet {
            song: song.clone(),
            key: key.clone(),
        }),
        Request::StoreSet { song, key, value } => Some(AsyncRequest::StoreSet {
            song: song.clone(),
            key: key.clone(),
            value: value.clone(),
        }),
        Request::ToggleLove(song) => Some(AsyncRequest::ToggleLove(song.clone())),
        Request::QuerySongStats(id) => Some(AsyncRequest::QuerySongStats(id.clone())),
        _ => None,
    }
}

/// 等待播放器执行完毕后才返回 `Applied`。队列校验和编辑结果保留各自的协议类型。
pub(super) async fn execute_ordered(
    client: &ClientHandle,
    request: Request,
) -> Result<OperationResult, RecvError> {
    match request {
        Request::Pause => client.control(PlayerCommand::Pause).await?,
        Request::Resume => client.control(PlayerCommand::Resume).await?,
        Request::Stop => client.control(PlayerCommand::Stop).await?,
        Request::Seek(ms) => client.control(PlayerCommand::SeekTo(ms)).await?,
        Request::SetVolume(pct) => client.control(PlayerCommand::SetVolume(pct)).await?,
        Request::PlaySong(song) => client.control(PlayerCommand::Play(song)).await?,
        Request::PlayQueue {
            songs,
            target,
            context,
        } => {
            let result = client.play_queue(songs, target, context).await?;
            return Ok(query(Response::PlayQueue(result)));
        }
        Request::QueueInsertNext { songs, context } => {
            client.queue_insert_next(songs, context).await?;
        }
        Request::QueueAppend { songs, context } => client.queue_append(songs, context).await?,
        Request::QueueEdit { op } => {
            let outcome = client.queue_edit_async(op).await?;
            return Ok(query(Response::QueueEdited(outcome)));
        }
        Request::Playlist { op } => match client.playlist_operation(op).await? {
            Ok(Some(id)) => return Ok(query(Response::PlaylistSaved { id })),
            Ok(None) => {}
            Err(error) => return Ok(failure(&error, error.kind())),
        },
        Request::CyclePlayMode => client.control(PlayerCommand::CycleMode).await?,
        Request::SetPlayMode(mode) => client.control(PlayerCommand::SetMode(mode)).await?,
        Request::PrevOrRestart => client.control(PlayerCommand::Previous).await?,
        Request::NextSong => client.control(PlayerCommand::Next).await?,
        other => return Ok(execute_sync(client, other)),
    }
    Ok(OperationResult::Applied)
}

/// 无需等待播放器回执的同步请求。
pub(crate) fn execute_sync(client: &ClientHandle, request: Request) -> OperationResult {
    match request {
        Request::RefreshCollections(scope) => {
            client.refresh_collections(&scope);
            OperationResult::Applied
        }
        Request::ChannelCaps => query(Response::ChannelCaps(client.channel_caps())),
        Request::ServiceInfo => query(Response::ServiceInfo(client.service_info())),
        Request::DaemonInfo => query(Response::DaemonInfo {
            pid: std::process::id(),
        }),
        Request::TerminalState {
            rows,
            cols,
            fullscreen,
            focused,
        } => {
            client.report_terminal_state(rows, cols, fullscreen, focused);
            OperationResult::Applied
        }
        Request::Shutdown => {
            mineral_log::info!(target: "ipc", "shutdown requested via IPC");
            OperationResult::Applied
        }
        other => {
            mineral_log::error!(target: "ipc", request = ?other, "request reached wrong dispatch lane");
            OperationResult::Failed(OperationFailure {
                kind: FailureKind::Internal,
                detail: "操作失败".to_owned(),
            })
        }
    }
}

/// 在有序请求路径等待 Stop 受理，保持它与后续下载操作的顺序。
pub(crate) async fn execute_stop_download(
    downloads: &DownloadManager,
    id: &DownloadId,
) -> OperationResult {
    match downloads.stop(id).await {
        Ok(()) => OperationResult::Applied,
        Err(error) => {
            let kind = match error {
                StopError::NotFound => FailureKind::NotFound,
                StopError::Unavailable(_) => FailureKind::Unavailable,
            };
            failure(&error, kind)
        }
    }
}

/// 执行一条并发慢请求。
///
/// # Params:
///   - `client`: 业务句柄
///   - `request`: 慢请求
pub(crate) async fn execute_async(client: &ClientHandle, request: AsyncRequest) -> OperationResult {
    match request {
        AsyncRequest::AudioOutputs => match client.audio_outputs().await {
            Ok(devices) => query(Response::AudioOutputs(devices)),
            Err(error) => failure(&error, audio_failure_kind(&error)),
        },
        AsyncRequest::StoreGet { song, key } => match client.store_get_async(&song, &key).await {
            Ok(value) => query(Response::StoreValue(value)),
            Err(error) => failure(&error, store_failure_kind(&error)),
        },
        AsyncRequest::StoreSet { song, key, value } => {
            match client.store_set_async(&song, &key, &value).await {
                Ok(()) => OperationResult::Applied,
                Err(error) => failure(&error, store_failure_kind(&error)),
            }
        }
        AsyncRequest::ToggleLove(song) => match client.toggle_love_async(&song).await {
            Ok(loved) => query(Response::LoveToggled(loved)),
            Err(error) => failure(&error, FailureKind::Internal),
        },
        AsyncRequest::QuerySongStats(id) => match client.query_song_stats_async(&id).await {
            Ok(stats) => query(Response::SongStats(stats)),
            Err(error) => failure(&error, FailureKind::Internal),
        },
    }
}

/// 业务失败 → 结构化结果。完整错误链只记日志,wire 仅携带安全类别。
///
/// # Params:
///   - `error`: 操作的原始错误
///   - `kind`: 从操作或错误变体决定的稳定分类
pub(crate) fn failure(
    error: &(dyn std::error::Error + 'static),
    kind: FailureKind,
) -> OperationResult {
    mineral_log::warn!(target: "ipc", error = mineral_log::chain(error), failure_kind = ?kind, "RPC request failed");
    OperationResult::Failed(OperationFailure {
        kind,
        detail: match kind {
            FailureKind::Invalid => "请求参数不合法",
            FailureKind::NotFound => "目标不存在",
            FailureKind::Unavailable => "服务暂不可用",
            FailureKind::Conflict => "当前状态不允许该操作",
            FailureKind::Internal => "操作失败",
        }
        .to_owned(),
    })
}

/// Classifies persistent KV validation separately from storage failures.
fn store_failure_kind(error: &crate::persistence::Error) -> FailureKind {
    match error {
        crate::persistence::Error::ReservedKey { .. }
        | crate::persistence::Error::NamespaceMismatch { .. } => FailureKind::Invalid,
        _ => FailureKind::Internal,
    }
}

/// Classifies audio device validation separately from output availability.
pub(crate) fn audio_failure_kind(error: &mineral_audio::Error) -> FailureKind {
    match error {
        mineral_audio::Error::InvalidDeviceId { .. } => FailureKind::Invalid,
        mineral_audio::Error::DeviceUnavailable { .. } => FailureKind::NotFound,
        mineral_audio::Error::OutputUnavailable
        | mineral_audio::Error::OutputDisabled
        | mineral_audio::Error::NoDefaultDevice => FailureKind::Unavailable,
        _ => FailureKind::Internal,
    }
}

/// 查询类应答包装。
///
/// # Params:
///   - `response`: 查询载荷
pub(crate) fn query(response: Response) -> OperationResult {
    OperationResult::Query(Box::new(response))
}
