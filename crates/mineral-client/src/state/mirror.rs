//! client 侧只读状态镜像:daemon 是业务真相,镜像只接收版本化订阅更新。
//!
//! 状态应用与读取约定:
//! - **版本门控**:旧版本 / 重复版本丢弃,不倒退;增量缺基准时报 `Resync`。
//! - **未就绪与已知为空可区分**:`Option` 表达「尚未收到」,空集合表达「已知为空」。
//! - **播放位置本地推进**:锚点 + 本地单调钟,不直接相减两进程的 `Instant`。
//! - **PCM 近期窗口有界**:落后跳窗并留下缺口事实,不无限追旧样本。

use std::collections::VecDeque;
use std::time::Instant;

use mineral_common::revision::Revision;
use mineral_model::{AudioSnapshot, CollectionCategory, RefreshScope};
use mineral_protocol::{
    DownloadDetailUpdate, DownloadId, DownloadStatus, DownloadSummary, Event, LibraryEvent,
    PlayCursor, PlayMode, PlaybackOrigin, PlayerSync, PlayerVersions, ReadActivity, ReadIntent,
    SongDownloadView, Subscription, SubscriptionId, SubscriptionTopic, UpdatePayload,
};
use parking_lot::RwLock;
use rustc_hash::{FxHashMap, FxHashSet};

use super::pcm::{PcmBatch, PcmWindow};
use crate::operation::SubmitError;

/// 订阅更新在镜像上的应用结论。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ApplyOutcome {
    /// 已应用。
    Applied,

    /// 详情终态已经进入交付队列，通知 daemon 释放订阅。
    Release,

    /// 版本陈旧 / 重复,已忽略。
    Ignored,

    /// 增量缺基准(版本跳跃),需要重新快照。
    Resync,
}

/// 播放镜像:队列 / 当前曲 / 轻段。
#[derive(Clone, Debug, Default)]
pub struct PlayerMirror {
    /// 已应用的版本号(回报 / 差量判断)。
    versions: PlayerVersions,

    /// 当前曲在队列中的锚点。
    cursor: PlayCursor,

    /// 播放模式。
    play_mode: PlayMode,

    /// 在播音频来源。
    play_origin: Option<PlaybackOrigin>,

    /// 队列(顺序模式 = 原序;shuffle = 洗过)。
    queue: Vec<mineral_model::Song>,

    /// 当前曲重段(收到过 current 段才有值)。
    current: Option<mineral_protocol::CurrentSync>,
}

impl PlayerMirror {
    /// 已应用版本。
    #[must_use]
    pub fn versions(&self) -> PlayerVersions {
        self.versions
    }

    /// 当前曲锚点。
    #[must_use]
    pub fn cursor(&self) -> PlayCursor {
        self.cursor
    }

    /// 播放模式。
    #[must_use]
    pub fn play_mode(&self) -> PlayMode {
        self.play_mode
    }

    /// 在播来源。
    #[must_use]
    pub fn play_origin(&self) -> Option<PlaybackOrigin> {
        self.play_origin
    }

    /// 队列。
    #[must_use]
    pub fn queue(&self) -> &[mineral_model::Song] {
        &self.queue
    }

    /// 当前曲重段;`None` = 尚未收到。
    #[must_use]
    pub fn current(&self) -> Option<&mineral_protocol::CurrentSync> {
        self.current.as_ref()
    }

    /// 应用一段播放同步(重段缺席 = 与已有一致,不清空)。
    ///
    /// # Params:
    ///   - `sync`: 版本门控结果
    pub fn apply(&mut self, sync: PlayerSync) {
        self.versions = sync.versions;
        self.cursor = sync.cursor;
        self.play_mode = sync.play_mode;
        self.play_origin = sync.play_origin;
        if let Some(queue) = sync.queue {
            self.queue = queue;
        }
        if let Some(current) = sync.current {
            self.current = Some(current);
        }
    }

    /// 队列重段是否已到过(供 UI 区分「尚未就绪」与「已知为空」)。
    #[must_use]
    pub fn queue_ready(&self) -> bool {
        self.versions.queue.is_some()
    }
}

