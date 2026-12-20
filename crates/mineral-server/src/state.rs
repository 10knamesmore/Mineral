//! 服务端持有的「播放上下文」内部状态。[`crate::player::PlayerCore`] 用 `Mutex<State>` 包它,
//! 队列计算([`crate::queue`])与播放模式切换直接读写其字段。

use std::sync::Arc;

use mineral_common::revision::Revision;
use mineral_model::{Envelope, Lyrics, PlaybackMediaInfo, Song, SongId};
use mineral_playback::DirectMedia;
use mineral_protocol::{
    AdvanceKind, CurrentSync, PlayCursor, PlayMode, PlaybackOrigin, PlayerSync, PlayerVersions,
};
use mineral_stats::QueueContext;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::gapless::PrefetchState;
use crate::playback_instance::{PlaybackInstanceId, PlaybackSlot};
use crate::queue::{self, Entry, Queue, next_in_queue};

/// 播放状态变更发布器:一次操作的队列、游标和当前曲一起发布。
///
/// 只发布单调 generation。每个订阅者被唤醒后按自己的已知版本读取状态,
/// 仅克隆版本不一致的重段。
pub(crate) struct StatePublisher {
    /// 最新修订；订阅者等待变更后读取业务快照。
    tx: watch::Sender<Revision>,
}

impl StatePublisher {
    /// 创建发布器与订阅端。
    pub(crate) fn new() -> (Arc<Self>, watch::Receiver<Revision>) {
        let (tx, rx) = watch::channel(Revision::default());
        (Arc::new(Self { tx }), rx)
    }

    /// 发布一次变更(无订阅者时静默)。
    fn publish(&self) {
        self.tx.send_modify(|revision| *revision = revision.next());
    }
}

/// 一次队列编辑前的队列全貌,供撤销还原。
///
/// 只回滚队列结构,**不回滚播放**:撤销一次「删在播曲」后,那首歌回到队列里、游标从悬空
/// 变回附着,但它自始至终没有断过声。
pub(crate) struct QueueSnapshot {
    /// 编辑前的队列。
    pub(crate) queue: Queue,

    /// 编辑前的 shuffle 原序。
    pub(crate) original_queue: Option<Queue>,

    /// 编辑前的游标。
    pub(crate) cursor: PlayCursor,
}

/// 播放上下文。字段对 crate 内开放(队列计算 / 模式切换 / 播放编排直接读写)。
pub(crate) struct State {
    /// 当前在播的歌。
    pub(crate) current_song: Option<Song>,

    /// Active current playback attempt and its cancellation root.
    pub(crate) current_slot: Option<PlaybackSlot>,

    /// Final facts of the decoder input currently submitted to audio.
    pub(crate) media_info: Option<PlaybackMediaInfo>,

    /// Optional direct capability associated with the current opened media.
    pub(crate) direct_media: Option<DirectMedia>,

    /// 已提交音频的来源；媒体打开前未知。
    pub(crate) play_origin: Option<PlaybackOrigin>,

    /// 当前队列的语境(来自搜索 / 歌单 / 专辑 / 艺人 / 手动;atomic `play_queue` 时写入)。
    /// 埋点 provenance:随该队列每个起播继承进 plays 的 context 列。
    pub(crate) queue_context: QueueContext,

    /// 当前队列(顺序模式 = 原序;shuffle 模式 = 洗过)。
    pub(crate) queue: Queue,

    /// 当前歌在 `queue` 中的位置(悬空态见 [`PlayCursor::Detached`])。
    pub(crate) cursor: PlayCursor,

    /// shuffle 切换前的原始顺序,关 shuffle 时还原用;非 shuffle 模式下为 `None`。
    pub(crate) original_queue: Option<Queue>,

    /// 上一次队列编辑前的快照,供撤销。单级:撤销后即清空,不支持连撤与重做。
    pub(crate) queue_undo: Option<QueueSnapshot>,

    /// 当前播放模式(顺序 / 单曲 / 列表循环 / shuffle)。
    pub(crate) play_mode: PlayMode,

    /// 当前曲的进入档位, 恒指向 `current_song`
    pub(crate) advance: Option<AdvanceKind>,

    /// Exclusive lifecycle of the next-song preparation attempt.
    pub(crate) prefetch: PrefetchState,

    /// 本预取窗口内被 hook 否决(`Skip`)的队列**下标**:`next_index` 预测/推进时越过,
    /// 队列本身不动。按下标记(与推进「以下标为真相」同条,重复曲互不吸附);任何队列
    /// 变更/切歌/边界消费都清空,故下标不会陈旧。生命周期整族挂靠预取簿记
    /// (见 [`Self::invalidate_prefetch`])。
    pub(crate) prefetch_vetoed: Vec<usize>,

    /// queue + original_queue 的修订；变更经 [`Self::bump_queue`] 推进，
    /// [`Self::sync`] 据此决定是否附带 queue 重段。
    pub(crate) queue_version: Revision,

