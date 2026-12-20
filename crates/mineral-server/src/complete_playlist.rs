//! Lua 查询和下载准备各自读到完整的新鲜歌单。浏览订阅的刷新和取消不打断这些读取。

use std::sync::Arc;

use mineral_channel_core::{MusicChannel, finish_playlist};
use mineral_model::{CachePolicy, Playlist, PlaylistId, SourceKind};

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("no channel for source {0:?}")]
    MissingChannel(SourceKind),

    #[error(transparent)]
    Channel(#[from] mineral_channel_core::Error),
}

#[derive(Clone)]
pub(crate) struct CompletePlaylists {
    sources: Arc<[Arc<dyn MusicChannel>]>,
}

impl CompletePlaylists {
    pub(crate) fn new(sources: &[Arc<dyn MusicChannel>]) -> Self {
        Self {
            sources: Arc::from(sources),
        }
    }

    /// 保留来源的条目顺序和重复项；读取中断时不返回局部结果。
    pub(crate) async fn read(&self, id: &PlaylistId) -> Result<Playlist, Error> {
        let source = self
            .sources
            .iter()
            .find(|source| source.source() == id.namespace())
            .ok_or_else(|| Error::MissingChannel(id.namespace()))?;
        let detail = finish_playlist(source.playlist_detail(id, CachePolicy::UseCache)).await?;
        Ok(detail.playlist)
    }
}
