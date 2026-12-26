use std::ptr::NonNull;
use std::sync::Arc;

use block2::RcBlock;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_av_foundation::{
    AVSampleBufferAudioRenderer, AVSampleBufferAudioRendererFlushTimeKey,
    AVSampleBufferAudioRendererWasFlushedAutomaticallyNotification, NSValueAVFoundationExtensions,
};
use objc2_foundation::{
    NSNotification, NSNotificationCenter, NSObjectProtocol, NSValue, ns_string,
};
use parking_lot::Mutex;

use super::audio::frame;

pub(super) enum Restart {
    Current,

    From(i64),
}

pub(super) struct Notifications {
    observers: [Retained<ProtocolObject<dyn NSObjectProtocol>>; 2],

    pending: Arc<Mutex<Option<Restart>>>,
}

impl Notifications {
    pub(super) fn new(audio: &AVSampleBufferAudioRenderer, rate: i32) -> Self {
        let pending = Arc::new(Mutex::new(None));
        let received = Arc::clone(&pending);
        // 通知可在任意线程到达。只传回被清空的第一帧，所有播放操作留在引擎线程。
        let on_change = RcBlock::new(move |notification: NonNull<NSNotification>| {
            let start = autoreleasepool(|_| {
                // SAFETY: 通知在 block 调用期间有效，FlushTimeKey 的值由 AVFoundation 封装为 CMTime。
                let info = unsafe { notification.as_ref() }.userInfo()?;
                let value =
                    info.objectForKey(unsafe { AVSampleBufferAudioRendererFlushTimeKey })?;
                let time = unsafe { value.downcast_ref::<NSValue>()?.CMTimeValue() };
                (time.timescale > 0).then(|| frame(time, rate))
            });
            let mut pending = received.lock();
            match (&*pending, start) {
                (Some(Restart::From(previous)), Some(next)) => {
                    *pending = Some(Restart::From(next.min(*previous)));
                }
                (_, Some(next)) => *pending = Some(Restart::From(next)),
                (None, None) => *pending = Some(Restart::Current),
                _ => {}
            }
        });
        let center = NSNotificationCenter::defaultCenter();
        // SAFETY: 仅订阅该 renderer 的两种通知。中心复制 block；捕获的共享状态可跨线程使用。
        let observers = unsafe {
            [
                AVSampleBufferAudioRendererWasFlushedAutomaticallyNotification,
                // 避免强链接 macOS 12 新增的全局符号，让旧系统也能加载播放器并选择其他后端。
                ns_string!("AVSampleBufferAudioRendererOutputConfigurationDidChangeNotification"),
            ]
            .map(|name| {
                center.addObserverForName_object_queue_usingBlock(
                    Some(name),
                    Some(audio),
                    None,
                    &on_change,
                )
            })
        };
        Self { observers, pending }
    }

    pub(super) fn take(&self) -> Option<Restart> {
        self.pending.lock().take()
    }
}

impl Drop for Notifications {
    fn drop(&mut self) {
        let center = NSNotificationCenter::defaultCenter();
        for observer in &self.observers {
            // SAFETY: token 由同一个通知中心返回，且仅在此处注销一次。
            unsafe { center.removeObserver(observer.as_ref()) };
        }
    }
}
