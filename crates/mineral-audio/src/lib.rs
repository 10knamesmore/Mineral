//! 进程内音频引擎:消费已打开媒体并负责 decode、输出、gapless 与 PCM tap。
//!
//! 引擎线程管理播放状态与输出流；独立工作线程解码并准备有界 PCM。mpsc 将操作
//! 转给 worker。daemon 通过 [`AudioHandle::snapshot`] 读取播放状态；每次写入经
//! [`AudioHandle::snapshot_changes`] 发信号,订阅方据此即时推送,不必定频轮询。

mod command;
mod decoder;
mod engine;
mod envelope;
mod error;
mod handle;
mod tap;

pub use decoder::DecoderError;
#[cfg(target_os = "macos")]
pub use engine::RendererError;
pub use error::Error;
/// Result of an audio engine operation.
pub type Result<T> = std::result::Result<T, Error>;
pub use envelope::{
    ENVELOPE_VERSION, EnvelopeParams, HighpassParams, ShelfParams, envelope_from_file,
    envelope_from_samples,
};
pub use handle::{AudioHandle, AudioMode, EngineParams, SpectrumTap};
