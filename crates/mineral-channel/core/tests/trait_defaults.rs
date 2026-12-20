//! `MusicChannel` 可选方法默认实现的契约测试。
//!
//! `artist_albums` 未被实现方覆盖时返回 [`Error::NotSupported`]，作为 caps 声明之外的
//! 运行时防线。

use async_trait::async_trait;
use futures_util::StreamExt;
use mineral_channel_core::{ChannelCaps, Error, MusicChannel};
use mineral_model::CachePolicy;
use mineral_model::{ArtistId, Lyrics, Song, SongId, SourceKind};

/// 只实现必需方法的最小桩 channel,所有可选能力全部走 trait 默认实现。
struct BareChannel;

#[async_trait]
impl MusicChannel for BareChannel {
    fn source(&self) -> SourceKind {
        SourceKind::LOCAL
    }

    fn caps(&self) -> ChannelCaps {
        ChannelCaps::builder()
            .searchable(Vec::new())
            .artist_sections(mineral_channel_core::ArtistSections::new(vec![
                mineral_channel_core::ArtistSectionKind::TopSongs,
                mineral_channel_core::ArtistSectionKind::Albums,
            ]))
            .build()
    }

    async fn songs_detail(
        &self,
        _ids: &[SongId],
        _cache: CachePolicy,
    ) -> mineral_channel_core::Result<Vec<Song>> {
        Err(Error::NotSupported)
    }

    async fn lyrics(&self, _id: &SongId) -> mineral_channel_core::Result<Lyrics> {
        Err(Error::NotSupported)
    }
}

#[tokio::test]
async fn artist_albums_defaults_to_not_supported() -> color_eyre::Result<()> {
    let chan = BareChannel;
    let artist = ArtistId::new(SourceKind::LOCAL, "ar-1");
    assert!(matches!(
        chan.artist_albums(&artist).next().await,
        Some(Err(Error::NotSupported))
    ));
    Ok(())
}
