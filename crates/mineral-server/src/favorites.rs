//! 本地收藏的读改写与发布共用一把锁。远端拉取和镜像在锁外进行；
//! 导入只补充新收藏，并排除拉取期间用户取消的歌曲。

use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures_util::stream;
use futures_util::{FutureExt, StreamExt};
use mineral_channel_core::MusicChannel;
use mineral_model::{CachePolicy, Song, SongId, SourceKind};
use mineral_protocol::LibraryEvent;
use mineral_stats::{Actor, BehaviorEvent, LoveOrigin, StatsEvent};
use rustc_hash::{FxHashMap, FxHashSet};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio_util::sync::CancellationToken;

use crate::library::Library;
use crate::persistence::Error as StoreError;

/// Failure to persist an authoritative local favorite transition.
#[derive(Debug, thiserror::Error)]
pub(crate) enum FavoriteError {
    /// The local favorite store failed.
    #[error("favorite storage failed")]
    Store(#[from] StoreError),

    /// The read-then-write toggle produced no transition.
    #[error("favorite toggle did not change state")]
    NoTransition,
}

/// 收藏元数据回填。多个来源先后导入时，正在运行的 worker 会合并后续扫描请求。
pub(crate) struct Backfill {
    running: AtomicBool,

    pending: AtomicBool,

    /// 每次 `songs_detail` 调用处理的歌曲数上限。
    chunk_size: usize,

