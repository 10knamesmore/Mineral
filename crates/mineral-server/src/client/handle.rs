//! [`ClientHandle`]:daemon 内部业务调用面。

use std::sync::Arc;

use mineral_audio::Error as AudioError;
use mineral_channel_core::ChannelCaps;
use mineral_common::revision::Revision;
use mineral_model::{
    OutputDevice, OutputTarget, PlaylistId, RefreshScope, SearchKind, Song, SongId, SourceKind,
};
use mineral_protocol::{
    Event, PlayQueueError, PlayerSync, PlayerVersions, PlaylistOp, QueueContextWire,
    QueueEditOutcome, QueueOp, SearchPayload, SongStatsWire, Subscription,
};
use mineral_runtime::Spawner;
use mineral_stats::{Actor, BehaviorEvent};
use tokio::sync::oneshot::error::RecvError;
use tokio::sync::watch;

use super::wire::{edited_song_id, queue_context_from_wire, stats_queue_op};
use crate::config::ConfigHost;
use crate::library::{FavoriteError, PlaylistError};
use crate::player::{PlayerCommand, PlayerHandle};
use crate::reads::SourceReads;

/// 同一条 IPC 连接的请求和订阅共用一个连接 ID。
#[derive(Clone)]
pub(crate) struct ClientHandle {
    /// 播放控制和曲库读取。
    player: PlayerHandle,

    config: Arc<ConfigHost>,

    /// 终端上报按连接 ID 保存和清理。
    conn: u64,
}

impl ClientHandle {
    /// 保存队列时先向播放器取快照，持久化期间允许其他连接继续编辑队列。
    pub(crate) async fn playlist_operation(
        &self,
        op: PlaylistOp,
    ) -> Result<Result<Option<PlaylistId>, PlaylistError>, RecvError> {
        let library = self.player.library();
        Ok(match op {
            PlaylistOp::SaveQueue { .. } => {
                let songs = self.player.queue_songs().await?;
                library.playlist_operation(op, || songs).await
            }
            PlaylistOp::Rename { .. } | PlaylistOp::Delete { .. } => {
                library.playlist_operation(op, Vec::new).await
            }
        })
    }

    /// Queries devices on the dedicated audio thread.
    pub(crate) async fn audio_outputs(&self) -> Result<Vec<OutputDevice>, AudioError> {
        self.player.audio().output_devices().await
    }

    /// Applies the requested route and awaits successful stream creation.
    pub(crate) async fn set_audio_output(&self, target: OutputTarget) -> Result<(), AudioError> {
        self.player.audio().select_output(target).await
    }

    pub(crate) fn new(player: PlayerHandle, config: Arc<ConfigHost>, conn: u64) -> Self {
        Self {
            player,
            config,
            conn,
        }
    }

    pub(crate) fn spawner(&self) -> &Spawner {
        &self.player.inner.spawner
    }

    /// 切换一首歌的 love(♥)状态:本地 persist 事实来源必写 + 尽力镜像远端,返回切换后的新态。
    ///
    /// # Params:
    ///   - `song`: 目标歌曲(整首传入,server 顺手落 meta 供聚合视图重建)。
    ///
    /// # Return:
    ///   切换后的新 loved 状态。
    pub(crate) async fn toggle_love_async(&self, song: &Song) -> Result<bool, FavoriteError> {
        // 埋点在 toggle_favorite 单点(client / 脚本入口同享),此处只穿透 actor。
        self.player
            .library()
            .toggle_favorite(song, Actor::User)
            .await
    }

    /// 记一次连接拒绝(connection_rejects)。actor=System:daemon 主动拒外来连接,
    /// 非任何 user/script/cli 发起,归系统。
    ///
    /// # Params:
    ///   - `reason`: 拒绝原因(busy / 版本不匹配)
    pub(crate) fn record_connection_reject(&self, reason: mineral_stats::RejectReason) {
        self.player
            .record_behavior(Actor::System, BehaviorEvent::ConnectionReject { reason });
    }

