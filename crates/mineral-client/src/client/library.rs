//! 曲库读取、喜欢状态操作与本地播放统计查询。

use mineral_model::{AlbumId, ArtistId, RefreshScope, Song, SongId};
use mineral_protocol::{
    FailureKind, OperationResult, ReadIntent, Request, Response, SongStatsWire, SubscriptionTopic,
};

use super::Client;
use crate::operation::{Outcome, Pending, SubmitError, decode_applied, decode_query};

impl Client {
    /// 刷新成功后调用 [`Self::invalidate_collection_reads`] 清理旧详情。
    /// 目录由 daemon 发布新快照；单项详情按需重新读取。
    pub fn refresh_collections(&self, scope: RefreshScope) -> Result<Pending<()>, SubmitError> {
        self.submit(Request::RefreshCollections(scope), decode_applied)
    }

    /// 通过 [`crate::state::Mirror::drain_events`] 交付专辑详情，可能先收到缓存。
    /// 相同读取可提升到前台；收到新鲜结果或失败后自动退订。
    pub fn request_album(&self, id: AlbumId, intent: ReadIntent) -> Result<(), SubmitError> {
        self.session
            .handle
            .request_detail(SubscriptionTopic::Album(id), intent)
    }

    /// 复用同一艺人的详情读取。成功或失败后自动退订，结果从事件流取走。
    pub fn request_artist(&self, id: ArtistId, intent: ReadIntent) -> Result<(), SubmitError> {
        self.session
            .handle
            .request_detail(SubscriptionTopic::Artist(id), intent)
    }

    /// 切换喜欢状态。
    ///
    /// # Params:
    ///   - `song`: 目标歌曲
    ///
    /// # Errors
    /// 本地未提交。
    pub fn toggle_love(&self, song: Song) -> Result<Pending<bool>, SubmitError> {
        self.submit(
            mineral_protocol::Request::ToggleLove(Box::new(song)),
            |result, request_name| match result {
                OperationResult::Query(response) => match *response {
                    mineral_protocol::Response::LoveToggled(loved) => Outcome::Applied(loved),
                    other => Outcome::Failed {
                        kind: FailureKind::Internal,
                        detail: format!("{request_name} 收到意外应答 {other:?}"),
                    },
                },
                OperationResult::Failed(failure) => Outcome::Failed {
                    kind: failure.kind,
                    detail: failure.detail,
                },
                _ => Outcome::Failed {
                    kind: FailureKind::Internal,
                    detail: format!("{request_name} 缺少结果载荷"),
                },
            },
        )
    }

    /// 查询本地播放统计。成功结果中的 `None` 表示没有可用统计，零次播放保留为 `Some`。
    pub fn request_song_stats(
        &self,
        id: SongId,
    ) -> Result<Pending<Option<SongStatsWire>>, SubmitError> {
        self.submit(Request::QuerySongStats(id), |result, name| {
            decode_query(result, name, |response| match response {
                Response::SongStats(stats) => Some(stats),
                _ => None,
            })
        })
    }
}
