//! Kitty graphics protocol 的 shared memory、命令、探测、成品与 placement。

mod command;
mod image;
mod lifetime;
mod pixels;
mod placement;
mod probe;
pub(crate) mod shared_memory;

pub(super) use image::CoverRaster;
pub(crate) use image::KittyImage;
pub(crate) use lifetime::{KittyImageEvent, KittyImageHandle, KittyImageRegistry};
pub(crate) use probe::probe_shared_memory;

pub(super) use placement::render_inline as paint_inline;
