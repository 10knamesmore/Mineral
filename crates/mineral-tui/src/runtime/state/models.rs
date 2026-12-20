//! 后端事实的本地镜像；不持有组件光标、动画或资源执行器。

use super::LibraryData;
use super::queue::Queue;
use crate::runtime::playback::Playback;
use mineral_model::SourceKind;
use mineral_protocol::{PlayerVersions, ReadActivity};
use rustc_hash::FxHashMap;

/// 各界面可共享的领域模型；组件经独立输入借用所需部分。
pub(crate) struct AppModels {
    /// server 数据镜像/拉取缓存(歌单 / 曲目 / 歌词 + ♥/本地完整播放次数装饰)。
    pub(crate) library: LibraryData,

    /// 当前播放顺序和游标。
    pub(crate) queue: Queue,

    /// 当前曲目和播放状态。
    pub(crate) playback: Playback,

    /// 已应用到界面的队列与当前曲版本，供增量同步和队列编辑确认使用。
    pub(crate) versions: PlayerVersions,

    /// daemon 读取活动，按类别统计排队和执行中的读取。
    pub(crate) reads: ReadActivity,

    /// Small download summary polled every tick.
    pub(crate) downloads_summary: mineral_protocol::DownloadSummary,

    /// Flat Song download snapshot, refreshed only while Downloads overlay is open.
    pub(crate) downloads: Vec<mineral_protocol::SongDownloadView>,

    /// 各源能力声明镜像(启动时从 server 拉一次)。UI 据此决定渲染哪些入口
    /// (搜索类型 / 歌单写操作键 / 网页链接复制项);缺项 = 该源未注册,入口不画。
    pub(crate) caps: FxHashMap<SourceKind, mineral_channel_core::ChannelCaps>,

    /// Daemon operations and play-count availability; never part of local config.
    pub(crate) service_info: mineral_protocol::ServiceInfo,
}

impl AppModels {
    /// 等待后端握手和事件填充的空镜像。
    pub(crate) fn new() -> Self {
        Self {
            library: LibraryData::new(),
            queue: Queue::default(),
            playback: Playback::new(),
            versions: PlayerVersions::default(),
            reads: ReadActivity::default(),
            downloads_summary: mineral_protocol::DownloadSummary::default(),
            downloads: Vec::new(),
            caps: FxHashMap::default(),
            service_info: mineral_protocol::ServiceInfo::default(),
        }
    }
}
