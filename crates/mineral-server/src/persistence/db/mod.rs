//! 结构态存储。

pub(crate) mod schema;

mod album_cache;
mod durations;
mod envelope;
mod library_lists;
mod namespace;
pub(crate) mod rows;
mod session;
mod song_kv;
mod song_meta;
pub(crate) mod time;

pub use namespace::NamespaceStore;
pub use session::{SessionSnapshot, SessionStore};

mod user_playlists;