    /// 记一次 client 连接生命周期(client_connections;断开时调,只记握手
    /// 完成的连接)。actor=User:连接由用户起的 client 发起。
    ///
    /// # Params:
    ///   - `client`: client 自报名(握手 `ClientInfo::name`)
    ///   - `duration_ms`: 连接存续时长
    ///   - `concurrent`: 建立时刻在线连接数(含自己)
    pub(crate) fn record_client_connection(
        &self,
        client: String,
        duration_ms: i64,
        concurrent: i64,
    ) {
        self.player.record_behavior(
            Actor::User,
            BehaviorEvent::ClientConnection {
                client,
                duration_ms,
                concurrent,
            },
        );
    }

    pub(crate) async fn queue_edit_async(
        &self,
        op: QueueOp,
    ) -> Result<QueueEditOutcome, RecvError> {
        let stats_op = stats_queue_op(&op);
        let song = edited_song_id(&op);
        self.player.queue_edit(op, stats_op, song).await
    }

    /// 读 per-song 持久值(serve 层处理 `StoreGet` 用)。未命中返回 `Nil`。
    ///
    /// # Params:
    ///   - `id`: 目标歌;其 namespace 决定 persist scope
    ///   - `key`: 开放键
    pub(crate) async fn store_get_async(
        &self,
        id: &SongId,
        key: &str,
    ) -> Result<mineral_protocol::StoreValue, crate::persistence::Error> {
        self.player
            .persist()
            .scope(id.namespace())
            .kv_get(id, key)
            .await
    }

    /// 写 per-song 持久值(serve 层处理 `StoreSet` 用);写成功推 `StoreChanged`。
    ///
    /// # Params:
    ///   - `id`: 目标歌
    ///   - `key`: 开放键(保留键拒写,错误冒泡给 client)
    ///   - `value`: 标量值(`Nil` 删除)
    pub(crate) async fn store_set_async(
        &self,
        id: &SongId,
        key: &str,
        value: &mineral_protocol::StoreValue,
    ) -> Result<(), crate::persistence::Error> {
        self.player
            .persist()
            .scope(id.namespace())
            .kv_set(id, key, value)
            .await?;
        self.player.notify().store_changed(id, key);
        Ok(())
    }

    /// 当前 daemon 服务能力，供查询与订阅重放使用。
    pub(crate) fn service_info(&self) -> mineral_protocol::ServiceInfo {
        self.config.service_info()
    }

    /// 新订阅和积压恢复都从当前快照开始，不触发远端刷新。
    pub(crate) async fn replay_frames(&self, category: Subscription) -> Vec<Event> {
        match category {
            Subscription::ServiceInfo => vec![Event::ServiceInfoChanged {
                info: self.service_info(),
            }],
            Subscription::Library => self.player.library().replay().await,
            _ => Vec::new(),
        }
    }

    /// 本连接断开的收尾(serve 层连接收尾调):移除其终端上报(全部离线时
    /// `terminal` 属性回 None)。
    pub(crate) fn connection_closed(&self) {
        self.player.clear_terminal_state(self.conn);
    }

    /// 查询一首歌的本地播放统计，转成 protocol DTO。
    ///
    /// 当前不采集该来源(`stats.level = off` / `exclude_sources` / stats.db 降级)时返回
    /// `None`，即使磁盘留有历史数据也不展示；启用采集但从未播放则返回零值。
    ///
    /// # Params:
    ///   - `id`: 目标歌曲 id；其 namespace 决定采集策略与 persist scope
    ///
    /// # Return:
    ///   当前采集可用时返回 [`mineral_protocol::SongStatsWire`]，否则返回 `None`
    pub(crate) async fn query_song_stats_async(
        &self,
        id: &SongId,
    ) -> Result<Option<mineral_protocol::SongStatsWire>, crate::error::SongStatsError> {
        if !self.player.inner.stats.records_plays_for(id.namespace()) {
            return Ok(None);
        }
        // complete/skip/listen/last 由 stats.db 聚合(全量窗口)；loved 是功能状态，仍读
        // mineral.db。启用采集但没有事实行时构造零值，让 0 与未采集的 None 保持可区分。
        let summary = self.player.inner.stats.store().song_summary(id).await?;
        let loved = self
            .player
            .persist()
            .scope(id.namespace())
            .is_loved(id)
            .await?;

        Ok(Some(match summary {
            Some(s) => SongStatsWire {
                play_count: u32::try_from(s.completed).unwrap_or(u32::MAX),
                skip_count: u32::try_from(s.skips).unwrap_or(u32::MAX),
                total_listen_ms: u64::try_from(s.listen_ms).unwrap_or(0),
                last_played_at: s.last_played_at,
                loved,
            },
            None => SongStatsWire {
                play_count: 0,
                skip_count: 0,
                total_listen_ms: 0,
                last_played_at: None,
                loved,
            },
        }))
    }
}

