//! Device discovery and stream replacement over shared prepared PCM.

#[cfg(target_os = "macos")]
mod avfoundation;
mod devices;
mod manager;
mod stream;
mod watchdog;

#[cfg(target_os = "macos")]
pub use avfoundation::RendererError;
pub(super) use manager::Output;
