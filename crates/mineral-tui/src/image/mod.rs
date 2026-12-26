//! 图片管线：异步抓取与解码、低清 preview、取色、终端图片编码与缓存、歌单拼贴、
//! Kitty shared memory 与统一渲染。终端能力和协议实现封装在本模块内，消费方只面向
//! [`ImageEngine`]、[`ImageContent`] 与 [`ImageRenderPhase`]。

pub(crate) mod collage;
pub(crate) mod colors;
mod decode;
mod edge;
mod encode;
pub(crate) mod fetch;
mod geometry;
mod glow;
pub(crate) mod graphics;
mod halfblock;

mod cache;
mod fingerprint;
mod hub;
mod key;
mod kitty;
mod motion;
mod prepared_image;
mod presentation;
mod render;
pub(crate) use presentation::{CoverSlot, ImageNeeds, ReadyImages};
mod resize;
mod thumbnail;

pub(crate) use fingerprint::CoverFingerprint;
pub(crate) use geometry::square_cells;
pub(crate) use glow::GlowFade;
pub use hub::ImageEngine;
pub(crate) use kitty::KittyImageRegistry;
pub(crate) use render::{BlendStyle, ImageContent, ImageRenderPhase};

pub(crate) use thumbnail::InlineImage;
