//! Spectrum 频谱面板(模块组织)。

mod render;
mod state;

pub use render::draw;
pub(crate) use state::SpectrumPreparation;
pub use state::SpectrumState;
