//! 队列结构编辑:删除 / 重排 / 批量清理 / 整表重排 / 撤销。

use std::collections::VecDeque;
use std::mem;
use std::sync::Arc;

use mineral_model::SongId;
use mineral_protocol::{PlayCursor, QueueEditOutcome, QueueOp, QueuePos};
use rustc_hash::FxHashMap;

use super::{Entry, QUEUE_CAP, Queue};
use crate::state::{QueueSnapshot, State};

/// 执行一次队列编辑。
///
/// [`QueueOp::ApplyTransform`] **不**在此处理:它要跨线程跑脚本,由调用方拿到新序后走
/// [`apply_order`]。
///
/// # Params:
///   - `st`: 播放状态(改 queue / cursor / original_queue / queue_undo)
///   - `op`: 待执行的操作
///
/// # Return:
///   本次编辑的结果。
pub(crate) fn apply(st: &mut State, op: &QueueOp) -> QueueEditOutcome {
    let at = match op {
        QueueOp::Undo => return undo(st),
        QueueOp::ApplyTransform { .. } => return QueueEditOutcome::NoOp,
        QueueOp::Remove(at)
        | QueueOp::Move { at, .. }
        | QueueOp::ClearAbove(at)
        | QueueOp::ClearBelow(at) => at,
    };
    if st
        .queue
        .get(at.index)
        .is_none_or(|entry| entry.song.id != at.song_id)
    {
        return QueueEditOutcome::Stale;
    }
    let mut queue = st.queue.clone();
    match op {
        QueueOp::Remove(_) => {
            queue.remove(at.index);
        }
        QueueOp::Move { to, .. } => {
            let entry = queue.remove(at.index);
            queue.insert(destination(st, at.index, *to), entry);
        }
        QueueOp::ClearAbove(_) => {
            queue.drain(..at.index);
        }
        QueueOp::ClearBelow(_) => queue.truncate(at.index + 1),
        QueueOp::Undo | QueueOp::ApplyTransform { .. } => return QueueEditOutcome::NoOp,
    }
    commit(st, queue, Vec::new())
}

/// 重排的目标下标。端点不环绕:首项上移 / 末项下移返回原位(commit 据此判 NoOp)。
///
/// 返回值语义统一为「`remove(target)` **之后**的插入位」:Up/Down/Top/Bottom
/// 本就落在这个空间,直接返回。AfterCurrent 例外——`after_current_pos` 给的是**原始下标
/// 空间**的绝对点(`cur+1`),当被移动项在它之前(`target < 绝对点`)时,remove 会把绝对点
/// 之后的下标全左移一位,插入位要跟着 −1,否则「紧随当前曲」会落到再后一格、中间空一格。
fn destination(st: &State, target: usize, to: QueuePos) -> usize {
    let last = st.queue.len() - 1;
    match to {
        QueuePos::Up => target.saturating_sub(1),
        QueuePos::Down => (target + 1).min(last),
        QueuePos::Top => 0,
        QueuePos::Bottom => last,
        QueuePos::AfterCurrent => {
            let abs = super::nav::after_current_pos(st);
            if target < abs { abs - 1 } else { abs }
        }
    }
}

fn commit(st: &mut State, queue: Queue, copies: Queue) -> QueueEditOutcome {
    if queue.len() == st.queue.len() && queue.iter().zip(&st.queue).all(|(a, b)| Arc::ptr_eq(a, b))
    {
        return QueueEditOutcome::NoOp;
    }
    let positions = positions(&queue);
    let before = QueueSnapshot {
        cursor: st.cursor,
        queue: mem::replace(&mut st.queue, queue),
        original_queue: st.original_queue.clone(),
    };
    st.cursor = follow_cursor(&before.queue, st.cursor, &positions);
    st.queue_undo = Some(before);
    // 洗牌视图内的移动不改变原序；删除同步到原序，脚本新增的副本接在原序末尾。
    if let Some(original) = &mut st.original_queue {
        original.retain(|entry| positions.contains_key(&Arc::as_ptr(entry)));
        original.extend(copies);
    }
    st.bump_queue();
    QueueEditOutcome::Applied {
        queue_version: st.queue_version,
    }
}

/// 两份队列仍持有条目，只在编辑期间用 Arc 地址索引新位置。
fn positions(queue: &[Arc<Entry>]) -> FxHashMap<*const Entry, usize> {
    queue
        .iter()
        .enumerate()
        .map(|(at, entry)| (Arc::as_ptr(entry), at))
        .collect()
}