/// 播放锚点镜像:位置按本地单调钟推进。
#[derive(Clone, Debug)]
pub struct PlaybackMirror {
    /// 最近一次收到的权威锚点。
    anchor: AudioSnapshot,

    /// 锚点到达的本地时刻。
    received_at: Instant,
}

impl Default for PlaybackMirror {
    fn default() -> Self {
        Self {
            anchor: AudioSnapshot::default(),
            received_at: Instant::now(),
        }
    }
}

impl PlaybackMirror {
    /// 最近一次权威锚点。
    #[must_use]
    pub fn anchor(&self) -> &AudioSnapshot {
        &self.anchor
    }

    /// 按本地单调时钟外推位置，其他字段取自同一播放锚点。
    #[must_use]
    pub fn display_snapshot(&self) -> AudioSnapshot {
        AudioSnapshot {
            position_ms: self.position_ms(Instant::now()),
            ..self.anchor.clone()
        }
    }

    /// 展示用播放位置:连续播放时外推，暂停、缓冲或停止时冻结在锚点值。
    ///
    /// # Params:
    ///   - `now`: 当前本地单调时刻
    #[must_use]
    pub fn position_ms(&self, now: Instant) -> u64 {
        if !self.anchor.position_advances() {
            return self.anchor.position_ms;
        }
        let elapsed_ms = now.saturating_duration_since(self.received_at).as_millis();
        let elapsed_ms = u64::try_from(elapsed_ms).unwrap_or(u64::MAX);
        let advanced = self.anchor.position_ms.saturating_add(elapsed_ms);
        // 时长已知时钳在时长内,避免校准间隙越过曲终。
        self.anchor
            .duration_ms
            .map_or(advanced, |duration| advanced.min(duration))
    }

    /// 应用新锚点。
    ///
    /// # Params:
    ///   - `snapshot`: daemon 的权威快照
    ///   - `now`: 到达时刻
    fn apply(&mut self, snapshot: AudioSnapshot, now: Instant) {
        self.anchor = snapshot;
        self.received_at = now;
    }
}

/// 下载明细镜像:顺序 + 行表,静态字段与进度分离。
#[derive(Clone, Debug, Default)]
pub struct DownloadsDetailMirror {
    revision: Revision,

    /// 展示顺序(active / queued / 最近终态)。
    order: Vec<DownloadId>,

    /// 行表。
    rows: FxHashMap<DownloadId, SongDownloadView>,
}

impl DownloadsDetailMirror {
    /// 当前订阅中的本地修订；即使重新同步，应用下一份快照时也会推进。
    #[must_use]
    pub fn revision(&self) -> Revision {
        self.revision
    }

    /// 按展示顺序返回行。
    #[must_use]
    pub fn rows(&self) -> Vec<SongDownloadView> {
        self.order
            .iter()
            .filter_map(|id| self.rows.get(id))
            .cloned()
            .collect()
    }

    /// 行数。
    #[must_use]
    pub fn len(&self) -> usize {
        self.order.len()
    }

    /// 整表替换(快照)。
    ///
    /// # Params:
    ///   - `rows`: 权威快照(已按展示序排好)
    fn replace(&mut self, rows: Vec<SongDownloadView>) {
        self.order = rows.iter().map(|row| row.id.clone()).collect();
        self.rows = rows.into_iter().map(|row| (row.id.clone(), row)).collect();
        self.revision = self.revision.next();
    }

    /// 替换展示顺序(增量包携带的顺序变化)。
    ///
    /// # Params:
    ///   - `order`: 权威顺序
    fn set_order(&mut self, order: Vec<DownloadId>) {
        self.order = order;
    }

    /// 新增 / 静态字段变化(整行替换;不在顺序表里则追加到尾部)。
    ///
    /// # Params:
    ///   - `row`: 权威行
    fn upsert(&mut self, row: SongDownloadView) {
        if !self.order.iter().any(|id| id == &row.id) {
            self.order.push(row.id.clone());
        }
        self.rows.insert(row.id.clone(), row);
    }

