//! macOS stereo output with system spatialization.

mod renderer;
mod timeline;

pub use renderer::RendererError;
pub(super) use timeline::Stream;
