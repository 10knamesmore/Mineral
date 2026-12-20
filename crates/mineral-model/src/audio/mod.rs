//! 播放快照、缓冲进度和输出设备描述。

mod bps;
mod output;
mod snapshot;

pub use bps::Bps;
pub use output::{AudioOutput, OutputDevice, OutputTarget};
pub use snapshot::{AudioBackend, AudioSnapshot};