/// 当前条目被删时保持播放，从原顺序中仍然存活的第一个后继接续。
fn follow_cursor(
    old: &[Arc<Entry>],
    cursor: PlayCursor,
    positions: &FxHashMap<*const Entry, usize>,
) -> PlayCursor {
    let locate = |entry: &Arc<Entry>| positions.get(&Arc::as_ptr(entry)).copied();
    if let PlayCursor::InQueue(at) = cursor
        && let Some(index) = old.get(at).and_then(locate)
    {
        return PlayCursor::InQueue(index);
    }
    PlayCursor::Detached {
        resume_at: old
            .iter()
            .skip(cursor.anchor())
            .find_map(locate)
            .unwrap_or(positions.len()),
    }
}

/// 撤销上一次编辑;无快照可用时 no-op。
fn undo(st: &mut State) -> QueueEditOutcome {
    let Some(before) = st.queue_undo.take() else {
        return QueueEditOutcome::NoOp;
    };
    // 编辑后若已经切歌，跟随当前条目。仍在悬空播放时，恢复删除前的接续关系。
    st.cursor = if st.cursor.is_attached() {
        follow_cursor(&st.queue, st.cursor, &positions(&before.queue))
    } else {
        before.cursor
    };
    st.queue = before.queue;
    st.original_queue = before.original_queue;
    st.bump_queue();
    QueueEditOutcome::Applied {
        queue_version: st.queue_version,
    }
}

/// 按给定的 id 序列整表重排队列(脚本变换 / `mineral.queue.set` 的落地口)。
///
/// # Params:
///   - `st`: 播放状态
///   - `ids`: 新的队列顺序;每个 id 必须在原队列里出现过,次数不限
///
/// # Return:
///   本次编辑的结果;含未知 id 时整体拒绝,返回 [`QueueEditOutcome::Stale`]。
pub(crate) fn apply_order(st: &mut State, ids: &[SongId]) -> QueueEditOutcome {
    if ids.len() > QUEUE_CAP {
        return QueueEditOutcome::Stale;
    }
    // Lua 只传回歌曲 ID。同曲按出现次序取回完整条目，超出原有次数才创建副本。
    let mut occurrences = FxHashMap::default();
    for entry in &st.queue {
        let (_, remaining) = occurrences
            .entry(&entry.song.id)
            .or_insert_with(|| (entry, VecDeque::new()));
        remaining.push_back(entry);
    }
    let mut queue = Vec::with_capacity(ids.len());
    let mut copies = Vec::new();
    for id in ids {
        let Some((first, remaining)) = occurrences.get_mut(id) else {
            mineral_log::warn!(
                target: "player",
                id = id.qualified(),
                "queue transform returned an unknown song, rejecting the whole order"
            );
            return QueueEditOutcome::Stale;
        };
        if let Some(entry) = remaining.pop_front() {
            queue.push(entry.clone());
        } else {
            let copy = first.duplicate();
            copies.push(copy.clone());
            queue.push(copy);
        }
    }
    commit(st, queue, copies)
}

#[cfg(test)]
mod tests {
    use mineral_protocol::{
        PlayCursor, PlayMode, QueueAnchor, QueueEditOutcome, QueueOp, QueuePos,
    };
    use mineral_test::song;
    use pretty_assertions::assert_eq;

    use super::{apply, apply_order};
    use crate::queue::entries;
    use crate::state::State;

    /// 造队列 a/b/c/d,当前曲附着在 `sel`。
    fn state(sel: usize) -> State {
        let mut st = State::empty();
        st.queue = entries([song("a"), song("b"), song("c"), song("d")]);
        st.cursor = PlayCursor::InQueue(sel);
        st.current_song = st.current_entry().map(|entry| entry.song.clone());
        st
    }

    /// 取队列各歌 id(原序)。
    fn ids(st: &State) -> Vec<&str> {
        st.queue.iter().map(|s| s.song.id.as_str()).collect()
    }

    /// 造一个指向 `index` 处那首歌的定位。
    fn anchor(st: &State, index: usize) -> QueueAnchor {
        let id = st
            .queue
            .get(index)
            .map(|s| s.song.id.clone())
            .unwrap_or_else(|| song("missing").id);
        QueueAnchor::new(index, id)
    }

    /// 删除非在播条目:该行消失,游标仍附着在原来那首歌上(下标随之前移)。
    #[test]
    fn remove_non_current_keeps_cursor_on_same_song() {
        let mut st = state(2); // 当前 c
        let at = anchor(&st, 0); // 删 a
        assert_eq!(
            apply(&mut st, &QueueOp::Remove(at)),
            QueueEditOutcome::Applied {
                queue_version: st.queue_version,
            }
        );
        assert_eq!(ids(&st), vec!["b", "c", "d"]);
        assert_eq!(st.cursor, PlayCursor::InQueue(1), "c 前移到下标 1");
    }

