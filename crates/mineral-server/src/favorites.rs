//! favorite(♥)编排:本地 persist 是事实来源,channel 只做可选远端镜像 / 导入。
//!
//! 三条路径:toggle(锁内读改写+推,镜像锁外)、set(显式设值,同上)、sync(先推本地 canonical,
//! 锁外拉远端红心,锁内 add-only 导入+推)。本地为准:远端只进不出——导入从不删本地独有的收藏,
//! 取消收藏只由本地 toggle/set 触发。
//!
//! 串行:所有 persist 读改写 + canonical 推送都在 [`Inner::favorites_lock`](crate::player) 内,
//! 让 toggle 与并发的 sync 互斥(否则陈旧远端快照会复活刚取消的收藏、或乐观收藏被整源
//! 桶替换清掉);远端网络调用(镜像 / fetch)一律在锁外,不阻塞其它收藏操作。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures_util::{FutureExt, StreamExt};
use mineral_channel_core::MusicChannel;
use mineral_channel_mineral::favorites_playlist_id;
use mineral_model::{CachePolicy, Song, SongId, SourceKind};
use mineral_task::{ChannelFetchKind, Priority, TaskEvent, TaskKind};
use rustc_hash::{FxHashMap, FxHashSet};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::player::PlayerCore;

/// Failure to persist an authoritative local favorite transition.
#[derive(Debug, thiserror::Error)]
pub(crate) enum FavoriteError {
    /// The local favorite store failed.
    #[error("favorite storage failed")]
    Store(#[from] crate::persistence::Error),

    /// The read-then-write toggle produced no transition.
    #[error("favorite toggle did not change state")]
    NoTransition,
}

/// 聚合收藏补 meta 后台任务的状态 + 节流旋钮。
///
/// 状态是单飞用的两个 atomic:`running` 保证同时只一个 worker;`pending` 让"worker 运行中又被
/// 触发"不丢——收尾看到它再扫一轮(coalesce sync 分源晚到的那批导入)。旋钮由 config 注入。
pub(crate) struct Backfill {
    /// 单飞闸:`true` = 已有 worker 在跑。
    running: AtomicBool,

    /// 待办标志:运行中被再次触发时置位,worker 收尾据此决定是否再扫一轮。
    pending: AtomicBool,

    /// 每次 `songs_detail` 调用处理的 id 数(刷新粒度 + 限住单次调用时长)。
    chunk_size: usize,

    /// 并行 `songs_detail` 调用数上限(并发即节流)。
    max_concurrent: usize,
}

impl Backfill {
    /// 新建:旋钮由 `sources.mineral.backfill` 注入,状态置初值(未在跑、无待办)。
    ///
    /// # Params:
    ///   - `chunk_size`: 每次 `songs_detail` 调用处理的 id 数
    ///   - `max_concurrent`: 并行 `songs_detail` 调用数上限
    ///
    /// # Return:
    ///   初值 [`Backfill`]。
    pub(crate) fn new(chunk_size: usize, max_concurrent: usize) -> Self {
        Self {
            running: AtomicBool::new(false),
            pending: AtomicBool::new(false),
            chunk_size,
            max_concurrent,
        }
    }
}

/// 拉取期间先收藏再取消的歌，在前后两份快照里都不存在。
/// 每次拉取只接收自己开始之后的取消，结束时随接收端一起丢弃。
#[derive(Default)]
pub(crate) struct FavoriteImports {
    pending: Vec<UnboundedSender<SongId>>,
}

impl FavoriteImports {
    fn watch_removals(&mut self) -> UnboundedReceiver<SongId> {
        let (tx, rx) = unbounded_channel();
        self.pending.retain(|tx| !tx.is_closed());
        self.pending.push(tx);
        rx
    }

