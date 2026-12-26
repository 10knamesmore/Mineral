//! UI 持有的 audio handle:线程安全、可 clone,所有方法都是非阻塞。

use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use mineral_model::{AudioSnapshot, OutputDevice, OutputTarget};
use mineral_playback::OpenedMedia;
use parking_lot::Mutex;
use ringbuf::traits::{Consumer, Split};
use ringbuf::{HeapCons, HeapRb};
use tokio::sync::Notify;

use crate::command::{AudioCommand, SeekRequest};
use crate::engine;
use crate::tap::TapWriter;
use crate::{Error, Result};

/// 音频引擎启动参数(来自用户配置 `audio` 段;生产构造方为 daemon 启动链)。
#[non_exhaustive]
#[derive(Clone, Debug, typed_builder::TypedBuilder, derive_getters::Getters)]
pub struct EngineParams {
    /// 初始音量百分比(0..=100,内部 clamp)。
    initial_volume: u8,

    /// 引擎主循环 tick 间隔(毫秒):命令空转 / snapshot 刷新 / seek drain 节拍。
    tick_ms: u64,

    /// Maximum prepared output PCM duration per track, in milliseconds.
    pcm_buffer_ms: NonZeroU32,

    /// 流式播放起播前预拉的字节数。
    prefetch_bytes: u64,

    /// PCM tap ringbuf 容量(f32 样本)。**外键**:须 ≥ 2 × 频谱 FFT 窗大小
    /// (配置 `spectrum.fft_size`)——双窗余量,UI 卡一帧不丢样本。
    tap_capacity: usize,
}

/// 引擎启动时的音频后端选择。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AudioMode {
    /// 自动选择后端。
    #[default]
    Auto,

    /// 强制 null:不碰设备,直接空跑。用于无音频环境 / e2e 测试确定性复现降级。
    ForceNull,

    /// 强制 CPAL 后端。
    ForceCpal,

    /// 强制 AVFoundation 后端(仅 macOS)。
    #[cfg(target_os = "macos")]
    ForceAvFoundation,
}

/// 共享内部状态:命令通道 + snapshot + seek mailbox(latest-wins)。
struct Inner {
    /// 命令通道发送端,handle 把 [`AudioCommand`] 推给 engine 线程。
    cmd_tx: mpsc::Sender<AudioCommand>,

    /// engine 周期性写入、UI tick 读取的最新播放状态。
    snapshot: Arc<Mutex<AudioSnapshot>>,

    /// 最新待执行的 seek 目标位置;engine 每 tick `take()` 一次实际打 demuxer,长按 ←/→ 时只生效最后一次。
    seek_mailbox: Arc<Mutex<Option<SeekRequest>>>,

    /// 快照写入信号:每次 `snapshot` 被改写唤醒一个等待者,读取方据此即时跟进
    /// (见 [`AudioHandle::snapshot_changes`])。
    snapshot_changes: Arc<Notify>,
}

/// PCM tap:UI 端独占,持有 ringbuf 读端 + 当前轨道 sample_rate。
///
/// SPSC 的 consumer 不能 clone,所以 tap 跟 [`AudioHandle`] 拆开返回 ——
/// handle 仍可任意 clone 给多处调命令,tap 只能在一处(spectrum tick)用。
pub struct SpectrumTap {
    /// ringbuf 读端。
    consumer: HeapCons<f32>,

    /// 渲染 PCM 的采样率(Hz)，随输出设备格式更新。
    sample_rate: Arc<AtomicU32>,

    /// 累计尝试写入的 mono 样本数(含丢弃);与消费计数比较可辨认上游缺口。
    pushed: Arc<AtomicU64>,
}

impl SpectrumTap {
    /// 把可读样本拉进 `dst`,返回实际写入数。`dst` 大于环内可读数时只写部分。
    pub fn pop_into(&mut self, dst: &mut [f32]) -> usize {
        self.consumer.pop_slice(dst)
    }

    /// 当前轨道的采样率(Hz)。0 = 还没开始播。
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate.load(Ordering::Relaxed)
    }

    /// 累计尝试写入的 mono 样本数(单调;包含因环满被丢弃的样本)。
    pub fn pushed_total(&self) -> u64 {
        self.pushed.load(Ordering::Relaxed)
    }
}

/// 音频引擎对外句柄。clone 廉价,跨线程安全。
#[derive(Clone)]
pub struct AudioHandle {
    /// 共享内部状态(命令通道 / snapshot / seek mailbox)。
    inner: Arc<Inner>,
}