    /// 轻量进度变化(只改动态字段)。
    ///
    /// # Params:
    ///   - `update`: 增量
    fn progress(
        &mut self,
        id: &DownloadId,
        status: DownloadStatus,
        bytes_done: u64,
        bytes_total: Option<u64>,
        speed_bps: u64,
        failure: Option<mineral_protocol::DownloadFailure>,
    ) {
        if let Some(row) = self.rows.get_mut(id) {
            row.status = status;
            row.bytes_done = bytes_done;
            row.bytes_total = bytes_total;
            row.speed_bps = speed_bps;
            row.failure = failure;
        }
    }

    /// 移除一行(历史裁剪)。
    ///
    /// # Params:
    ///   - `id`: 目标行
    fn remove(&mut self, id: &DownloadId) {
        self.order.retain(|existing| existing != id);
        self.rows.remove(id);
    }
}

/// 一条已登记订阅的主题与接收进度,退订时整体移除。
struct SubscriptionState {
    /// 订阅主题,决定载荷是否要求连续版本。
    topic: SubscriptionTopic,

    /// 最近应用的修订；`None` 表示尚未收到更新或正在重同步。
    last_version: Option<Revision>,
}

/// 保留事件归属，退订时一并移除尚未消费的旧订阅结果。
struct BufferedEvent {
    subscription: SubscriptionId,

    event: Event,
}

/// 镜像内部可变状态。
struct MirrorState {
    /// 播放镜像。
    player: PlayerMirror,

    /// 播放锚点镜像。
    playback: PlaybackMirror,

    /// 读取活动(尚未收到为 `None`)。
    reads: Option<ReadActivity>,

    /// 下载摘要。
    downloads_summary: DownloadSummary,

    /// 下载明细(订阅后才有值)。
    downloads_detail: Option<DownloadsDetailMirror>,

    /// 当前 daemon 服务能力；尚未收到订阅重放时为 None。
    service_info: Option<mineral_protocol::ServiceInfo>,

    /// 曲库结果与状态变更按到达顺序交付。
    events: Vec<BufferedEvent>,

    /// 临时通知单独限流。
    notices: VecDeque<BufferedEvent>,

    /// 由 Client 自动管理的专辑与艺人详情。
    details: FxHashMap<SubscriptionTopic, (SubscriptionId, ReadIntent)>,

    /// 终态已经到达，消费前的相同需求可直接复用它。
    ready_details: FxHashSet<SubscriptionTopic>,

    /// 因容量丢弃的事件数。
    events_dropped: u64,

    /// PCM 近期窗口。
    pcm: PcmWindow,

    /// 链路是否可用。
    connected: bool,

    /// 已登记订阅及其接收进度;未登记 id 的更新被忽略。
    subscriptions: FxHashMap<SubscriptionId, SubscriptionState>,
}

/// 会话维护的本地状态镜像：调用方读取状态，集中消费事件与 PCM。
///
/// 实例由会话在连接时创建；订阅更新负责推进状态，调用方不能注入或覆盖业务事实。
pub struct Mirror {
    /// 受锁保护的镜像状态。
    state: RwLock<MirrorState>,

    /// 临时通知缓冲上限。
    event_capacity: usize,
}

impl Mirror {
    /// 构造空镜像。
    ///
    /// # Params:
    ///   - `event_capacity`: 待消费通知上限(超出丢最旧并计数)
    ///   - `pcm_window`: PCM 近期窗口样本上限
    #[must_use]
    pub(crate) fn new(event_capacity: usize, pcm_window: usize) -> Self {
        Self {
            state: RwLock::new(MirrorState {
                player: PlayerMirror::default(),
                playback: PlaybackMirror::default(),
                reads: None,
                downloads_summary: DownloadSummary::default(),
                downloads_detail: None,
                service_info: None,
                events: Vec::new(),
                notices: VecDeque::new(),
                details: FxHashMap::default(),
                ready_details: FxHashSet::default(),
                events_dropped: 0,
                pcm: PcmWindow::new(pcm_window),
                connected: true,
                subscriptions: FxHashMap::default(),
            }),
            event_capacity: event_capacity.max(1),
        }
    }

