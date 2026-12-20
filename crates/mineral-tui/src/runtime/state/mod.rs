//! 应用全局状态、页面状态与数据镜像。

mod application_state;
mod browse;
mod cover;
mod library;
mod library_event;
mod library_projection;
mod lifecycle;
mod list_expansion;
mod lyric;
mod nav;
mod overlay_reveal;
mod playlist_tracks;
mod queue;
mod search;
mod track_filter;
pub(crate) use track_filter::{FilteredTracks, TrackFilterCache};
mod view_context;
mod view_switch;

pub(crate) use crate::app::channel_search::{
    ArtistAlbumListing, ArtistAlbums, ArtistSection, DetailFetch, DetailFrame, DetailStack,
    EntityRef, PromptSegment, SearchFocus, SearchPage, SearchSession, search_whitelist,
};
pub use application_state::AppState;
pub(crate) use application_state::spectrum_params;
pub use browse::BrowsePage;
pub(crate) use browse::{BrowseModel, LibraryQueueProjection};
pub(crate) use cover::{AppliedCoverPalette, CoverPresentation, CoverTransition};
pub(crate) use library::AlbumDetail;
pub use library::LibraryData;
pub(crate) use library_projection::LibraryUpdate;
pub(crate) use list_expansion::{FilteredListFrame, ListExpansion, ListExpansionState};
pub use lyric::LyricExtra;
pub use overlay_reveal::OverlayReveal;
pub use playlist_tracks::CollectionTracks;
pub use search::SearchState;
pub use view_context::{PageKind, View};

pub(crate) use view_switch::ViewSwitch;

mod models;
mod refresh;
mod resources;
