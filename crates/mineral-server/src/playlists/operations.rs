//! 自建歌单的队列取值、管理资格与操作回执。

use mineral_channel_mineral::favorites_playlist_id;
use mineral_model::{PlaylistId, Song, SourceKind};
use mineral_protocol::{FailureKind, PlaylistOp};
use mineral_stats::{
    Actor, BehaviorEvent, OpOutcome, PlaylistError, PlaylistOpKind, PlaylistRef, StatsEvent,
};

use crate::library::Library;
use crate::persistence::Error as StoreError;

/// 歌单请求的业务失败。
#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    /// 名称为空或包含控制字符。
    #[error("playlist name must contain visible text and no control characters")]
    InvalidName,

    /// 没有可保存的队列曲目。
    #[error("queue is empty")]
    EmptyQueue,

    /// 来源或内置身份不允许管理。
    #[error("playlist {0} cannot be managed")]
    Protected(PlaylistId),

    /// 持久读写失败。
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl Error {
    /// 将领域失败映射为客户端可消费的类别。
    pub(crate) fn kind(&self) -> FailureKind {
        match self {
            Self::InvalidName | Self::EmptyQueue => FailureKind::Invalid,
            Self::Protected(_) | Self::Store(StoreError::Disabled) => FailureKind::Unavailable,
            Self::Store(StoreError::PlaylistNotFound { .. }) => FailureKind::NotFound,
            Self::Store(_) => FailureKind::Internal,
        }
    }
}

impl Library {
    /// 仅保存队列时在首次等待前取一次快照。写入成功后异步重拉 Mineral 目录。
    pub(crate) async fn playlist_operation(
        &self,
        op: PlaylistOp,
        queue: impl FnOnce() -> Vec<Song>,
    ) -> Result<Option<PlaylistId>, Error> {
        let persist = &self.inner.persist;
        let (kind, reference, count, result) = match op {
            PlaylistOp::SaveQueue { name } => {
                let checked = checked_name(&name)?;
                let songs = queue();
                if songs.is_empty() {
                    return Err(Error::EmptyQueue);
                }
                let result = persist.create_user_playlist(checked, &songs).await;
                let reference = match &result {
                    Ok(id) => PlaylistRef::Existing(id.clone()),
                    Err(_) => PlaylistRef::Creating {
                        source: SourceKind::MINERAL,
                        name,
                    },
                };
                (
                    PlaylistOpKind::Create,
                    reference,
                    songs.len(),
                    result.map(Some),
                )
            }
            PlaylistOp::Rename { id, name } => {
                check_managed(&id)?;
                let result = persist
                    .rename_user_playlist(&id, checked_name(&name)?)
                    .await;
                (
                    PlaylistOpKind::Rename,
                    PlaylistRef::Existing(id),
                    0,
                    result.map(|()| None),
                )
            }
            PlaylistOp::Delete { id } => {
                check_managed(&id)?;
                let result = persist.delete_user_playlist(&id).await;
                (
                    PlaylistOpKind::Delete,
                    PlaylistRef::Existing(id),
                    0,
                    result.map(|()| None),
                )
            }
        };
        mineral_log::info!(target: "playlists", operation = ?kind, playlist = ?reference, songs = count, success = result.is_ok(), "playlist operation finished");
        self.inner.stats.event(StatsEvent::Behavior {
            actor: Actor::User,
            event: BehaviorEvent::PlaylistOp {
                op: kind,
                playlist_ref: reference,
                song: None,
                song_count: i64::try_from(count).unwrap_or(i64::MAX),
                outcome: if result.is_ok() {
                    OpOutcome::Ok
                } else {
                    OpOutcome::Failed
                },
                error_kind: result.as_ref().err().map(|_| PlaylistError::Other),
            },
        });
        let id = result?;
        self.reload_mineral_playlists();
        Ok(id)
    }
}

/// 接受非空的单行名称，忽略首尾空白。
fn checked_name(name: &str) -> Result<&str, Error> {
    let name = name.trim();
    if name.is_empty() || name.chars().any(char::is_control) {
        return Err(Error::InvalidName);
    }
    Ok(name)
}

/// 内置歌单和其他来源都不能经本地管理操作修改。
fn check_managed(id: &PlaylistId) -> Result<(), Error> {
    if id.namespace() != SourceKind::MINERAL || *id == favorites_playlist_id() {
        return Err(Error::Protected(id.clone()));
    }
    Ok(())
}