impl AudioHandle {
    /// 启动 engine 线程并返回 (handle, spectrum tap)。
    ///
    /// # Params:
    ///   - `mode`: 音频后端选择;`Auto` 自动选择,`ForceNull` 空跑,`ForceCpal` 强制 CPAL;macOS 上 `ForceAvFoundation` 强制 AVFoundation。
    ///   - `params`: 引擎启动参数(初始音量 / tick / prefetch / tap 容量),来自配置。
    ///
    /// # Return:
    ///   引擎启动或指定后端打开失败时返回错误。`Auto` 在设备不可用时等待后续选择。
    pub fn spawn(mode: AudioMode, params: EngineParams) -> Result<(Self, SpectrumTap)> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<AudioCommand>();
        let snapshot = Arc::new(Mutex::new(AudioSnapshot {
            volume_pct: (*params.initial_volume()).min(100),
            ..AudioSnapshot::default()
        }));

        let seek_mailbox = Arc::new(Mutex::new(None));
        let snapshot_changes = Arc::new(Notify::new());

        let rb = HeapRb::<f32>::new(*params.tap_capacity());
        let (producer, consumer) = rb.split();
        let sr_atomic = Arc::new(AtomicU32::new(0));
        let tap_pushed = Arc::new(AtomicU64::new(0));
        let tap = TapWriter::new(producer, Arc::clone(&sr_atomic), Arc::clone(&tap_pushed));
        let playback = Arc::new(engine::SharedPlayback::new(
            *params.pcm_buffer_ms(),
            engine::pct_to_gain(*params.initial_volume()),
            tap,
        ));

        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<()>>(1);
        let io = engine::EngineIo {
            snapshot: Arc::clone(&snapshot),
            seek_mailbox: Arc::clone(&seek_mailbox),
            snapshot_changes: Arc::clone(&snapshot_changes),
            ready_tx,
            playback,
        };
        thread::Builder::new()
            .name(String::from("mineral-audio"))
            .spawn(move || {
                engine::run(&cmd_rx, &io, mode, &params);
            })
            .map_err(|source| Error::SpawnThread { source })?;