    /// 并行 `songs_detail` 调用数上限。
    max_concurrent: usize,
}

impl Backfill {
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

impl Library {
    /// 仅在本地收藏状态变化时发布、记统计并尝试同步远端。
    pub(crate) async fn set_favorite(
        &self,
        id: &SongId,
        loved: bool,
        actor: Actor,
    ) -> Result<(), StoreError> {
        let ns = id.namespace();
        let changed = {
            let mut imports = self.inner.favorites_lock.lock().await;
            let changed = self.inner.persist.scope(ns).set_loved(id, loved).await?;
            // 本地尚无这首歌时，显式取消仍须阻止在途导入。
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
        self.record_love_change(id, loved, actor, LoveOrigin::User);
        // 脚本和 CLI 只传歌曲身份，缺少元数据的收藏在后台补齐后进入聚合歌单。
        if loved {
            self.spawn_meta_backfill();
        }
        self.refresh_aggregate_favorites().await;
        self.mirror_remote_favorite(id, loved).await;
        Ok(())
    }

    /// love 变更的埋点出口(显式设值 / 翻转共用);远端镜像结果未回传到此入口,
    /// 因此 `remote_mirror` 记为 `None`。
    fn record_love_change(&self, id: &SongId, loved: bool, actor: Actor, origin: LoveOrigin) {
        self.inner.stats.event(StatsEvent::Behavior {
            actor,
            event: BehaviorEvent::LoveChange {
                song: id.clone(),
                loved,
                origin,
                remote_mirror: None,
            },
        });
    }

    /// 原子切换本地收藏并返回新状态。元数据写入或远端镜像失败不影响收藏结果。
    pub(crate) async fn toggle_favorite(
        &self,
        song: &Song,
        actor: Actor,
    ) -> Result<bool, FavoriteError> {
        let ns = song.id.namespace();
        let new = {
            let mut imports = self.inner.favorites_lock.lock().await;
            let scope = self.inner.persist.scope(ns);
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
        self.record_love_change(&song.id, new, actor, LoveOrigin::User);
        self.refresh_aggregate_favorites().await;
        self.mirror_remote_favorite(&song.id, new).await;
        Ok(new)
    }

    /// daemon 启动和用户刷新歌单目录时，从各来源导入收藏。
    pub(crate) fn sync_all_favorites(&self, generation: &CancellationToken) {
        for channel in self.reads().channels() {
            let library = self.clone();
            let channel = Arc::clone(channel);
            let generation = generation.clone();
            tokio::spawn(async move {
                library.sync_favorites(channel.as_ref(), &generation).await;
            });
        }
    }

    /// 先发布本地收藏，再从远端补充新增项。拉取期间的本地取消优先。
    pub(crate) async fn sync_favorites(
        &self,
        channel: &dyn MusicChannel,
        generation: &CancellationToken,
    ) {
        let source = channel.source();
        let (before, removals) = {
            let mut imports = self.inner.favorites_lock.lock().await;
            let Some(ids) = self.load_favorited_ids(source).await else {
                return;
            };
            if generation.is_cancelled() {
                return;
            }
            self.emit_favorited_ids(source, ids.clone());
            (ids, imports.watch_removals())
        };
        let mut remote = match generation
            .run_until_cancelled(channel.liked_song_ids())
            .await
        {
            Some(Ok(remote)) => remote,
            Some(Err(e)) => {
                mineral_log::debug!(
                    target: "favorites",
                    source = source.name(),
                    error = mineral_log::chain(&e),
                    "无远端红心可导入(不支持 / 未登录 / 失败)"
                );
                return;
            }
            None => return,
        };
        let imported = {
            let _guard = self.inner.favorites_lock.lock().await;
            filter_import(&mut remote, &before, removals);
            if generation.is_cancelled() || remote.is_empty() {
                return;
            }
            let imported = match self.inner.persist.import_favorites(&remote).await {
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
            self.record_love_change(id, true, Actor::System, LoveOrigin::Import);
        }
        self.refresh_aggregate_favorites().await;
        self.spawn_meta_backfill();
    }

    /// 后台扫描缺少元数据的收藏。扫描期间又有导入时，当前 worker 完成后再扫一轮。
    pub(crate) fn spawn_meta_backfill(&self) {
        self.inner.backfill.pending.store(true, Ordering::SeqCst);
        if self.inner.backfill.running.swap(true, Ordering::SeqCst) {
            return; // 已有 worker;它会看到 pending 再扫一轮
        }
        let library = self.clone();
        tokio::spawn(async move {
            let backfill = &library.inner.backfill;
            loop {
                backfill.pending.store(false, Ordering::SeqCst);
                library.run_meta_backfill().await;
                backfill.running.store(false, Ordering::SeqCst);
                // 收尾后若又有 pending,重新抢占续跑;抢不到(别的触发已接手)就退,避免双 worker。
                if !backfill.pending.load(Ordering::SeqCst)
                    || backfill.running.swap(true, Ordering::SeqCst)
                {
                    break;
                }
            }
        });
    }

    /// 按歌曲来源分批读取详情，每批写入后重建聚合收藏。
    async fn run_meta_backfill(&self) {
        let missing = match self.inner.persist.missing_meta_loved_ids().await {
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
            let Some(channel) = self.reads().channel_for(source) else {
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
        let stream = stream::iter(futures).buffer_unordered(max_concurrent);
        let mut stream = pin!(stream);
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
                    .inner
                    .persist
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
            // 每补完一块就更新聚合收藏。
            self.refresh_aggregate_favorites().await;
        }
    }

    /// 本地写入完成后尝试镜像到来源账号，网络请求期间不占用收藏锁。
    async fn mirror_remote_favorite(&self, id: &SongId, loved: bool) {
        let ns = id.namespace();
        if let Some(channel) = self.reads().channel_for(ns)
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
        match self.inner.persist.scope(source).loved_ids().await {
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

    fn emit_favorited_ids(&self, source: SourceKind, ids: FxHashSet<SongId>) {
        self.inner
            .notify
            .library_event(LibraryEvent::LikedSongIdsFetched { source, ids });
    }

    /// 订阅重放时从本地读取各注册来源的收藏。
    pub(crate) async fn favorited_ids_by_source(&self) -> Vec<(SourceKind, FxHashSet<SongId>)> {
        let mut out = Vec::with_capacity(self.reads().channels().len());
        for channel in self.reads().channels() {
            let source = channel.source();
            if let Some(ids) = self.load_favorited_ids(source).await {
                out.push((source, ids));
            }
        }
        out
    }

    /// 调用方持有收藏锁，确保读取和发布之间没有另一笔收藏写入。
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