    fn removed(&mut self, id: &SongId) {
        self.pending.retain(|tx| tx.send(id.clone()).is_ok());
    }
}

fn filter_import(
    remote: &mut FxHashSet<SongId>,
    before: &FxHashSet<SongId>,
    mut removals: UnboundedReceiver<SongId>,
) {
    remote.retain(|id| !before.contains(id));
    while let Ok(id) = removals.try_recv() {
        remote.remove(&id);
    }
}

impl PlayerCore {
    /// 设/取消一首歌的收藏(♥)为显式值:锁内**写 persist(事实来源,所有源通用)+ 推 canonical**,
    /// 锁外尽力镜像远端(+ 记 love_changes;采集在此单点,client / 脚本入口同享)。
    ///
    /// # Params:
    ///   - `id`: 目标歌曲;namespace 决定 persist scope 与远端 channel。
    ///   - `loved`: `true` 收藏、`false` 取消。
    ///   - `actor`: 发起方(界面 / 脚本 / CLI)。
    pub(crate) async fn set_favorite(
        &self,
        id: &SongId,
        loved: bool,
        actor: mineral_stats::Actor,
    ) -> Result<(), crate::persistence::Error> {
        let ns = id.namespace();
        let changed = {
            let mut imports = self.inner.favorites_lock.lock().await;
            let changed = self.persist().scope(ns).set_loved(id, loved).await?;
            if !loved {
                imports.removed(id);
            }
            if changed {
                self.push_current_favorited_ids(ns).await;
            }
            changed
        };
        if !changed {
            return Ok(());
        }
        self.record_love_change(id, loved, actor, mineral_stats::LoveOrigin::User);
        // script/CLI love 只握 id(不像 TUI toggle 自带整首 Song):触发后台补 meta,让缺 meta
        // 的这首(及其它待补的)渐进进聚合视图。取消收藏无需 meta。
        if loved {
            self.spawn_meta_backfill();
        }
        self.refresh_aggregate_favorites().await;
        self.mirror_remote_favorite(id, loved).await;
        Ok(())
    }

    /// love 变更的埋点出口(显式设值 / 翻转共用);远端镜像结果未回传到此入口,
    /// 因此 `remote_mirror` 记为 `None`。
    fn record_love_change(
        &self,
        id: &SongId,
        loved: bool,
        actor: mineral_stats::Actor,
        origin: mineral_stats::LoveOrigin,
    ) {
        self.record_behavior(
            actor,
            mineral_stats::BehaviorEvent::LoveChange {
                song: id.clone(),
                loved,
                origin,
                remote_mirror: None,
            },
        );
    }

    /// 切换一首歌的收藏(♥):锁内**读当前态 → 翻转 → 写 persist → 推 canonical**(原子,防与
    /// sync 交错),锁外尽力镜像远端。
    ///
    /// 携带整首 [`Song`]:落 love 的同时顺手 `upsert_meta`,跨源聚合视图(全源收藏)才能
    /// 离线重建歌名 / 艺人。meta 写失败只 warn 不阻断——love 是主操作,meta 是装饰。
    ///
    /// # Params:
    ///   - `song`: 目标歌曲(id 的 namespace 决定 persist scope 与远端 channel)。
    ///   - `actor`: 发起方(界面 / 脚本 / CLI)。
    ///
    /// # Return:
    ///   切换后的新 loved 态。
    pub(crate) async fn toggle_favorite(
        &self,
        song: &Song,
        actor: mineral_stats::Actor,
    ) -> Result<bool, FavoriteError> {
        let ns = song.id.namespace();
        let new = {
            let mut imports = self.inner.favorites_lock.lock().await;
            let scope = self.persist().scope(ns);
            if let Err(e) = scope.upsert_meta(song).await {
                mineral_log::warn!(
                    target: "favorites",
                    song = song.id.value(),
                    error = mineral_log::chain(&e),
                    "收藏顺手写 meta 失败(love 照常)"
                );
            }
            let new = !scope.is_loved(&song.id).await?;
            let changed = scope.set_loved(&song.id, new).await?;
            if !changed {
                return Err(FavoriteError::NoTransition);
            }
            if !new {
                imports.removed(&song.id);
            }
            self.push_current_favorited_ids(ns).await;
            new
        };
        self.record_love_change(&song.id, new, actor, mineral_stats::LoveOrigin::User);
        self.refresh_aggregate_favorites().await;
        self.mirror_remote_favorite(&song.id, new).await;
        Ok(new)
    }

    /// daemon 启动和用户刷新歌单目录时，从各来源导入收藏。
    pub(crate) fn sync_all_favorites(&self) {
        for channel in self.channels() {
            let player = self.clone();
            let channel = Arc::clone(channel);
            tokio::spawn(async move {
                player.sync_favorites(channel.as_ref()).await;
            });
        }
    }

