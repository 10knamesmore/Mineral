//! 音频段(音量 / 后端 / 播放音质 / 引擎内参)。
//!
//! [`BackendKind`] 与音频层的后端模式语义对齐,但保持 config 与音频 crate 解耦——
//! daemon 启动时在 [`resolve_audio_mode`](crate::config::resolve_audio_mode) 做映射,本枚举不依赖音频 crate。

use std::num::{NonZeroU32, NonZeroU64};

use mineral_config_macros::config_section;
use mineral_model::BitRate;
use serde::Deserialize;

use super::envelope::EnvelopeConfig;

/// 音频配置
#[config_section]
pub struct AudioConfig {
    /// 启动音量 0-100，每次启动重置
    volume: u8,

    /// 音频后端(auto / null / cpal / macOS avfoundation)，MINERAL_AUDIO_NULL 优先
    backend: BackendKind,

    /// 在线播放音质
    playback_quality: BitRate,

    /// 音频引擎轮询间隔，毫秒，至少 1
    #[lua_type("integer")]
    engine_tick_ms: NonZeroU64,

    /// 每首曲目的输出 PCM 缓冲时长，毫秒
    #[lua_type("integer")]
    pcm_buffer_ms: NonZeroU32,

    /// 起播预取字节数
    prefetch_bytes: u64,

    /// 采样缓冲点数，须 ≥ 2 × spectrum.fft_size
    tap_capacity: usize,

    /// 响度包络计算
    envelope: EnvelopeConfig,
}

/// 音频后端
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum BackendKind {
    /// 自动选择后端
    Auto,

    /// 无声输出
    Null,

    /// 强制 CPAL 后端
    Cpal,

    /// 强制 AVFoundation 后端（仅 macOS）
    #[cfg(target_os = "macos")]
    AvFoundation,
}

impl BackendKind {
    /// 本枚举的 LuaCATS alias 片段(按平台列出可用值)。
    #[cfg(target_os = "macos")]
    pub(crate) const LUA_ALIAS: &'static str =
        "---音频后端\n---@alias mineral.BackendKind \"auto\"|\"null\"|\"cpal\"|\"avfoundation\"";

    /// 本枚举的 LuaCATS alias 片段(按平台列出可用值)。
    #[cfg(not(target_os = "macos"))]
    pub(crate) const LUA_ALIAS: &'static str =
        "---音频后端\n---@alias mineral.BackendKind \"auto\"|\"null\"|\"cpal\"";
}
