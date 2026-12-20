//! 搜索保留来源游标，每次成功读取一批后记录该批的搜索统计。

use futures_util::TryStreamExt;
use futures_util::stream::{self, BoxStream};
use mineral_channel_core::{BatchStream, Error, MusicChannel, Result};
use mineral_model::{SearchKind, SourceKind};
use mineral_protocol::{LibraryEvent, ReadKind, SearchPayload};

use super::subscriptions::LibrarySubscription;
use crate::client::ClientHandle;

pub(super) async fn pump_search(
    client: ClientHandle,
    subscription: LibrarySubscription,
    source: SourceKind,
    kind: SearchKind,
    query: String,
) {
    let reads = client.reads();
    let channel = reads.channel_for(source).map(AsRef::as_ref);
    let pages = search_pages(channel, kind, &query);
    subscription
        .pump_pages(
            reads,
            source,
            ReadKind::Search,
            None,
            pages,
            |batch, result| match result {
                Ok((payload, complete)) => {
                    client.record_search_result(source, kind, &query, batch, &payload);
                    LibraryEvent::SearchResults {
                        source,
                        kind,
                        query: query.clone(),
                        batch,
                        payload,
                        complete,
                    }
                }
                Err(error) => {
                    mineral_log::warn!(target: "ipc", ?source, ?kind, query, batch,
                        error = mineral_log::chain(&error), "search batch failed");
                    LibraryEvent::SearchPageFailed {
                        source,
                        kind,
                        query: query.clone(),
                        batch,
                    }
                }
            },
        )
        .await;
}

type SearchPages<'a> = BoxStream<'a, Result<(SearchPayload, bool)>>;

fn search_pages<'a>(
    channel: Option<&'a dyn MusicChannel>,
    kind: SearchKind,
    query: &'a str,
) -> SearchPages<'a> {
    fn map<'a, T: Send + 'a>(
        pages: BatchStream<'a, T>,
        payload: fn(Vec<T>) -> SearchPayload,
    ) -> SearchPages<'a> {
        Box::pin(pages.map_ok(move |page| (payload(page.items), page.complete)))
    }

    match (channel, kind) {
        (Some(channel), SearchKind::Song) => map(channel.search_songs(query), SearchPayload::Songs),
        (Some(channel), SearchKind::Album) => {
            map(channel.search_albums(query), SearchPayload::Albums)
        }
        (Some(channel), SearchKind::Playlist) => {
            map(channel.search_playlists(query), SearchPayload::Playlists)
        }
        (Some(channel), SearchKind::Artist) => {
            map(channel.search_artists(query), SearchPayload::Artists)
        }
        (None, _) | (_, SearchKind::User) => {
            Box::pin(stream::repeat_with(|| Err(Error::NotSupported)))
        }
    }
}