    /// 先发布本地收藏，再从远端补充新增项。拉取期间的本地取消优先。
    pub(crate) async fn sync_favorites(&self, channel: &dyn MusicChannel) {
        let source = channel.source();
        let (before, removals) = {
            let mut imports = self.inner.favorites_lock.lock().await;
            let Some(ids) = self.load_favorited_ids(source).await else {
                return;
            };
            self.emit_favorited_ids(source, ids.clone());
            (ids, imports.watch_removals())
        };
        let mut remote = match channel.liked_song_ids().await {
            Ok(remote) => remote,
            Err(e) => {
                mineral_log::debug!(
                    target: "favorites",
                    source = source.name(),
                    error = mineral_log::chain(&e),
                    "无远端红心可导入(不支持 / 未登录 / 失败)"
                );
                return;
            }
        };
        let imported = {
            let _guard = self.inner.favorites_lock.lock().await;
            filter_import(&mut remote, &before, removals);
            if remote.is_empty() {
                return;
            }
            let imported = match self.persist().import_favorites(&remote).await {
                Ok(imported) => imported,
                Err(e) => {
                    mineral_log::warn!(
                        target: "favorites",
                        source = source.name(),
                        error = mineral_log::chain(&e),
                        "远端红心 batch 导入 persist 失败"
                    );
                    return;
                }
            };
            if imported.is_empty() {
                return;
            }
            self.push_current_favorited_ids(source).await;
            imported
        };
        for id in &imported {
            self.record_love_change(
                id,
                /*loved*/ true,
                mineral_stats::Actor::System,
                mineral_stats::LoveOrigin::Import,
            );
        }
        self.refresh_aggregate_favorites().await;
        self.spawn_meta_backfill();
    }

    /// 收藏集变化后重合成聚合歌单(mineral 源)并重推
    pub(crate) async fn refresh_aggregate_favorites(&self) {
        if self.channel_for(SourceKind::MINERAL).is_none() {
            return;
        }
        let _rebuild = self.inner.aggregate_rebuild.lock().await;
        let lists = self.submit_my_playlists(SourceKind::MINERAL);
        let detail = self.inner.scheduler.submit(
            TaskKind::ChannelFetch(ChannelFetchKind::PlaylistDetail {
                id: favorites_playlist_id(),
            }),
            Priority::User,
        );
        lists.done().await;
        detail.done().await;
    }

    /// 触发后台补 meta(单飞):sync 导入的红心先只有 id,后台扫全部缺 meta 的 loved 歌,逐源
    /// 分块拉 `songs_detail` 回填 persist,渐进填满聚合面。已有 worker 在跑则只置 `pending`,由它
    /// 收尾再扫一轮(coalesce sync 分源晚到的导入)。fire-and-forget,daemon 退出随 runtime 收。
    pub(crate) fn spawn_meta_backfill(&self) {
        self.inner.backfill.pending.store(true, Ordering::SeqCst);
        if self.inner.backfill.running.swap(true, Ordering::SeqCst) {
            return; // 已有 worker;它会看到 pending 再扫一轮
        }
        let player = self.clone();
        tokio::spawn(async move {
            loop {
                player.inner.backfill.pending.store(false, Ordering::SeqCst);
                player.run_meta_backfill().await;
                player.inner.backfill.running.store(false, Ordering::SeqCst);
                // 收尾后若又有 pending,重新抢占续跑;抢不到(别的触发已接手)就退,避免双 worker。
                if !player.inner.backfill.pending.load(Ordering::SeqCst)
                    || player.inner.backfill.running.swap(true, Ordering::SeqCst)
                {
                    break;
                }
            }
        });
    }

    /// 扫一遍缺 meta 的 loved 歌,逐源分块拉 `songs_detail` 回填 persist,每块补完刷一次聚合面
    /// (渐进填充)。**source-neutral**:按各歌 namespace 走各自 channel、`buffer_unordered` 限并发,
    /// 不假设 `songs_detail` 是批量还是逐个。best-effort:无该源 channel / 不支持 / 失败都只 debug。
    async fn run_meta_backfill(&self) {
        let missing = match self.persist().missing_meta_loved_ids().await {
            Ok(ids) => ids,
            Err(e) => {
                mineral_log::debug!(
                    target: "favorites",
                    error = mineral_log::chain(&e),
                    "查缺 meta 收藏失败,跳过补全"
                );
                return;
            }
        };
        if missing.is_empty() {
            return;
        }
        // 逐源分组 → 每源分块 → 拼 (channel, chunk) 作业列表。
        let mut by_source = FxHashMap::<SourceKind, Vec<SongId>>::default();
        for id in missing {
            by_source.entry(id.namespace()).or_default().push(id);
        }
        let chunk_size = self.inner.backfill.chunk_size.max(1);
        let mut jobs = Vec::<(Arc<dyn MusicChannel>, Vec<SongId>)>::new();
        for (source, ids) in by_source {
            let Some(channel) = self.channel_for(source) else {
                continue;
            };
            for chunk in ids.chunks(chunk_size) {
                jobs.push((Arc::clone(channel), chunk.to_vec()));
            }
        }
        let max_concurrent = self.inner.backfill.max_concurrent.max(1);
        // 在迭代器上把每块 map 成 `boxed` future,再交给 stream::iter/buffer_unordered——直接在
        // stream 上 map 捕获 `Arc<dyn MusicChannel>` 会撞 HRTB lifetime 推断(闭包不够泛型)。
        let futures = jobs
            .into_iter()
            .map(|(channel, chunk)| {
                async move { channel.songs_detail(&chunk, CachePolicy::UseCache).await }.boxed()
            })
            .collect::<Vec<_>>();
        let stream = futures_util::stream::iter(futures).buffer_unordered(max_concurrent);
        let mut stream = std::pin::pin!(stream);
        while let Some(result) = stream.next().await {
            let songs = match result {
                Ok(songs) => songs,
                Err(e) => {
                    mineral_log::debug!(
                        target: "favorites",
                        error = mineral_log::chain(&e),
                        "补 meta 拉 detail 失败,跳过该块"
                    );
                    continue;
                }
            };
            if songs.is_empty() {
                continue;
            }
            for song in &songs {
                if let Err(e) = self
                    .persist()
                    .scope(song.id.namespace())
                    .upsert_meta(song)
                    .await
                {
                    mineral_log::debug!(
                        target: "favorites",
                        song = song.id.value(),
                        error = mineral_log::chain(&e),
                        "补 meta 写入失败"
                    );
                }
            }
            // 补完一块就刷聚合面,渐进填充(而非全补完才一次性出现)。
            self.refresh_aggregate_favorites().await;
        }
    }