    /// 删在播曲:游标转为悬空,接续点指向原来的下一首。声音由音频引擎自然播完。
    #[test]
    fn remove_current_detaches_cursor_to_successor() {
        let mut st = state(1); // 当前 b
        let at = anchor(&st, 1);
        assert_eq!(
            apply(&mut st, &QueueOp::Remove(at)),
            QueueEditOutcome::Applied {
                queue_version: st.queue_version,
            }
        );
        assert_eq!(ids(&st), vec!["a", "c", "d"]);
        assert_eq!(
            st.cursor,
            PlayCursor::Detached { resume_at: 1 },
            "接续点应指向原下一首 c(新下标 1)"
        );
    }

    /// 删在播的末位曲:无后继,接续点落队列长度 = 播完即停。
    #[test]
    fn remove_current_at_tail_stops_after_finish() {
        let mut st = state(3); // 当前 d(末位)
        let at = anchor(&st, 3);
        assert_eq!(
            apply(&mut st, &QueueOp::Remove(at)),
            QueueEditOutcome::Applied {
                queue_version: st.queue_version,
            }
        );
        assert_eq!(ids(&st), vec!["a", "b", "c"]);
        assert_eq!(st.cursor, PlayCursor::Detached { resume_at: 3 });
    }

    /// 定位过期(下标处不是所报的那首歌)→ 拒绝执行,队列一字不动。
    #[test]
    fn stale_anchor_is_rejected() {
        let mut st = state(0);
        let bogus = QueueAnchor::new(1, song("zzz").id);
        assert_eq!(
            apply(&mut st, &QueueOp::Remove(bogus)),
            QueueEditOutcome::Stale
        );
        assert_eq!(ids(&st), vec!["a", "b", "c", "d"], "拒绝后队列不变");
    }

    /// 上移 / 下移一格,游标跟随歌曲而非停在原下标。
    #[test]
    fn move_up_and_down_follows_the_song() {
        let mut st = state(2); // 当前 c
        let at = anchor(&st, 2);
        assert_eq!(
            apply(
                &mut st,
                &QueueOp::Move {
                    at,
                    to: QueuePos::Up
                }
            ),
            QueueEditOutcome::Applied {
                queue_version: st.queue_version,
            }
        );
        assert_eq!(ids(&st), vec!["a", "c", "b", "d"]);
        assert_eq!(st.cursor, PlayCursor::InQueue(1), "游标跟着 c 上移");

        let at = anchor(&st, 1);
        assert_eq!(
            apply(
                &mut st,
                &QueueOp::Move {
                    at,
                    to: QueuePos::Down
                }
            ),
            QueueEditOutcome::Applied {
                queue_version: st.queue_version,
            }
        );
        assert_eq!(ids(&st), vec!["a", "b", "c", "d"]);
        assert_eq!(st.cursor, PlayCursor::InQueue(2));
    }

    /// 端点不环绕:首项上移 / 末项下移都是 NoOp。
    #[test]
    fn move_at_edges_does_not_wrap() {
        let mut st = state(0);
        let first = anchor(&st, 0);
        assert_eq!(
            apply(
                &mut st,
                &QueueOp::Move {
                    at: first,
                    to: QueuePos::Up
                }
            ),
            QueueEditOutcome::NoOp
        );
        let last = anchor(&st, 3);
        assert_eq!(
            apply(
                &mut st,
                &QueueOp::Move {
                    at: last,
                    to: QueuePos::Down
                }
            ),
            QueueEditOutcome::NoOp
        );
        assert_eq!(ids(&st), vec!["a", "b", "c", "d"]);
    }

    /// 移到队首 / 队尾。
    #[test]
    fn move_to_top_and_bottom() {
        let mut st = state(0);
        let at = anchor(&st, 2); // c
        assert_eq!(
            apply(
                &mut st,
                &QueueOp::Move {
                    at,
                    to: QueuePos::Top
                }
            ),
            QueueEditOutcome::Applied {
                queue_version: st.queue_version,
            }
        );
        assert_eq!(ids(&st), vec!["c", "a", "b", "d"]);
        assert_eq!(st.cursor, PlayCursor::InQueue(1), "当前曲 a 被 c 挤后一位");

        let at = anchor(&st, 0); // c
        assert_eq!(
            apply(
                &mut st,
                &QueueOp::Move {
                    at,
                    to: QueuePos::Bottom
                }
            ),
            QueueEditOutcome::Applied {
                queue_version: st.queue_version,
            }
        );
        assert_eq!(ids(&st), vec!["a", "b", "d", "c"]);
    }

