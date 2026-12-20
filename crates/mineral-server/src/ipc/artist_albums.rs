//! 艺人专辑按来源返回的批次追加，专辑曲目留给详情订阅。

use futures_util::TryStreamExt;
use futures_util::stream;
use mineral_channel_core::Error;
use mineral_model::ArtistId;
use mineral_protocol::{LibraryEvent, ReadKind};

use super::subscriptions::LibrarySubscription;
use crate::reads::SourceReads;

pub(super) async fn pump_artist_albums(
    reads: SourceReads,
    subscription: LibrarySubscription,
    id: ArtistId,
) {
    let source = id.namespace();
    let pages = match reads.channel_for(source) {
        Some(channel) => channel.artist_albums(&id),
        None => Box::pin(stream::repeat_with(|| Err(Error::NotSupported))),
    };
    subscription
        .pump_pages(
            &reads,
            source,
            ReadKind::ArtistAlbums,
            Some(id.qualified()),
            pages.map_ok(|page| (page.items, page.complete)),
            |batch, result| match result {
                Ok((albums, complete)) => LibraryEvent::ArtistAlbumsFetched {
                    id: id.clone(),
                    batch,
                    albums,
                    complete,
                },
                Err(error) => {
                    mineral_log::warn!(target: "ipc", artist = %id, batch,
                        error = mineral_log::chain(&error), "artist albums batch failed");
                    LibraryEvent::ArtistAlbumsPageFailed {
                        id: id.clone(),
                        batch,
                    }
                }
            },
        )
        .await;
}