    /// 远端镜像(best-effort,**锁外**):把新态同步到该源远端(如网易云红心)。无该源 channel /
    /// 不支持 / 未登录 / 网络失败都无害——本地已写。
    async fn mirror_remote_favorite(&self, id: &SongId, loved: bool) {
        let ns = id.namespace();
        if let Some(channel) = self.channel_for(ns)
            && let Err(e) = channel.set_loved(id, loved).await
        {
            mineral_log::debug!(
                target: "favorites",
                source = ns.name(),
                song = id.value(),
                error = mineral_log::chain(&e),
                "远端 favorite 镜像不可用(本地已写)"
            );
        }
    }

    /// 读取失败时跳过本次发布，保留客户端上一次确认的收藏。
    async fn load_favorited_ids(&self, source: SourceKind) -> Option<FxHashSet<SongId>> {
        match self.persist().scope(source).loved_ids().await {
            Ok(ids) => Some(ids),
            Err(e) => {
                mineral_log::warn!(
                    target: "favorites",
                    source = source.name(),
                    error = mineral_log::chain(&e),
                    "读 persist favorited 集失败"
                );
                None
            }
        }
    }

    /// 把给定 favorited 集经 event hub 推给订阅 client(供 client 装饰)。
    fn emit_favorited_ids(&self, source: SourceKind, ids: FxHashSet<SongId>) {
        self.notify()
            .task_event(TaskEvent::LikedSongIdsFetched { source, ids });
    }

    /// 各已注册 source 的 canonical 收藏集(persist 现读)。握手重放用:
    /// 新订阅 client 先拿当前状态,再进实时流。
    pub(crate) async fn favorited_ids_by_source(&self) -> Vec<(SourceKind, FxHashSet<SongId>)> {
        let sources = self
            .channels()
            .iter()
            .map(|ch| ch.source())
            .collect::<Vec<SourceKind>>();
        let mut out = Vec::with_capacity(sources.len());
        for source in sources {
            if let Some(ids) = self.load_favorited_ids(source).await {
                out.push((source, ids));
            }
        }
        out
    }

    /// 读 persist canonical + 推。**调用方须持 [`Inner::favorites_lock`](crate::player)**,
    /// 保证推出的集与刚写入的 persist 一致。
    async fn push_current_favorited_ids(&self, source: SourceKind) {
        if let Some(ids) = self.load_favorited_ids(source).await {
            self.emit_favorited_ids(source, ids);
        }
    }
}

#[cfg(test)]
mod tests {
    use mineral_model::{SongId, SourceKind};
    use rustc_hash::FxHashSet;

    use super::{FavoriteImports, filter_import};

    /// 造一个 NETEASE namespace 的 SongId。
    fn nid(v: &str) -> SongId {
        SongId::new(SourceKind::NETEASE, v)
    }

    /// 排除原有收藏和拉取期间显式取消的歌曲，只保留新增候选。
    #[test]
    fn should_import_skips_removed_during_fetch() {
        let a = nid("A");
        let b = nid("B");
        let c = nid("C");
        let mut imports = FavoriteImports::default();
        let before = FxHashSet::from_iter([a.clone()]);
        let removals = imports.watch_removals();
        imports.removed(&c);
        let mut remote = FxHashSet::from_iter([a, b.clone(), c]);
        filter_import(&mut remote, &before, removals);
        assert_eq!(remote, FxHashSet::from_iter([b]));
    }
}
