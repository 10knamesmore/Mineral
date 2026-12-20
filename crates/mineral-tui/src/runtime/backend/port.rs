//! TUI 后端接口：读取本地镜像、订阅曲库并提交操作。

use std::sync::Arc;

use mineral_client::operation::SubmitError;
use mineral_client::state::{DownloadsDetailMirror, PcmBatch, PlayerMirror};
use mineral_common::revision::Revision;
use mineral_model::{AlbumId, ArtistId, AudioSnapshot, OutputTarget, RefreshScope, Song, SongId};
use mineral_protocol::{
    AdvanceSubscription, DownloadId, DownloadTarget, Event, QueueContextWire, QueueOp,
    ReadActivity, ReadIntent, SubscriptionId, SubscriptionTopic,
};

use super::completion::CompletionQueue;

/// 由播放镜像反映结果的控制动作。需要操作回执的请求有独立入口。
pub(crate) enum PlaybackCommand {
    Pause,

    Resume,

    Seek(u64),

    SetVolume(u8),

    CyclePlayMode,

    PrevOrRestart,

    NextSong,

    PlaySong(Box<Song>),

    InsertNext(Vec<Song>, QueueContextWire),

    Append(Vec<Song>, QueueContextWire),
}

/// TUI 后端端口。
pub(crate) trait Backend: Send + Sync {
    /// Request server cache invalidation; the completion carries its target back to the requester.
    fn refresh_collections(&self, scope: RefreshScope);

    /// 刷新成功后取消旧详情读取，保留已到达的目录。
    fn invalidate_collection_reads(&self, scope: &RefreshScope);

    /// 保存或管理歌单，结论进入完成队列。
    fn playlist_operation(&self, op: mineral_protocol::PlaylistOp);

    /// Queries output devices and delivers the result through the completion queue.
    fn audio_outputs(&self);

    /// Selects a route and delivers the result through the completion queue.
    fn set_audio_output(&self, target: OutputTarget);

    /// 完成事件队列。
    fn completions(&self) -> &Arc<CompletionQueue>;

    /// 链路是否可用。
    fn connected(&self) -> bool;

    /// 取走待消费事件。
    fn drain_events(&self) -> Vec<Event>;

    /// 因容量丢弃的事件数(诊断用)。
    fn events_dropped(&self) -> u64;

    /// 只读访问播放镜像。
    ///
    /// # Params:
    ///   - `f`: 读取闭包
    fn with_player(&self, f: &mut dyn FnMut(&PlayerMirror));

    /// 读取带本地展示位置的播放快照。
    fn display_snapshot(&self) -> AudioSnapshot;

    /// 读取活动；尚未就绪为 `None`。
    fn read_activity(&self) -> Option<ReadActivity>;

    /// 下载摘要。
    fn downloads_summary(&self) -> mineral_protocol::DownloadSummary;

    /// 明细就绪后借用当前镜像。
    fn with_downloads_detail(&self, f: &mut dyn FnMut(&DownloadsDetailMirror));

    /// 订阅主题(引用计数)。
    ///
    /// # Params:
    ///   - `topic`: 订阅主题
    fn subscribe(&self, topic: SubscriptionTopic) -> Result<SubscriptionId, SubmitError>;

    /// 退订主题。
    ///
    /// # Params:
    ///   - `topic`: 订阅主题
    fn unsubscribe(&self, topic: &SubscriptionTopic) -> Result<(), SubmitError>;

    /// 推进现有订阅，更新仍通过 drain_events 交付。
    fn advance(&self, request: AdvanceSubscription) -> Result<(), SubmitError>;

    /// 取走同一批 PCM 样本、输出采样率和断续标记。
    fn drain_pcm(&self) -> PcmBatch;

    fn playback(&self, command: PlaybackCommand);

    /// 原子替换队列并起播。
    ///
    /// # Params:
    ///   - `songs`: 新队列
    ///   - `target`: 起播下标
    ///   - `context`: 队列语境
    fn play_queue(&self, songs: Vec<Song>, target: usize, context: QueueContextWire);

    /// 队列结构编辑(结论经完成事件回流)。
    ///
    /// # Params:
    ///   - `op`: 编辑操作
    fn queue_edit(&self, op: QueueOp);

    /// 读取专辑详情，缓存和新鲜结果均由曲库事件交付。
    fn request_album(&self, id: AlbumId, intent: ReadIntent) -> Result<(), SubmitError>;

    /// 读取艺人详情，专辑列表另行按需订阅。
    fn request_artist(&self, id: ArtistId, intent: ReadIntent) -> Result<(), SubmitError>;

    /// 提交下载。
    ///
    /// # Params:
    ///   - `target`: 下载目标
    fn download(&self, target: DownloadTarget);

    /// Stop 一个下载。
    ///
    /// # Params:
    ///   - `id`: 下载 id
    fn stop_download(&self, id: DownloadId);

    /// 切换喜欢状态。
    ///
    /// # Params:
    ///   - `song`: 目标歌曲
    fn toggle_love(&self, song: Song);

    /// 查询当前统计能力下的本地播放记录，结果经完成队列交付。
    fn request_song_stats(&self, id: SongId, generation: Revision) -> Result<(), SubmitError>;

    /// 上报终端 UI 状态。
    ///
    /// # Params:
    ///   - `rows`: 终端行数
    ///   - `cols`: 终端列数
    ///   - `fullscreen`: 是否全屏播放态
    ///   - `focused`: 终端是否持有焦点
    fn report_terminal_state(&self, rows: u16, cols: u16, fullscreen: bool, focused: bool);

    /// 请求 daemon 优雅退出。
    fn request_daemon_shutdown(&self);
}
