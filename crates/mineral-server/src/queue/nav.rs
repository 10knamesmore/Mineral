//! 导航:按 [`PlayMode`] 推「下一首 / 上一首」,以及进 / 退 shuffle 边界的洗牌 / 还原。
//!
//! 入队与 shuffle 在调用方持有的同一把状态锁内修改队列。

use std::sync::Arc;

use mineral_model::Song;
use mineral_protocol::{AdvanceKind, PlayCursor, PlayMode};
use mineral_stats::QueueContext;
use rand::seq::SliceRandom;

use super::{Entry, Queue, position};
use crate::state::State;

/// 队列硬上限:任何入队路径都不得让 `queue` 长度超过此值。
///
/// [`append`] / [`insert_next`] 的整组歌曲容纳不下时整体拒绝，整队替换超限也整体拒绝。
/// 取 9999 与序号显示上限一致(0-based 下标故最大 9998,四位数封顶)。
pub(crate) const QUEUE_CAP: usize = 9999;

/// 按 [`PlayMode`] 计算「下一首」的**下标**:Sequential 到尾返回 None,Repeat/Shuffle 环回 0,RepeatOne 原地。
///
/// 推进以**下标**为真相,不经歌曲身份——队列含重复曲时,按身份 first-match 定位会把位置吸附到
/// 首个副本,两首交替的重复曲会互相指回对方,造成无限循环跳不出去。
///
/// 被 hook 否决的下标(`prefetch_vetoed`,本窗口内「这次不播」)一律越过——预测
/// (`next_in_queue`)与边界推进(`advance_next`)都经这里,否决语义单点生效。
/// RepeatOne 的循环曲被否决时顺出到下一首非否决曲(原地重复必然再失败)。
///
/// # Params:
///   - `st`: 播放状态(读 queue / queue_sel / play_mode / prefetch_vetoed)
///
/// # Return:
///   下一首的下标;无(队列空 / Sequential 到尾 / 候选全被否决)则 `None`。
pub(crate) fn next_index(st: &State) -> Option<usize> {
    let len = st.queue.len();
    if len == 0 {
        return None;
    }
    let not_vetoed = |idx: &usize| !st.prefetch_vetoed.contains(idx);
    // 悬空:当前曲已被摘出队列、不占下标,接续点本身就是「下一首」——再 +1 会白白跳过
    // 一首。RepeatOne 在此让位:把歌从队列删掉的意图就是不再听它,继续循环直接违背该意图。
    if let PlayCursor::Detached { resume_at } = st.cursor {
        return match st.play_mode {
            PlayMode::Sequential => (resume_at..len).find(not_vetoed),
            PlayMode::RepeatAll | PlayMode::Shuffle | PlayMode::RepeatOne => (0..len)
                .map(|offset| (resume_at + offset) % len)
                .find(not_vetoed),
        };
    }
    let cur = st.cursor.anchor().min(len - 1);
    if st.play_mode == PlayMode::RepeatOne && not_vetoed(&cur) {
        return Some(cur);
    }
    match st.play_mode {
        PlayMode::Sequential => ((cur + 1)..len).find(not_vetoed),
        // 环回模式最多扫一整圈(含转回 cur 自身:其余全被否决时当前曲仍可重播);
        // RepeatOne 走到这里 = 循环曲已被否决,按环回语义顺出。
        PlayMode::RepeatAll | PlayMode::Shuffle | PlayMode::RepeatOne => (1..=len)
            .map(|offset| (cur + offset) % len)
            .find(not_vetoed),
    }
}

/// 按 [`PlayMode`] 计算「上一首」的**下标**:Sequential 在 0 时返回 None,Repeat/Shuffle 环回末尾,RepeatOne 原地。
/// 同 [`next_index`],以下标为真相、不经歌曲身份。
///
/// # Params:
///   - `st`: 播放状态(读 queue / queue_sel / play_mode)
///
/// # Return:
///   上一首的下标;无则 `None`。
pub(crate) fn prev_index(st: &State) -> Option<usize> {
    let len = st.queue.len();
    if len == 0 {
        return None;
    }
    // 悬空:当前曲不占下标,「上一首」从接续点往前退一格。
    if let PlayCursor::Detached { resume_at } = st.cursor {
        return match st.play_mode {
            PlayMode::Sequential => (resume_at > 0).then(|| resume_at - 1),
            PlayMode::RepeatAll | PlayMode::Shuffle => Some((resume_at + len - 1) % len),
            PlayMode::RepeatOne => Some(resume_at.min(len - 1)),
        };
    }
    let cur = st.cursor.anchor().min(len - 1);
    match st.play_mode {
        PlayMode::Sequential => (cur > 0).then(|| cur - 1),
        PlayMode::RepeatAll | PlayMode::Shuffle => Some((cur + len - 1) % len),
        PlayMode::RepeatOne => Some(cur),
    }
}