    /// 移到当前曲之后 = 队列内重排,**不复制**(队列长度不变)。
    #[test]
    fn move_after_current_relocates_without_copying() {
        let mut st = state(0); // 当前 a
        let at = anchor(&st, 3); // d
        assert_eq!(
            apply(
                &mut st,
                &QueueOp::Move {
                    at,
                    to: QueuePos::AfterCurrent
                }
            ),
            QueueEditOutcome::Applied {
                queue_version: st.queue_version,
            }
        );
        assert_eq!(ids(&st), vec!["a", "d", "b", "c"], "长度不变,只是换位");
        assert_eq!(st.cursor, PlayCursor::InQueue(0));
    }

    /// 回归:被移动项在**当前曲之前**时,「紧随当前曲」要紧挨着落,中间不空一格。
    /// 若 `after_current_pos` 不补偿 remove 导致的下标前移,a 会落到 d 后面。
    #[test]
    fn move_after_current_from_before_lands_snug() {
        let mut st = state(2); // 当前 c(下标 2)
        let at = anchor(&st, 0); // 移 a(在 c 之前)
        assert_eq!(
            apply(
                &mut st,
                &QueueOp::Move {
                    at,
                    to: QueuePos::AfterCurrent
                }
            ),
            QueueEditOutcome::Applied {
                queue_version: st.queue_version,
            }
        );
        // a 紧随 c,不是落到队尾(旧 bug 会得 [b,c,d,a],中间空一格)。
        assert_eq!(ids(&st), vec!["b", "c", "a", "d"], "a 紧挨当前曲 c 之后");
        assert_eq!(
            st.cursor,
            PlayCursor::InQueue(1),
            "当前曲 c 前移一位(a 被摘走)"
        );
    }

    /// 清空锚点之上:锚点自身保留。
    #[test]
    fn clear_above_keeps_the_anchor() {
        let mut st = state(0); // 当前 a,会被清掉
        let at = anchor(&st, 2); // c
        assert_eq!(
            apply(&mut st, &QueueOp::ClearAbove(at)),
            QueueEditOutcome::Applied {
                queue_version: st.queue_version,
            }
        );
        assert_eq!(ids(&st), vec!["c", "d"]);
        assert_eq!(
            st.cursor,
            PlayCursor::Detached { resume_at: 0 },
            "在播的 a 被清掉 → 悬空,播完接 c"
        );
    }

    /// 清空锚点之下:锚点自身保留。
    #[test]
    fn clear_below_keeps_the_anchor() {
        let mut st = state(0); // 当前 a,保留
        let at = anchor(&st, 1); // b
        assert_eq!(
            apply(&mut st, &QueueOp::ClearBelow(at)),
            QueueEditOutcome::Applied {
                queue_version: st.queue_version,
            }
        );
        assert_eq!(ids(&st), vec!["a", "b"]);
        assert_eq!(st.cursor, PlayCursor::InQueue(0));
    }

    /// 清空首项之上 = 无可清 → NoOp。
    #[test]
    fn clear_above_first_is_noop() {
        let mut st = state(0);
        let at = anchor(&st, 0);
        assert_eq!(
            apply(&mut st, &QueueOp::ClearAbove(at)),
            QueueEditOutcome::NoOp
        );
        assert_eq!(ids(&st), vec!["a", "b", "c", "d"]);
    }

    /// 撤销把队列与游标一并还原;单级,撤销后再撤销无快照可用。
    #[test]
    fn undo_restores_queue_and_cursor() {
        let mut st = state(1); // 当前 b
        let at = anchor(&st, 1);
        assert_eq!(
            apply(&mut st, &QueueOp::Remove(at)),
            QueueEditOutcome::Applied {
                queue_version: st.queue_version,
            }
        );
        assert_eq!(st.cursor, PlayCursor::Detached { resume_at: 1 });

        assert_eq!(
            apply(&mut st, &QueueOp::Undo),
            QueueEditOutcome::Applied {
                queue_version: st.queue_version,
            }
        );
        assert_eq!(ids(&st), vec!["a", "b", "c", "d"]);
        assert_eq!(st.cursor, PlayCursor::InQueue(1), "游标从悬空变回附着");

        assert_eq!(
            apply(&mut st, &QueueOp::Undo),
            QueueEditOutcome::NoOp,
            "单级撤销:没有第二份快照"
        );
    }

