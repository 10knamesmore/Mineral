//! 浮层 / modal 子模块。
//!
//! 统一的 [`Overlay`] 基础组件(chrome 自动提供居中 layout + 弹出动画)+ [`OverlayStack`]
//! 栈管理。居中浮层按可用区域的百分比计算尺寸，再应用最小和最大尺寸限制。
//!
//! [`Overlay`]: component::Overlay
//! [`OverlayStack`]: stack::OverlayStack

mod audio_settings;
mod component;
mod confirm;
mod disconnect;
mod download;
mod help;
mod menu;
mod placement;
mod queue;
mod stack;

pub(crate) use audio_settings::AudioSettingsOverlay;
pub(crate) use component::{
    Chrome, Overlay, OverlayAction, OverlayEnv, OverlayResponse, dock_full_rect, render_overlay,
};
pub(crate) use confirm::ConfirmOverlay;
pub(crate) use disconnect::DisconnectOverlay;
pub(crate) use download::{DownloadInput, DownloadOverlay};
pub(crate) use help::HelpOverlay;
pub(crate) use help::chip_text;
pub(crate) use menu::{ContainerRef, MenuAction, MenuItem, PopMenu};
pub(crate) use placement::Placement;
pub(crate) use queue::{QueueInput, QueueOverlay};
pub(crate) use stack::OverlayStack;

mod text_prompt;
pub(crate) use text_prompt::TextPrompt;