/// 预排和队列编辑都按同一个条目判断下一首。
pub(crate) fn next_in_queue(st: &State) -> Option<&Arc<Entry>> {
    st.queue.get(next_index(st)?)
}

/// 只在找到目标时移动游标，并记录给客户端的切歌方向。
pub(crate) fn advance_next(st: &mut State) -> Option<Song> {
    let idx = next_index(st)?;
    let song = st.queue.get(idx)?.song.clone();
    st.cursor = PlayCursor::InQueue(idx);
    st.advance = Some(AdvanceKind::Next);
    Some(song)
}

/// 顺序后退到「上一首」:把 `queue_sel` 钉到 [`prev_index`] 的下标并返回该曲。
/// `st.advance` 的落账同 [`advance_next`],档位为 `Prev`。
///
/// # Params:
///   - `st`: 播放状态(写 `queue_sel` / `advance`)
///
/// # Return:
///   后退到的歌;在首位(Sequential)无上一首则不动、返回 `None`。
pub(crate) fn advance_prev(st: &mut State) -> Option<Song> {
    let idx = prev_index(st)?;
    let song = st.queue.get(idx)?.song.clone();
    st.cursor = PlayCursor::InQueue(idx);
    st.advance = Some(AdvanceKind::Prev);
    Some(song)
}

/// 设置 PlayMode,并在进 / 退 Shuffle 边界处洗牌或还原 queue。模式不变则 no-op。
///
/// 模式和洗牌后的队列一起发布。
///
/// # Params:
///   - `st`: 播放状态(写 play_mode,边界处改 queue)
///   - `new`: 目标模式
pub(crate) fn apply_play_mode(st: &mut State, new: PlayMode) {
    let old = st.play_mode;
    if old == new {
        return;
    }
    mineral_log::info!(target: "player", old = ?old, new = ?new, "play mode changed");
    st.play_mode = new;
    match (old == PlayMode::Shuffle, new == PlayMode::Shuffle) {
        (false, true) => enter_shuffle(st),
        (true, false) => exit_shuffle(st),
        _ => {}
    }
    // 队列没动的两档之间(以及空队列的 shuffle 边界)只改了轻段:不唤醒的话 client
    // 会一直显示旧模式。
    st.notify_subscribers();
}

/// 洗牌保持当前条目；悬空时保持接续条目，越过队尾时不设锚点。
fn relocate(cursor: PlayCursor, at: usize) -> PlayCursor {
    match cursor {
        PlayCursor::InQueue(_) => PlayCursor::InQueue(at),
        PlayCursor::Detached { .. } => PlayCursor::Detached { resume_at: at },
    }
}

/// 进入 shuffle:锚点条目置顶，其他条目随机排列。
pub(crate) fn enter_shuffle(st: &mut State) {
    st.queue_undo = None;
    if st.queue.is_empty() {
        return;
    }
    st.original_queue = Some(st.queue.clone());
    let anchor = st.cursor.anchor();
    if anchor < st.queue.len() {
        st.queue.swap(0, anchor);
        st.cursor = relocate(st.cursor, 0);
        let (_, rest) = st.queue.split_at_mut(1);
        rest.shuffle(&mut rand::rng());
    } else {
        st.queue.shuffle(&mut rand::rng());
    }
    st.bump_queue();
}

/// 退出 shuffle:从原序恢复同一次入队的条目。
pub(crate) fn exit_shuffle(st: &mut State) {
    st.queue_undo = None;
    let Some(original) = st.original_queue.take() else {
        return;
    };
    if let Some(anchor) = st.queue.get(st.cursor.anchor())
        && let Some(at) = position(&original, anchor)
    {
        st.cursor = relocate(st.cursor, at);
    }
    st.queue = original;
    st.bump_queue();
}