        match ready_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(e),
            Err(source) => return Err(Error::StartupInterrupted { source }),
        }

        let handle = Self {
            inner: Arc::new(Inner {
                cmd_tx,
                snapshot,
                seek_mailbox,
                snapshot_changes,
            }),
        };
        let tap = SpectrumTap {
            consumer,
            sample_rate: sr_atomic,
            pushed: tap_pushed,
        };
        Ok((handle, tap))
    }

    /// Plays already-opened decoder-ready media from the beginning.
    ///
    /// # Params:
    ///   - `media`: Already-opened decoder-ready media.
    pub fn play(&self, media: OpenedMedia) {
        self.send(AudioCommand::Play(media));
    }

    /// Appends opened media for gapless continuation without interrupting current playback.
    ///
    /// # Params:
    ///   - `media`: Already-opened decoder-ready next media.
    pub fn append_next(&self, media: OpenedMedia) {
        self.send(AudioCommand::AppendNext(media));
    }

    /// Cancels the prefetched worker and releases its prepared PCM.
    pub fn clear_next(&self) {
        self.send(AudioCommand::ClearNext);
    }

    /// 暂停。
    pub fn pause(&self) {
        self.send(AudioCommand::Pause);
    }

    /// 从暂停恢复。
    pub fn resume(&self) {
        self.send(AudioCommand::Resume);
    }

    /// 停止当前曲目。
    pub fn stop(&self) {
        self.send(AudioCommand::Stop);
    }

    /// 跳到绝对位置(ms)。语义是 latest-wins:多次连按只生效最后一次,
    /// engine 每 tick 取出最后一个请求，由当前播放实例的工作线程定位。
    /// 起播或自然换曲后，属于旧曲目的请求被丢弃。
    pub fn seek(&self, position_ms: u64) {
        *self.inner.seek_mailbox.lock() = Some(SeekRequest {
            track_token: self.inner.snapshot.lock().current_track_token,
            position: Duration::from_millis(position_ms),
        });
    }

    /// 设置音量百分比(0..=100)。本地立刻更新 snapshot,免 UI 闪一帧旧值。
    pub fn set_volume(&self, pct: u8) {
        let clamped = pct.min(100);
        self.inner.snapshot.lock().volume_pct = clamped;
        self.inner.snapshot_changes.notify_one();
        self.send(AudioCommand::SetVolume(clamped));
    }

    /// Enumerates output devices on the audio engine's host.
    pub async fn output_devices(&self) -> Result<Vec<OutputDevice>> {
        let (reply, result) = tokio::sync::oneshot::channel();
        self.inner
            .cmd_tx
            .send(AudioCommand::ListOutputs(reply))
            .map_err(|mpsc::SendError(_command)| Error::EngineStopped)?;
        result.await.map_err(|source| Error::ReplyInterrupted {
            operation: "device query",
            source,
        })?
    }

    /// Switches streams without replacing the current decoder or queued next track.
    ///
    /// # Params:
    ///   - `target`: System default routing or a stable CPAL device identifier.
    pub async fn select_output(&self, target: OutputTarget) -> Result<()> {
        let (reply, result) = tokio::sync::oneshot::channel();
        self.inner
            .cmd_tx
            .send(AudioCommand::SelectOutput { target, reply })
            .map_err(|mpsc::SendError(_command)| Error::EngineStopped)?;
        result.await.map_err(|source| Error::ReplyInterrupted {
            operation: "output selection",
            source,
        })?
    }

    /// UI tick 拉一次:engine 已经更新过的最新状态。
    pub fn snapshot(&self) -> AudioSnapshot {
        self.inner.snapshot.lock().clone()
    }

    /// 快照写入信号:wait 它即可在快照变化后立即重读,不必定频轮询。
    ///
    /// 只表示「可能变了」——等待者醒来后自行比较值;信号在无等待者时留一个配额,
    /// 不会因为读得慢而丢掉一次唤醒。
    pub fn snapshot_changes(&self) -> Arc<Notify> {
        Arc::clone(&self.inner.snapshot_changes)
    }

    /// 内部统一的发送入口:engine 已退时静默忽略(UI 关闭路径合法)。
    fn send(&self, cmd: AudioCommand) {
        // engine 已退就忽略 —— UI 关闭路径上是合法的。
        let _ = self.inner.cmd_tx.send(cmd);
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::num::NonZeroU32;
    use std::time::Duration;

    use mineral_model::{PlaybackMediaInfo, SongId, SourceKind};
    use mineral_playback::OpenedMedia;
    use tokio_util::sync::CancellationToken;

    use mineral_model::AudioBackend;

    use super::{AudioHandle, AudioMode, EngineParams};

    /// Creates deterministic already-opened media for null-mode command tests.
    fn test_media() -> OpenedMedia {
        OpenedMedia::new(
            Box::new(Cursor::new(Vec::<u8>::new())),
            Some(0),
            PlaybackMediaInfo {
                song_id: SongId::new(SourceKind::NETEASE, "t"),
                bitrate_bps: None,
                size: None,
                format: None,
                bit_depth: None,
                substituted: false,
            },
            None,
            CancellationToken::new(),
        )
    }

    /// 测试基线使用任意合理值;生产默认只来自
    /// `crates/mineral-server/src/config/lua/daemon-default.lua`。
    fn params(initial_volume: u8) -> color_eyre::Result<EngineParams> {
        Ok(EngineParams::builder()
            .initial_volume(initial_volume)
            .tick_ms(20)
            .pcm_buffer_ms(
                NonZeroU32::new(200)
                    .ok_or_else(|| color_eyre::eyre::eyre!("invalid buffer duration"))?,
            )
            .prefetch_bytes(256 * 1024)
            .tap_capacity(8192)
            .build())
    }

    /// 逐旋钮生效:注入初始音量反映在 snapshot。
    #[test]
    fn initial_volume_injection_lands_in_snapshot() -> color_eyre::Result<()> {
        let (handle, _tap) = AudioHandle::spawn(AudioMode::ForceNull, params(30)?)?;
        assert_eq!(
            handle.snapshot().volume_pct,
            30,
            "注入初始音量应入 snapshot"
        );
        Ok(())
    }

    /// `ForceNull` 起得来、snapshot 标 `Null`,且无设备也接受命令、引擎线程不死。
    ///
    /// 无 env、无真音频设备,确定性复现降级路径。
    #[test]
    fn force_null_spawns_in_null_mode_and_accepts_commands() -> color_eyre::Result<()> {
        let (handle, _tap) = AudioHandle::spawn(AudioMode::ForceNull, params(100)?)?;
        assert_eq!(
            handle.snapshot().backend,
            AudioBackend::Null,
            "ForceNull 应让 snapshot.backend == Null"
        );

        // 无设备也得吃命令、不 panic;set_volume 由 handle 直接写 snapshot。
        handle.set_volume(50);
        handle.pause();
        handle.resume();
        // gapless 预排命令也得被接受、不 panic(null 模式静默丢弃)。
        handle.append_next(test_media());
        handle.clear_next();
        handle.stop();
        assert_eq!(
            handle.snapshot().volume_pct,
            50,
            "set_volume 应即时反映在 snapshot"
        );

        // 引擎线程仍活:发命令后短暂等待,snapshot 仍可读(锁没被毒化)。
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(handle.snapshot().backend, AudioBackend::Null);
        Ok(())
    }
}