    /// current_song / media facts / lyrics 的版本号,语义同 `queue_version`。
    pub(crate) current_version: Revision,

    /// 变更发布器(单测的 `State::empty` 为 `None`)。
    pub(crate) publisher: Option<Arc<StatePublisher>>,

    /// 最后提交的会话保存。后一次保存等待它完成，顺序与状态修改一致。
    pub(crate) session_save: Option<JoinHandle<()>>,
}

impl State {
    /// 空 State,所有字段取默认/空值。
    pub(crate) fn empty() -> Self {
        Self {
            current_song: None,
            current_slot: None,
            media_info: None,
            direct_media: None,
            play_origin: None,
            advance: None,
            queue_context: QueueContext::Unknown,
            queue: Vec::new(),
            cursor: PlayCursor::default(),
            queue_undo: None,
            original_queue: None,
            play_mode: PlayMode::default(),
            prefetch: PrefetchState::default(),
            prefetch_vetoed: Vec::new(),
            queue_version: Revision::default(),
            current_version: Revision::default(),
            publisher: None,
            session_save: None,
        }
    }

    pub(crate) fn queue_songs(&self) -> Vec<Song> {
        queue::songs(&self.queue)
    }

    pub(crate) fn current_entry(&self) -> Option<&Arc<Entry>> {
        self.cursor.queue_index().and_then(|i| self.queue.get(i))
    }

    /// 单曲点播也允许播放队列外的歌，此时保留游标，不消费该位置的插播来源。
    pub(crate) fn take_play_context(&self, id: &SongId) -> QueueContext {
        self.current_entry()
            .filter(|entry| entry.song.id == *id)
            .and_then(|entry| entry.take_context())
            .map_or_else(|| self.queue_context.clone(), |context| (*context).clone())
    }

    /// 作废 gapless 预取簿记三件套(预排曲 / 预拉标记 / 否决集),让 `check_prefetch`
    /// 在下个 tick 按当前队列重排。队列变更 / 插播 / 追加 / 切歌等改变「下一首」预测
    /// 的地方调用;引擎里可能已建的 next 槽由调用方另行 `audio.clear_next()`。
    pub(crate) fn invalidate_prefetch(&mut self) {
        drop(self.prefetch.invalidate());
        self.prefetch_vetoed.clear();
    }

    /// 编辑后清除旧下标上的否决记录。只有下一条目发生变化时才撤销预排，
    /// 这样删掉正在播放的条目仍能无缝接续。
    pub(crate) fn revalidate_prefetch_after_edit(&mut self, previous: Option<&Arc<Entry>>) -> bool {
        self.prefetch_vetoed.clear();
        if self.prefetch.slot().is_none() {
            return false;
        }
        if let (Some(previous), Some(next)) = (previous, next_in_queue(self))
            && Arc::ptr_eq(previous, next)
        {
            return false;
        }
        drop(self.prefetch.invalidate());
        true
    }

    /// 停播后仍可保留歌曲信息，但歌词和包络只随当前播放实例提供。
    pub(crate) fn current_playback(&self) -> Option<&PlaybackSlot> {
        let song = self.current_song.as_ref()?;
        self.current_slot
            .as_ref()
            .filter(|slot| slot.song_id == song.id)
    }

    /// 版本门控同步:轻段恒出,重段仅在 `known` 落后于本端版本时 clone 附带。
    ///
    /// 与版本号读取在同一把锁内(caller 持锁调用),无「版本与数据错位」竞态。
    ///
    /// # Params:
    ///   - `known`: client 已持有的修订，`None` 表示尚未收到
    ///
    /// # Return:
    ///   组装好的 [`PlayerSync`]。
    pub(crate) fn sync(&self, known: PlayerVersions) -> PlayerSync {
        let queue = (known.queue != Some(self.queue_version)).then(|| self.queue_songs());
        let current = (known.current != Some(self.current_version)).then(|| {
            let slot = self.current_playback();
            let (current_lyrics, current_lyrics_song_id) = slot
                .and_then(|slot| Some((slot.lyrics.as_deref()?.clone(), slot.song_id.clone())))
                .unzip();
            CurrentSync {
                current_song: self.current_song.clone(),
                direct_media: self.direct_media.clone(),
                media_info: self.media_info.clone(),
                current_lyrics,
                current_lyrics_song_id,
                current_envelope: slot.and_then(|slot| slot.envelope.clone()),
                advance: self.advance,
            }
        });
        PlayerSync {
            versions: PlayerVersions {
                queue: Some(self.queue_version),
                current: Some(self.current_version),
            },
            cursor: self.cursor,
            play_mode: self.play_mode,
            play_origin: self.play_origin,
            queue,
            current,
        }
    }

    /// 推进队列版本。调用方在编辑、模式切换或点播完成时统一发布。
    pub(crate) fn bump_queue(&mut self) {
        self.queue_version = self.queue_version.next();
    }