/// 插播时在两份顺序中分别定位同一个条目。悬空时插在接续条目之前。
pub(crate) fn insert_next(st: &mut State, songs: Vec<Song>, context: QueueContext) -> bool {
    let original_at = st.original_queue.as_ref().and_then(|original| {
        let anchor = st.queue.get(st.cursor.anchor())?;
        let at = position(original, anchor)?;
        Some(at + usize::from(st.cursor.is_attached()))
    });
    insert(st, songs, context, after_current_pos(st), original_at)
}

/// 「当前曲之后」在 `queue` 中的插入下标。
///
/// 悬空时当前曲已不占下标,接续点本身就是「紧随当前曲之后」的位置。
pub(crate) fn after_current_pos(st: &State) -> usize {
    let at = match st.cursor {
        PlayCursor::InQueue(cur) => cur + 1,
        PlayCursor::Detached { resume_at } => resume_at,
    };
    at.min(st.queue.len())
}

pub(crate) fn append(st: &mut State, songs: Vec<Song>, context: QueueContext) -> bool {
    insert(st, songs, context, st.queue.len(), None)
}

fn insert(
    st: &mut State,
    songs: Vec<Song>,
    context: QueueContext,
    at: usize,
    original_at: Option<usize>,
) -> bool {
    if songs.is_empty() || songs.len() > QUEUE_CAP.saturating_sub(st.queue.len()) {
        return false;
    }
    let context = Arc::new(context);
    let batch: Queue = songs
        .into_iter()
        .map(|song| Entry::new(song, Some(context.clone())))
        .collect();
    if st.play_mode == PlayMode::Shuffle && st.queue.is_empty() {
        st.original_queue = Some(Vec::new());
    }
    if let Some(original) = st.original_queue.as_mut() {
        let pos = original_at.unwrap_or(original.len());
        original.splice(pos..pos, batch.iter().cloned());
    }
    st.queue.splice(at..at, batch);
    st.queue_undo = None;
    st.bump_queue();
    true
}

#[cfg(test)]
mod tests {
    use mineral_protocol::{AdvanceKind, PlayCursor, PlayMode};
    use mineral_stats::QueueContext;
    use mineral_test::song;

    use super::{QUEUE_CAP, advance_next, advance_prev, append, insert_next, next_index};
    use crate::queue::entries;
    use crate::state::State;

    /// 造一个 3 曲队列(a/b/c),当前在 a,指定模式。
    fn state_with_mode(mode: PlayMode) -> State {
        let mut st = State::empty();
        st.queue = entries([song("a"), song("b"), song("c")]);
        st.cursor = PlayCursor::InQueue(0);
        st.play_mode = mode;
        st
    }

    /// 造一个「当前曲已被摘出队列」的悬空态:队列剩 b/c,a 仍在响,播完应接 b。
    fn detached_state(mode: PlayMode) -> State {
        let mut st = State::empty();
        st.queue = entries([song("b"), song("c")]);
        st.current_song = Some(song("a"));
        st.cursor = PlayCursor::Detached { resume_at: 0 };
        st.play_mode = mode;
        st
    }

    /// 悬空时接续点就是「下一首」本身,不再 +1——否则会白白跳过一首。
    #[test]
    fn detached_resumes_at_successor_itself() {
        for mode in [PlayMode::Sequential, PlayMode::RepeatAll, PlayMode::Shuffle] {
            let st = detached_state(mode);
            assert_eq!(next_index(&st), Some(0), "{mode:?} 悬空时应落在接续点本身");
        }
    }

    /// 悬空 + RepeatOne:当前曲已被摘出队列,单曲循环让位于接续点。
    /// 把歌从队列删掉的意图就是不再听它,继续循环会直接违背该意图。
    #[test]
    fn detached_repeat_one_yields_to_successor() {
        let st = detached_state(PlayMode::RepeatOne);
        assert_eq!(next_index(&st), Some(0), "被摘出的当前曲不该继续循环");
    }

    /// 悬空时接续点已越过队尾(删的是最后一首)→ 播完即停。
    #[test]
    fn detached_past_tail_stops() {
        let mut st = detached_state(PlayMode::Sequential);
        st.queue = entries([song("b")]);
        st.cursor = PlayCursor::Detached { resume_at: 1 };
        assert_eq!(next_index(&st), None, "接续点越过队尾应停止");
    }