    /// 只读访问播放镜像。
    ///
    /// # Params:
    ///   - `f`: 读取闭包
    pub fn read_player<R>(&self, f: impl FnOnce(&PlayerMirror) -> R) -> R {
        f(&self.state.read().player)
    }

    /// 只读访问播放锚点镜像。
    ///
    /// # Params:
    ///   - `f`: 读取闭包
    pub fn read_playback<R>(&self, f: impl FnOnce(&PlaybackMirror) -> R) -> R {
        f(&self.state.read().playback)
    }

    /// 读取活动快照(尚未收到为 `None`)。
    #[must_use]
    pub fn read_activity(&self) -> Option<ReadActivity> {
        self.state.read().reads.clone()
    }

    /// 只读访问下载摘要。
    ///
    /// # Params:
    ///   - `f`: 读取闭包
    pub fn read_downloads_summary<R>(&self, f: impl FnOnce(&DownloadSummary) -> R) -> R {
        f(&self.state.read().downloads_summary)
    }

    /// 下载明细快照(未订阅 / 尚未收到为 `None`)。
    #[must_use]
    pub fn downloads_detail_snapshot(&self) -> Option<DownloadsDetailMirror> {
        self.state.read().downloads_detail.clone()
    }

    /// 只读访问下载明细;未订阅 / 尚未收到快照时为 `None`。
    ///
    /// # Params:
    ///   - `f`: 读取闭包
    pub fn read_downloads_detail<R>(
        &self,
        f: impl FnOnce(Option<&DownloadsDetailMirror>) -> R,
    ) -> R {
        f(self.state.read().downloads_detail.as_ref())
    }

    /// 当前服务能力快照；尚未收到服务能力订阅更新时为 None。
    #[must_use]
    pub fn service_info_snapshot(&self) -> Option<mineral_protocol::ServiceInfo> {
        self.state.read().service_info.clone()
    }

    /// 设置链路状态。
    ///
    /// # Params:
    ///   - `connected`: 是否可用
    pub(crate) fn set_connected(&self, connected: bool) {
        self.state.write().connected = connected;
    }

    /// 因容量丢弃的临时通知数。
    #[must_use]
    pub fn events_dropped(&self) -> u64 {
        self.state.read().events_dropped
    }

    /// 取走待消费的业务事件，再交付临时通知。
    #[must_use]
    pub fn drain_events(&self) -> Vec<Event> {
        let mut guard = self.state.write();
        let state = &mut *guard;
        state.ready_details.clear();
        state
            .events
            .drain(..)
            .chain(state.notices.drain(..))
            .map(|buffered| buffered.event)
            .collect()
    }

    /// 提交与登记共用镜像写锁，确保早到的结果能匹配订阅，提交失败时保留原读取意图。
    pub(crate) fn request_detail(
        &self,
        topic: SubscriptionTopic,
        intent: ReadIntent,
        submit: impl FnOnce(Option<SubscriptionId>) -> Result<SubscriptionId, SubmitError>,
    ) -> Result<(), SubmitError> {
        let mut state = self.state.write();
        if state.ready_details.contains(&topic) {
            return Ok(());
        }
        if let Some((id, submitted)) = state.details.get_mut(&topic) {
            if *submitted == ReadIntent::Prefetch && intent == ReadIntent::Foreground {
                submit(Some(*id))?;
                *submitted = intent;
            }
            return Ok(());
        }
        let id = submit(None)?;
        state.details.insert(topic.clone(), (id, intent));
        state.subscriptions.insert(
            id,
            SubscriptionState {
                topic,
                last_version: None,
            },
        );
        Ok(())
    }

