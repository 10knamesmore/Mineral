//! daemon 共享曲库，负责目录读取、聚合与重放。

mod catalog;
mod collections;
mod favorites;
mod playlists;

pub(crate) use catalog::Library;
pub(crate) use favorites::{Backfill, FavoriteError};
pub(crate) use playlists::Error as PlaylistError;