    /// 否决下一首(b):Sequential/RepeatAll 的预测都应越过 b 落到 c。
    #[test]
    fn vetoed_next_is_skipped() {
        for mode in [PlayMode::Sequential, PlayMode::RepeatAll] {
            let mut st = state_with_mode(mode);
            st.prefetch_vetoed = vec![1];
            assert_eq!(next_index(&st), Some(2), "{mode:?} 应越过被否决的 b 落到 c");
        }
    }

    /// 连续否决(b、c 全被否决):Sequential 无候选 → None;RepeatAll 环回落到 a(重播当前)。
    #[test]
    fn all_following_vetoed() {
        let mut st = state_with_mode(PlayMode::Sequential);
        st.prefetch_vetoed = vec![1, 2];
        assert_eq!(next_index(&st), None, "顺序模式候选耗尽应无下一首");

        let mut st = state_with_mode(PlayMode::RepeatAll);
        st.prefetch_vetoed = vec![1, 2];
        assert_eq!(
            next_index(&st),
            Some(0),
            "环回模式转一圈落回当前曲(唯一非否决候选)"
        );
    }

    /// RepeatOne:循环曲未被否决 → 原地;被否决 → 顺出到下一首非否决曲。
    #[test]
    fn repeat_one_vetoed_falls_through() {
        let mut st = state_with_mode(PlayMode::RepeatOne);
        assert_eq!(next_index(&st), Some(0), "未否决时原地循环");
        st.prefetch_vetoed = vec![0];
        assert_eq!(next_index(&st), Some(1), "循环曲被否决应顺出到 b");
    }

    /// 边界推进(advance_next)与预测共用同一越过逻辑:queue_sel 直接跳到 c。
    #[test]
    fn advance_next_honors_veto() -> color_eyre::Result<()> {
        let mut st = state_with_mode(PlayMode::Sequential);
        st.prefetch_vetoed = vec![1];
        let next = advance_next(&mut st).ok_or_else(|| color_eyre::eyre::eyre!("应有下一首"))?;
        assert_eq!(next.id, song("c").id, "Fallback 推进应越过被否决的 b");
        assert_eq!(st.cursor, PlayCursor::InQueue(2));
        Ok(())
    }

    /// 顺序推进两个档位各写各的进入账,推到的歌与账上一致。
    #[test]
    fn advance_writes_kind_account() -> color_eyre::Result<()> {
        let mut st = state_with_mode(PlayMode::Sequential);
        let _ = advance_next(&mut st).ok_or_else(|| color_eyre::eyre::eyre!("应有下一首"))?;
        assert_eq!(st.advance, Some(AdvanceKind::Next));
        let _ = advance_prev(&mut st).ok_or_else(|| color_eyre::eyre::eyre!("应有上一首"))?;
        assert_eq!(st.advance, Some(AdvanceKind::Prev));
        Ok(())
    }

    /// 无下一首 / 上一首时不写账:推进没发生,进入档位也就不存在。
    #[test]
    fn advance_without_target_writes_nothing() {
        let mut st = State::empty();
        st.queue = entries([song("a")]);
        st.cursor = PlayCursor::InQueue(0);
        assert!(advance_next(&mut st).is_none());
        assert!(advance_prev(&mut st).is_none());
        assert_eq!(st.advance, None, "没推进就不该留下档位账");
    }

    /// 容量不足时拒绝整组；恰好填满可入队，满队列不再接受单首。
    #[test]
    fn queue_capacity_is_capped() {
        for enqueue in [append, insert_next] {
            let mut st = State::empty();
            st.queue = entries((0..QUEUE_CAP - 2).map(|i| song(&i.to_string())));
            let before = st.queue_songs();
            let version = st.queue_version;
            assert!(!enqueue(
                &mut st,
                vec![song("a"), song("b"), song("c")],
                QueueContext::Manual
            ));
            assert_eq!(st.queue_songs(), before, "剩余容量不足时不得截取部分入队");
            assert_eq!(st.queue_version, version);
            assert!(enqueue(
                &mut st,
                vec![song("a"), song("b")],
                QueueContext::Manual
            ));
            assert_eq!(st.queue.len(), QUEUE_CAP);
            assert_eq!(st.queue_version, version.next(), "整组只发布一次队列变更");
            assert!(!enqueue(
                &mut st,
                vec![song("overflow")],
                QueueContext::Manual
            ));
            assert_eq!(st.queue.len(), QUEUE_CAP);
            assert_eq!(st.queue_version, version.next());
        }
    }