    /// 已消费的目录和等待交付的目录都保留，仅使旧详情与其订阅身份失效。
    pub(crate) fn invalidate_collection_reads(
        &self,
        scope: &RefreshScope,
    ) -> FxHashSet<SubscriptionId> {
        let mut state = self.state.write();
        state.events.retain(
            |buffered| !matches!(&buffered.event, Event::Library(event) if event.affected_by(scope)),
        );
        let affected = |topic: &SubscriptionTopic| match (topic, scope) {
            (
                SubscriptionTopic::Playlist(_),
                RefreshScope::Collections(CollectionCategory::Playlists),
            )
            | (
                SubscriptionTopic::Album(_),
                RefreshScope::Collections(CollectionCategory::Albums),
            ) => true,
            (SubscriptionTopic::Playlist(id), RefreshScope::Playlist(target)) => id == target,
            (SubscriptionTopic::Album(id), RefreshScope::Album(target)) => id == target,
            _ => false,
        };
        state.ready_details.retain(|topic| !affected(topic));
        state.details.retain(|topic, _| !affected(topic));
        state
            .subscriptions
            .extract_if(|_, subscription| affected(&subscription.topic))
            .map(|(id, _)| id)
            .collect()
    }

    /// 一次取走 PCM 近期窗口、对应的采样率和断续标记。
    #[must_use]
    pub fn drain_pcm(&self) -> PcmBatch {
        self.state.write().pcm.drain()
    }

    /// 请求重同步后清空该订阅的版本基线:下一次完整快照重新建立基准。
    ///
    /// 与 [`Self::unregister_subscription`] 的区别是保留主题登记,后续增量仍能识别语义。
    ///
    /// # Params:
    ///   - `id`: 订阅 id
    pub(crate) fn reset_subscription(&self, id: SubscriptionId) {
        if let Some(subscription) = self.state.write().subscriptions.get_mut(&id) {
            subscription.last_version = None;
        }
    }

    /// 订阅是否已收到首帧(用于 CLI 等待自举 / 诊断就绪)。
    ///
    /// # Params:
    ///   - `id`: 订阅 id
    #[must_use]
    pub fn subscription_seen(&self, id: SubscriptionId) -> bool {
        self.state
            .read()
            .subscriptions
            .get(&id)
            .is_some_and(|subscription| subscription.last_version.is_some())
    }

    /// 排队期间遇到刷新时，writer 跳过已失效的读取。
    pub(crate) fn subscription_active(&self, id: SubscriptionId) -> bool {
        self.state.read().subscriptions.contains_key(&id)
    }

    /// 登记订阅主题(收到首个更新前即可识别增量语义)。
    ///
    /// # Params:
    ///   - `id`: 订阅 id
    ///   - `topic`: 主题
    pub(crate) fn register_subscription(&self, id: SubscriptionId, topic: SubscriptionTopic) {
        self.state
            .write()
            .subscriptions
            .entry(id)
            .and_modify(|subscription| subscription.topic = topic.clone())
            .or_insert(SubscriptionState {
                topic,
                last_version: None,
            });
    }

    /// 注销订阅(丢弃其版本记录,旧 id 的迟到更新从此被忽略)。
    ///
    /// # Params:
    ///   - `id`: 订阅 id
    pub(crate) fn unregister_subscription(&self, id: SubscriptionId) {
        let mut state = self.state.write();
        state.events.retain(|buffered| buffered.subscription != id);
        state.notices.retain(|buffered| buffered.subscription != id);
        if state
            .subscriptions
            .remove(&id)
            .is_some_and(|subscription| subscription.topic == SubscriptionTopic::DownloadsDetail)
        {
            state.downloads_detail = None;
        }
    }

