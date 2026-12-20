//! Lua 查询和下载准备各自读到完整的新鲜歌单。浏览订阅的刷新和取消不打断这些读取。

use mineral_channel_core::finish_playlist;
use mineral_model::{CachePolicy, Playlist, PlaylistId, SourceKind};
use mineral_protocol::{ReadIntent, ReadKind};

use crate::reads::SourceReads;

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("no channel for source {0:?}")]
    MissingChannel(SourceKind),

    #[error(transparent)]
    Channel(#[from] mineral_channel_core::Error),
}

impl SourceReads {
    /// 保留来源的条目顺序和重复项；读取中断时不返回局部结果。
    pub(crate) async fn complete_playlist(&self, id: &PlaylistId) -> Result<Playlist, Error> {
        let source = self
            .channel_for(id.namespace())
            .ok_or_else(|| Error::MissingChannel(id.namespace()))?;
        let detail = self
            .run(
                id.namespace(),
                ReadKind::PlaylistDetail,
                Some(id.qualified()),
                ReadIntent::Foreground,
                finish_playlist(source.playlist_detail(id, CachePolicy::UseCache)),
            )
            .await?;
        Ok(detail.playlist)
    }
}