    /// 空队列整组入队保序且保留重复项，包括 shuffle 与悬空游标。
    #[test]
    fn under_capacity_still_enqueues() {
        for enqueue in [append, insert_next] {
            for mode in [PlayMode::Sequential, PlayMode::Shuffle] {
                for cursor in [
                    PlayCursor::InQueue(0),
                    PlayCursor::Detached { resume_at: 0 },
                ] {
                    let mut st = State::empty();
                    st.play_mode = mode;
                    st.cursor = cursor;
                    let batch = [song("a"), song("b"), song("a")];
                    let version = st.queue_version;
                    assert!(enqueue(&mut st, batch.to_vec(), QueueContext::Manual));
                    assert_eq!(st.queue_songs(), batch);
                    assert_eq!(st.cursor, cursor);
                    assert_eq!(st.current_song, None);
                    assert_eq!(st.queue_version, version.next());
                    assert!(!enqueue(&mut st, Vec::new(), QueueContext::Manual));
                    assert_eq!(st.queue_songs(), batch);
                    assert_eq!(st.queue_version, version.next());
                }
            }
        }
    }

    /// 悬空时 Next 插在接续曲前，Append 仍追加队尾；退出 shuffle 后整组顺序不变。
    #[test]
    fn detached_batches_preserve_successor_and_shuffle_order() {
        for resume_at in [0, 1, 2] {
            let mut st = detached_state(PlayMode::Shuffle);
            st.cursor = PlayCursor::Detached { resume_at };
            st.original_queue = Some(st.queue.iter().rev().cloned().collect());
            assert!(insert_next(
                &mut st,
                vec![song("x"), song("y"), song("x")],
                QueueContext::Manual
            ));
            assert_eq!(next_index(&st), Some(resume_at));
            assert_eq!(
                st.queue_songs().get(resume_at..resume_at + 3),
                Some([song("x"), song("y"), song("x")].as_slice())
            );
            assert!(append(
                &mut st,
                vec![song("z"), song("z")],
                QueueContext::Manual
            ));
            assert_eq!(
                st.queue_songs().get(st.queue.len() - 2..),
                Some([song("z"), song("z")].as_slice())
            );
            assert_eq!(st.current_song, Some(song("a")));
            assert_eq!(st.cursor, PlayCursor::Detached { resume_at });

            super::exit_shuffle(&mut st);
            let expected = match resume_at {
                0 => vec![
                    song("c"),
                    song("x"),
                    song("y"),
                    song("x"),
                    song("b"),
                    song("z"),
                    song("z"),
                ],
                1 => vec![
                    song("x"),
                    song("y"),
                    song("x"),
                    song("c"),
                    song("b"),
                    song("z"),
                    song("z"),
                ],
                _ => vec![
                    song("c"),
                    song("b"),
                    song("x"),
                    song("y"),
                    song("x"),
                    song("z"),
                    song("z"),
                ],
            };
            assert_eq!(st.queue_songs(), expected);
            assert_eq!(
                super::next_in_queue(&st).map(|entry| &entry.song),
                Some(&song("x"))
            );
            assert_eq!(st.current_song, Some(song("a")));
        }
    }

    /// 无否决时行为与既有语义一致(回归保护)。
    #[test]
    fn no_veto_keeps_existing_semantics() {
        assert_eq!(next_index(&state_with_mode(PlayMode::Sequential)), Some(1));
        assert_eq!(next_index(&state_with_mode(PlayMode::RepeatAll)), Some(1));
        assert_eq!(next_index(&state_with_mode(PlayMode::RepeatOne)), Some(0));
        let mut tail = state_with_mode(PlayMode::Sequential);
        tail.cursor = PlayCursor::InQueue(2);
        assert_eq!(next_index(&tail), None, "顺序到尾无下一首");
        let mut wrap = state_with_mode(PlayMode::RepeatAll);
        wrap.cursor = PlayCursor::InQueue(2);
        assert_eq!(next_index(&wrap), Some(0), "环回到 0");
    }
}