    /// 应用一条订阅更新。
    ///
    /// # Params:
    ///   - `id`: 订阅 id
    ///   - `version`: 该订阅的逻辑版本
    ///   - `payload`: 更新载荷
    ///
    /// # Return:
    ///   应用结论(版本陈旧 / 缺基准 / 已应用)。
    pub(crate) fn apply_update(
        &self,
        id: SubscriptionId,
        version: Revision,
        payload: UpdatePayload,
    ) -> ApplyOutcome {
        let mut guard = self.state.write();
        let state = &mut *guard;
        let Some(subscription) = state.subscriptions.get_mut(&id) else {
            // 未知 / 已取消的订阅:迟到更新直接忽略,不污染镜像。
            return ApplyOutcome::Ignored;
        };
        if subscription
            .last_version
            .is_some_and(|last| version <= last)
        {
            return ApplyOutcome::Ignored;
        }
        let incremental = matches!(
            (&subscription.topic, &payload),
            (SubscriptionTopic::Player, UpdatePayload::Player { .. })
                | (
                    SubscriptionTopic::DownloadsDetail,
                    UpdatePayload::DownloadsDetailDelta(_)
                )
        );
        let next_version = subscription.last_version.unwrap_or_default().next();
        if incremental && version != next_version {
            return ApplyOutcome::Resync;
        }
        let now = Instant::now();
        match payload {
            UpdatePayload::Player { sync, .. } => state.player.apply(*sync),
            UpdatePayload::PlayerQueuePart { .. } => {
                // 分片未组装完整不应单独到达;忽略并请求重同步。
                return ApplyOutcome::Resync;
            }
            UpdatePayload::Playback(snapshot) => state.playback.apply(*snapshot, now),
            UpdatePayload::Reads(snapshot) => state.reads = Some(*snapshot),
            UpdatePayload::DownloadsSummary(summary) => state.downloads_summary = summary,
            UpdatePayload::DownloadsDetailSnapshot(rows) => {
                state
                    .downloads_detail
                    .get_or_insert_with(DownloadsDetailMirror::default)
                    .replace(rows);
            }
            UpdatePayload::DownloadsDetailHead { .. } => return ApplyOutcome::Resync,
            UpdatePayload::DownloadsDetailPart { .. } => return ApplyOutcome::Resync,
            UpdatePayload::DownloadsDetailDelta(delta) => {
                let Some(detail) = state.downloads_detail.as_mut() else {
                    return ApplyOutcome::Resync;
                };
                detail.revision = detail.revision.next();
                if let Some(order) = delta.order {
                    detail.set_order(order);
                }
                for change in delta.changes {
                    match change {
                        DownloadDetailUpdate::Upsert(row) => detail.upsert(*row),
                        DownloadDetailUpdate::Progress {
                            id,
                            status,
                            bytes_done,
                            bytes_total,
                            speed_bps,
                            failure,
                        } => {
                            detail.progress(
                                &id,
                                status,
                                bytes_done,
                                bytes_total,
                                speed_bps,
                                failure,
                            );
                        }
                        DownloadDetailUpdate::Remove(id) => detail.remove(&id),
                    }
                }
            }
            UpdatePayload::Pcm(chunk) => state.pcm.push(chunk),
            UpdatePayload::Event(event) => {
                if let Event::ServiceInfoChanged { info } = event.as_ref() {
                    state.service_info = Some(info.clone());
                }
                let buffered = BufferedEvent {
                    subscription: id,
                    event: *event,
                };
                if buffered.event.subscription() == Subscription::Toast {
                    if state.notices.len() == self.event_capacity {
                        state.notices.pop_front();
                        state.events_dropped = state.events_dropped.saturating_add(1);
                    }
                    state.notices.push_back(buffered);
                } else {
                    let finished = matches!(&buffered.event, Event::Library(event) if matches!(
                        event.as_ref(),
                        LibraryEvent::AlbumDetailFetched { fresh: true, .. }
                            | LibraryEvent::AlbumDetailFailed { .. }
                            | LibraryEvent::ArtistDetailFetched { .. }
                            | LibraryEvent::ArtistDetailFailed { .. }
                    ));
                    state.events.push(buffered);
                    if finished
                        && state
                            .details
                            .get(&subscription.topic)
                            .is_some_and(|(active, _)| *active == id)
                    {
                        state.details.remove(&subscription.topic);
                        state.ready_details.insert(subscription.topic.clone());
                        state.subscriptions.remove(&id);
                        return ApplyOutcome::Release;
                    }
                }
            }
        }
        subscription.last_version = Some(version);
        ApplyOutcome::Applied
    }
}