    /// current_song / resolved / lyrics 发生变更后调用,推进版本号。
    pub(crate) fn bump_current(&mut self) {
        self.current_version = self.current_version.next();
        self.notify_subscribers();
    }

    /// 唤醒状态订阅者:订阅者被唤醒后按自己的已知版本重读状态(未接入发布器时空操作)。
    pub(crate) fn notify_subscribers(&self) {
        if let Some(publisher) = &self.publisher {
            publisher.publish();
        }
    }

    /// 读取完成到取得状态锁之间可能已切歌，重播同一首歌也会换实例。
    pub(crate) fn adopt_lyrics(
        &mut self,
        instance_id: PlaybackInstanceId,
        song_id: &SongId,
        lyrics: Lyrics,
    ) {
        if let Some(slot) = self.current_slot.as_mut()
            && slot.matches(instance_id, song_id)
            && !slot.cancellation.is_cancelled()
        {
            slot.lyrics = Some(Arc::new(lyrics));
            self.bump_current();
        }
    }

    /// Stores an envelope on its live playback instance, including armed prefetch media.
    /// Only a current-slot update publishes a new current version; promotion carries prefetch data.
    pub(crate) fn adopt_envelope(
        &mut self,
        instance_id: PlaybackInstanceId,
        song_id: &SongId,
        envelope: Envelope,
    ) -> bool {
        if let Some(slot) = self.current_slot.as_mut()
            && slot.matches(instance_id, song_id)
            && !slot.cancellation.is_cancelled()
        {
            slot.envelope = Some(envelope);
            self.bump_current();
            return true;
        }
        if let Some(slot) = self.prefetch.slot_mut()
            && slot.matches(instance_id, song_id)
            && !slot.cancellation.is_cancelled()
        {
            slot.envelope = Some(envelope);
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use color_eyre::eyre::eyre;
    use mineral_common::revision::Revision;
    use mineral_protocol::{PlayCursor, PlayMode, PlayerVersions};
    use mineral_test::song;
    use pretty_assertions::assert_eq;

    use super::State;
    use crate::queue::entries;

    /// 造一个有 queue + current 的 State，修订仍为初始值。
    fn populated() -> State {
        let mut st = State::empty();
        st.queue = entries([song("a"), song("b")]);
        st.cursor = PlayCursor::InQueue(1);
        st.current_song = Some(song("b"));
        st.play_mode = PlayMode::RepeatAll;
        st
    }

    /// client 尚无已知修订时，两重段全量返回，轻段字段同出。
    #[test]
    fn sync_unknown_versions_gets_full_payload() -> color_eyre::Result<()> {
        let st = populated();
        let sync = st.sync(PlayerVersions::default());
        assert_eq!(sync.versions.queue, Some(Revision::default()));
        assert_eq!(sync.versions.current, Some(Revision::default()));
        assert_eq!(sync.cursor, PlayCursor::InQueue(1));
        assert_eq!(sync.play_mode, PlayMode::RepeatAll);
        let q = sync.queue.ok_or_else(|| eyre!("queue 重段应存在"))?;
        assert_eq!(q.len(), 2);
        let c = sync.current.ok_or_else(|| eyre!("current 重段应存在"))?;
        assert_eq!(c.current_song, Some(song("b")));
        Ok(())
    }

    /// 版本一致 → 两重段都缺席(稳态 tick 的主路径,payload 仅轻段)。
    #[test]
    fn sync_matching_versions_light_only() {
        let st = populated();
        let sync = st.sync(PlayerVersions {
            queue: Some(Revision::default()),
            current: Some(Revision::default()),
        });
        assert!(sync.queue.is_none());
        assert!(sync.current.is_none());
        assert_eq!(sync.cursor, PlayCursor::InQueue(1));
        assert_eq!(sync.play_mode, PlayMode::RepeatAll);
    }

    /// 仅 queue 版本落后 → 只发 queue 重段,current 缺席。
    #[test]
    fn sync_stale_queue_only_sends_queue_section() {
        let mut st = populated();
        st.bump_queue();
        let sync = st.sync(PlayerVersions {
            queue: Some(Revision::default()),
            current: Some(Revision::default()),
        });
        assert_eq!(sync.versions.queue, Some(Revision::default().next()));
        assert!(sync.queue.is_some());
        assert!(sync.current.is_none());
    }

    /// 仅 current 版本落后 → 只发 current 重段,queue 缺席。
    #[test]
    fn sync_stale_current_only_sends_current_section() {
        let mut st = populated();
        st.bump_current();
        let sync = st.sync(PlayerVersions {
            queue: Some(Revision::default()),
            current: Some(Revision::default()),
        });
        assert_eq!(sync.versions.current, Some(Revision::default().next()));
        assert!(sync.queue.is_none());
        assert!(sync.current.is_some());
    }
}