impl ClientHandle {
    pub(crate) async fn control(&self, command: PlayerCommand) -> Result<(), RecvError> {
        self.player.execute(command).await
    }

    /// 原子替换 queue 并起播 request-local target occurrence。
    ///
    /// # Params:
    ///   - `songs`: 新队列
    ///   - `target`: `songs` 内的 0-based queue index
    ///   - `context`: 队列语境(埋点 provenance)
    ///
    /// 内层结果保留队列校验错误，外层错误表示未收到播放器回执。
    pub(crate) async fn play_queue(
        &self,
        songs: Vec<Song>,
        target: usize,
        context: QueueContextWire,
    ) -> Result<Result<(), PlayQueueError>, RecvError> {
        self.player
            .play_queue(songs, target, queue_context_from_wire(context))
            .await
    }

    /// 保序插播整组歌曲，实际入队后只记一条操作统计；单首记录歌曲 ID，多首只记录数量。
    ///
    /// # Params:
    ///   - `songs`: 本次插播的整组歌曲，保留重复项
    ///   - `context`: 整组的来源语境
    pub(crate) async fn queue_insert_next(
        &self,
        songs: Vec<Song>,
        context: QueueContextWire,
    ) -> Result<(), RecvError> {
        self.player
            .queue_insert_next(songs, queue_context_from_wire(context))
            .await
    }

    /// 保序追加整组歌曲，实际入队后只记一条操作统计；单首记录歌曲 ID，多首只记录数量。
    ///
    /// # Params:
    ///   - `songs`: 本次追加的整组歌曲，保留重复项
    ///   - `context`: 整组的来源语境
    pub(crate) async fn queue_append(
        &self,
        songs: Vec<Song>,
        context: QueueContextWire,
    ) -> Result<(), RecvError> {
        self.player
            .queue_append(songs, queue_context_from_wire(context))
            .await
    }

    /// 全部已注册 channel 的能力声明。
    pub(crate) fn channel_caps(&self) -> Vec<(SourceKind, ChannelCaps)> {
        self.player.channel_caps()
    }

    /// 版本门控的播放状态同步。
    ///
    /// # Params:
    ///   - `known`: client 已持有的版本号(0 = 一无所有)
    pub(crate) async fn player_sync(&self, known: PlayerVersions) -> Result<PlayerSync, RecvError> {
        self.player.player_sync(known).await
    }

    /// 播放状态变更订阅端。
    pub(crate) fn state_changes(&self) -> watch::Receiver<Revision> {
        self.player.state_changes()
    }

    pub(crate) fn reads(&self) -> &SourceReads {
        self.player.library().reads()
    }

    pub(crate) fn record_search_result(
        &self,
        source: SourceKind,
        kind: SearchKind,
        query: &str,
        batch: u64,
        payload: &SearchPayload,
    ) {
        self.player
            .record_search_result(source, kind, query, batch, payload);
    }

    pub(crate) fn refresh_collections(&self, scope: &RefreshScope) {
        self.player.library().refresh_collections(scope);
    }

    /// 上报终端 UI 状态。
    ///
    /// # Params:
    ///   - `rows`: 终端行数
    ///   - `cols`: 终端列数
    ///   - `fullscreen`: 是否全屏播放态
    ///   - `focused`: 终端是否持有焦点
    pub(crate) fn report_terminal_state(
        &self,
        rows: u16,
        cols: u16,
        fullscreen: bool,
        focused: bool,
    ) {
        let toggled = self.player.set_terminal_state(
            self.conn,
            crate::props::TerminalReport {
                rows,
                cols,
                fullscreen,
                focused,
            },
        );
        // 埋点:全屏切换(fullscreen_changes;仅在相对前态翻转时,滤掉每 tick 的等值上报)。
        if let Some(fullscreen) = toggled {
            self.player
                .record_behavior(Actor::User, BehaviorEvent::FullscreenChange { fullscreen });
        }
    }
}
