use std::mem::{offset_of, size_of_val};
use std::ptr::{NonNull, null, null_mut};

use objc2_core_audio_types::{
    AudioChannelBitmap, AudioChannelDescription, AudioChannelFlags, AudioChannelLayout,
    AudioStreamBasicDescription, kAudioChannelLabel_Unused, kAudioChannelLayoutTag_Stereo,
    kAudioFormatFlagsNativeFloatPacked, kAudioFormatLinearPCM,
};
use objc2_core_foundation::{CFRetained, Type};
use objc2_core_media::{
    CMAudioFormatDescription, CMAudioFormatDescriptionCreate,
    CMAudioSampleBufferCreateReadyWithPacketDescriptions, CMBlockBuffer, CMSampleBuffer, CMTime,
    kCMBlockBufferAssureMemoryNowFlag,
};

use super::RendererError;
use crate::{Error, Result};

pub(super) fn stereo_format(rate: i32) -> Result<CFRetained<CMAudioFormatDescription>> {
    let stream = AudioStreamBasicDescription {
        mSampleRate: f64::from(rate),
        mFormatID: kAudioFormatLinearPCM,
        mFormatFlags: kAudioFormatFlagsNativeFloatPacked,
        mBytesPerPacket: 8,
        mFramesPerPacket: 1,
        mBytesPerFrame: 8,
        mChannelsPerFrame: 2,
        mBitsPerChannel: 32,
        mReserved: 0,
    };
    let layout = AudioChannelLayout {
        mChannelLayoutTag: kAudioChannelLayoutTag_Stereo,
        mChannelBitmap: AudioChannelBitmap::empty(),
        mNumberChannelDescriptions: 0,
        mChannelDescriptions: [AudioChannelDescription {
            mChannelLabel: kAudioChannelLabel_Unused,
            mChannelFlags: AudioChannelFlags::empty(),
            mCoordinates: [0.0; 3],
        }],
    };
    let mut format = null();
    // SAFETY: 标准 Stereo 布局没有逐声道描述，传入变长数组前的有效字节。Core Media 复制两份结构。
    unsafe {
        let status = CMAudioFormatDescriptionCreate(
            None,
            NonNull::from(&stream),
            offset_of!(AudioChannelLayout, mChannelDescriptions),
            &layout,
            0,
            null(),
            None,
            NonNull::from(&mut format),
        );
        created("CMAudioFormatDescriptionCreate", status, format.cast_mut())
    }
}

pub(super) fn sample_buffer(
    format: &CMAudioFormatDescription,
    samples: &[f32],
    time: CMTime,
) -> Result<CFRetained<CMSampleBuffer>> {
    if samples.is_empty() || !samples.len().is_multiple_of(2) {
        return Err(RendererError::InvalidStereoBuffer(samples.len()).into());
    }
    let frames =
        isize::try_from(samples.len() / 2).map_err(|source| Error::BufferCapacity { source })?;
    let bytes = size_of_val(samples);
    let mut block = null_mut();
    // SAFETY: 由 Core Media 分配、释放整块内存；同步复制后不再引用调用者的切片。
    let data = unsafe {
        let status = CMBlockBuffer::create_with_memory_block(
            None,
            null_mut(),
            bytes,
            None,
            null(),
            0,
            bytes,
            kCMBlockBufferAssureMemoryNowFlag,
            NonNull::from(&mut block),
        );
        let data = created("CMBlockBufferCreateWithMemoryBlock", status, block)?;
        let status =
            CMBlockBuffer::replace_data_bytes(NonNull::from(samples).cast(), &data, 0, bytes);
        if status != 0 {
            return Err(RendererError::CoreMedia {
                operation: "CMBlockBufferReplaceDataBytes",
                status,
            }
            .into());
        }
        data
    };
    let mut buffer = null_mut();
    // SAFETY: 每个 PCM 包恰好一帧，大小固定，无需逐包描述。创建成功后 buffer 保留 data。
    unsafe {
        let status = CMAudioSampleBufferCreateReadyWithPacketDescriptions(
            None,
            &data,
            format,
            frames,
            time,
            null(),
            NonNull::from(&mut buffer),
        );
        created(
            "CMAudioSampleBufferCreateReadyWithPacketDescriptions",
            status,
            buffer,
        )
    }
}

/// # Safety
/// `status` 和 `ptr` 必须来自同一次 Core Media Create 调用，成功时转移其持有的引用。
unsafe fn created<T: Type>(
    operation: &'static str,
    status: i32,
    ptr: *mut T,
) -> Result<CFRetained<T>> {
    let ptr = NonNull::new(ptr)
        .filter(|_| status == 0)
        .ok_or(RendererError::CoreMedia { operation, status })?;
    Ok(unsafe { CFRetained::from_raw(ptr) })
}
