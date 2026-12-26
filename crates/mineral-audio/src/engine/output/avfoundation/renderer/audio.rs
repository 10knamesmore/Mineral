//! 引擎线程串行控制 AVFoundation。时间戳与播放位置均以输出采样率下的帧数表示。

use objc2::available;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_av_foundation::{
    AVAudioSpatializationFormats, AVQueuedSampleBufferRendering,
    AVQueuedSampleBufferRenderingStatus, AVSampleBufferAudioRenderer,
    AVSampleBufferRenderSynchronizer,
};
use objc2_core_foundation::CFRetained;
use objc2_core_media::{CMAudioFormatDescription, CMTime, CMTimeRoundingMethod};
use objc2_foundation::NSString;
use thiserror::Error;

use super::notifications::{Notifications, Restart};
use super::pcm;
use crate::Result;

/// Errors creating or feeding a macOS audio renderer.
#[derive(Debug, Error)]
pub enum RendererError {
    #[error("audio spatialization requires macOS 12 or later")]
    UnsupportedSystem,

    #[error("invalid Core Media sample rate: {0} Hz")]
    InvalidSampleRate(u32),

    #[error("expected complete stereo frames, received {0} samples")]
    InvalidStereoBuffer(usize),

    #[error("{operation} failed with OSStatus {status}")]
    CoreMedia {
        operation: &'static str,

        status: i32,
    },

    #[error("AVFoundation audio rendering failed: {domain} ({code}): {message}")]
    Failed {
        domain: String,

        code: isize,

        message: String,
    },

    #[error("AVFoundation audio rendering failed without an NSError")]
    FailedWithoutError,
}

pub struct Renderer {
    notifications: Notifications,

    synchronizer: Retained<AVSampleBufferRenderSynchronizer>,

    audio: Retained<AVSampleBufferAudioRenderer>,

    format: CFRetained<CMAudioFormatDescription>,

    rate: i32,
}

impl Renderer {
    pub(crate) fn new(rate: u32, uid: Option<&str>) -> Result<Self> {
        if !available!(macos = 12.0) {
            return Err(RendererError::UnsupportedSystem.into());
        }
        let rate = i32::try_from(rate)
            .ok()
            .filter(|&rate| rate > 0)
            .ok_or(RendererError::InvalidSampleRate(rate))?;
        let format = pcm::stereo_format(rate)?;
        // SAFETY: 先在停止状态选择设备，再把全新的 renderer 交给唯一的 synchronizer。
        let (audio, synchronizer) = unsafe {
            let audio = AVSampleBufferAudioRenderer::new();
            if let Some(uid) = uid {
                audio.setAudioOutputDeviceUniqueID(Some(&NSString::from_str(uid)));
            }
            audio.setAllowedAudioSpatializationFormats(AVAudioSpatializationFormats::MonoAndStereo);
            let synchronizer = AVSampleBufferRenderSynchronizer::new();
            // The bounded track buffer can be shorter than the system preroll,
            // especially when seeking into the last few frames of a track.
            synchronizer.setDelaysRateChangeUntilHasSufficientMediaData(false);
            synchronizer.addRenderer(ProtocolObject::from_ref(&*audio));
            (audio, synchronizer)
        };
        Ok(Self {
            notifications: Notifications::new(&audio, rate),
            synchronizer,
            audio,
            format,
            rate,
        })
    }

    pub(crate) fn enqueue(&self, samples: &[f32], start_frame: i64) -> Result<()> {
        let time = unsafe { CMTime::new(start_frame, self.rate) };
        let buffer = pcm::sample_buffer(&self.format, samples, time)?;
        // SAFETY: buffer 持有完整 PCM 数据，入队后由 AVFoundation 保留。
        unsafe { self.audio.enqueueSampleBuffer(&buffer) };
        Ok(())
    }

    pub(crate) fn ready(&self) -> bool {
        unsafe { self.audio.isReadyForMoreMediaData() }
    }

    pub(crate) fn position(&self) -> i64 {
        let time = unsafe { self.synchronizer.currentTime() };
        frame(time, self.rate)
    }

    pub(crate) fn play(&self, from_frame: i64) {
        // SAFETY: setRate:time: 只接受非负时间。
        unsafe {
            self.synchronizer
                .setRate_time(1.0, CMTime::new(from_frame.max(0), self.rate))
        };
    }

    pub(crate) fn pause(&self) {
        unsafe { self.synchronizer.setRate(0.0) };
    }

    pub(crate) fn flush(&self) {
        unsafe { self.audio.flush() };
        // 调用者清空后从第 0 帧重新提交，预缓冲期间也让时钟停在新的起点。
        unsafe {
            self.synchronizer
                .setRate_time(0.0, CMTime::new(0, self.rate))
        };
        self.notifications.take();
    }

    pub(crate) fn set_volume(&self, gain: f32) {
        if unsafe { self.audio.volume() } != gain {
            unsafe { self.audio.setVolume(gain) };
        }
    }

    /// 消费本轮通知。返回起点时，由调用者暂停、清空队列并从该帧重新提交。
    pub(crate) fn check(&self) -> Result<Option<i64>> {
        if unsafe { self.audio.status() } == AVQueuedSampleBufferRenderingStatus::Failed {
            let error = unsafe { self.audio.error() }.ok_or(RendererError::FailedWithoutError)?;
            return Err(RendererError::Failed {
                domain: error.domain().to_string(),
                code: error.code(),
                message: error.localizedDescription().to_string(),
            }
            .into());
        }
        Ok(self.notifications.take().map(|restart| match restart {
            Restart::Current => self.position(),
            Restart::From(frame) => frame,
        }))
    }
}

pub(super) fn frame(time: CMTime, rate: i32) -> i64 {
    unsafe { time.convert_scale(rate, CMTimeRoundingMethod::RoundTowardZero) }.value
}