    /// 被拒绝的编辑不留快照,不会让下一次撤销退到更早的状态。
    #[test]
    fn rejected_edit_leaves_no_undo_snapshot() {
        let mut st = state(0);
        let bogus = QueueAnchor::new(1, song("zzz").id);
        assert_eq!(
            apply(&mut st, &QueueOp::Remove(bogus)),
            QueueEditOutcome::Stale
        );
        assert_eq!(apply(&mut st, &QueueOp::Undo), QueueEditOutcome::NoOp);
    }

    /// shuffle 下删除条目必须同步 original_queue,否则退出 shuffle 时被删的歌会复活。
    #[test]
    fn removal_syncs_original_queue() {
        let mut st = state(0);
        st.play_mode = PlayMode::Shuffle;
        st.original_queue = Some(st.queue.clone());
        st.queue.swap(0, 2);
        st.queue.swap(1, 2);
        st.queue.swap(2, 3);
        st.cursor = PlayCursor::InQueue(0);
        st.current_song = Some(song("c"));

        let at = anchor(&st, 3); // 洗牌视图里的 b
        assert_eq!(
            apply(&mut st, &QueueOp::Remove(at)),
            QueueEditOutcome::Applied {
                queue_version: st.queue_version,
            }
        );
        assert_eq!(
            st.original_queue
                .as_ref()
                .map(|q| q.iter().map(|s| s.song.id.as_str()).collect::<Vec<_>>()),
            Some(vec!["a", "c", "d"]),
            "b 应一并从原序里摘掉"
        );
    }

    /// shuffle 下的重排**不**回写 original_queue——原序快照的职责只是还原原始顺序。
    #[test]
    fn reorder_does_not_pollute_original_queue() {
        let mut st = state(0);
        st.play_mode = PlayMode::Shuffle;
        st.original_queue = Some(st.queue.clone());
        st.queue.swap(0, 2);
        st.queue.swap(1, 2);
        st.queue.swap(2, 3);
        st.cursor = PlayCursor::InQueue(0);
        st.current_song = Some(song("c"));

        let at = anchor(&st, 3);
        assert_eq!(
            apply(
                &mut st,
                &QueueOp::Move {
                    at,
                    to: QueuePos::Top
                }
            ),
            QueueEditOutcome::Applied {
                queue_version: st.queue_version,
            }
        );
        assert_eq!(
            st.original_queue
                .as_ref()
                .map(|q| q.iter().map(|s| s.song.id.as_str()).collect::<Vec<_>>()),
            Some(vec!["a", "b", "c", "d"]),
            "原序不受洗牌视图内重排影响"
        );
    }

    /// 整表重排:接受原队列的任意重排与删减。
    #[test]
    fn apply_order_accepts_permutation_and_subset() {
        let mut st = state(1); // 当前 b
        let order = vec![song("d").id, song("b").id];
        assert_eq!(
            apply_order(&mut st, &order),
            QueueEditOutcome::Applied {
                queue_version: st.queue_version,
            }
        );
        assert_eq!(ids(&st), vec!["d", "b"]);
        assert_eq!(st.cursor, PlayCursor::InQueue(1), "当前曲跟到新位置");
    }

    /// 整表重排:允许同一首歌出现多于原有次数(复制已在队列的歌零成本)。
    #[test]
    fn apply_order_allows_duplicates_beyond_original_count() {
        let mut st = state(0);
        let order = vec![song("a").id, song("a").id, song("a").id];
        assert_eq!(
            apply_order(&mut st, &order),
            QueueEditOutcome::Applied {
                queue_version: st.queue_version,
            }
        );
        assert_eq!(ids(&st), vec!["a", "a", "a"]);
    }

    /// 整表重排:混入原队列里没有的 id → 整体拒绝,队列不变。
    #[test]
    fn apply_order_rejects_unknown_id() {
        let mut st = state(0);
        let order = vec![song("a").id, song("zzz").id];
        assert_eq!(apply_order(&mut st, &order), QueueEditOutcome::Stale);
        assert_eq!(ids(&st), vec!["a", "b", "c", "d"]);
    }

    /// 整表重排返回原序 → NoOp(不白白 bump 版本让 client 重拉整队列)。
    #[test]
    fn apply_order_identity_is_noop() {
        let mut st = state(0);
        let order: Vec<_> = st.queue.iter().map(|s| s.song.id.clone()).collect();
        assert_eq!(apply_order(&mut st, &order), QueueEditOutcome::NoOp);
    }
}
