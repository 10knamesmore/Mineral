//! 搜索页按来源保存会话。输入选择当前结果和详情，回包按原请求更新保留的会话。

mod artist_albums;
mod detail;
mod effects;
mod page;
mod panels;
mod prompt;
mod results;
pub(crate) mod search_whitelist;
mod session;
mod updates;

#[cfg(test)]
mod artist_albums_tests;
#[cfg(test)]
mod pagination_tests;

pub(crate) use artist_albums::{ArtistAlbumListing, ArtistAlbums};
pub(crate) use detail::{
    ArtistSection, DetailFetch, DetailFrame, DetailRows, DetailStack, EntityRef, TrackList,
};
pub(super) use effects::{SearchCtx, SearchEffect};
pub(crate) use page::{PromptSegment, SearchFocus, SearchPage};
pub(super) use results::KindResults;
pub(crate) use session::SearchSession;
