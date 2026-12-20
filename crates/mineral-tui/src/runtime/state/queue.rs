//! 播放队列、在播位置和相邻曲目。

use mineral_model::Song;
use mineral_protocol::{PlayCursor, PlayMode};

use super::AppState;

/// daemon 确认的播放顺序和位置。浮层独立维护用户选择。
#[derive(Default)]
pub(crate) struct Queue {
    /// 按实际播放顺序排列，同一首歌可以出现多次。
    pub(crate) songs: Vec<Song>,

    /// 在播条目的位置，或移除该条目后的接续位置。
    pub(crate) cursor: PlayCursor,
}

impl AppState {
    /// 当前在播歌在 queue 中的下标(打开浮层定位光标 / prefetch 邻居 / 封面预热都用它)。
    /// 无在播曲返回 `None`。
    ///
    /// 优先信任 server 的在播锚点——队列含重复曲时,这是唯一能精确指出在播是哪一行的
    /// 依据(按歌曲身份 first-match 会错指到首个副本)。仅当锚点确实指向在播歌时采纳;
    /// 否则(在播歌不在队列 / 锚点陈旧)退回身份 first-match,保住「在播曲不在队列」时
    /// 返回 `None` 的既有语义。
    ///
    /// 锚点悬空(在播曲已被摘出队列但仍在响)时直接返回 `None` 且**不**回落身份匹配:
    /// 队列里若还留着同一首歌的另一份,回落会把那一行错点亮成「正在播」。
    pub fn queue_current_index(&self) -> Option<usize> {
        let id = &self.models.playback.track.as_ref()?.id;
        let queue = &self.models.queue;
        let sel = queue.cursor.queue_index()?;
        if queue.songs.get(sel).is_some_and(|s| &s.id == id) {
            return Some(sel);
        }
        queue.songs.iter().position(|s| &s.id == id)
    }

    /// 在播曲前后各 `range` 首在 `queue` 中的下标,按播放模式的环回语义算——切歌落点
    /// (`n` / `p` / 自动接续)走的就是这些位置,封面预热必须跟上,否则环回那一端永远冷。
    /// Sequential 到两端即止;其余模式(`RepeatAll` / `Shuffle` / `RepeatOne`)环回。
    ///
    /// # Params:
    ///   - `range`: 前后各看几首
    ///
    /// # Return:
    ///   邻居下标(前一 / 后一交替,去重);无在播曲 / 空队列返回空。
    pub fn queue_neighbor_indexes(&self, range: usize) -> Vec<usize> {
        let len = self.models.queue.songs.len();
        let Some(pos) = self.queue_current_index() else {
            return Vec::new();
        };
        if range == 0 {
            return Vec::new();
        }
        let wraps = self.models.playback.mode != PlayMode::Sequential;
        let mut out = Vec::with_capacity(range.saturating_mul(2));
        for d in 1..=range {
            let neighbors = if wraps {
                let step = d % len;
                [Some((pos + len - step) % len), Some((pos + step) % len)]
            } else {
                [pos.checked_sub(d), (pos + d < len).then_some(pos + d)]
            };
            for idx in neighbors.into_iter().flatten() {
                if !out.contains(&idx) {
                    out.push(idx);
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use mineral_protocol::{PlayCursor, PlayMode};
    use mineral_test::song;

    use super::super::AppState;
    use crate::test_support::endserenading;

    /// 邻居按播放模式环回:Shuffle 下 pos=0 的「上一首」是队尾(daemon 的 `prev_index`
    /// 就是 `(cur + len - 1) % len`),Sequential 则到两端为止。
    #[test]
    fn queue_neighbor_indexes_follow_play_mode_wrap() -> color_eyre::Result<()> {
        let mut s = AppState::test_default()?;
        let queue = endserenading(5);
        s.models.playback.track = queue.first().cloned();
        s.models.queue.songs = queue;

        s.models.playback.mode = PlayMode::Shuffle;
        assert_eq!(
            s.queue_neighbor_indexes(1),
            vec![4, 1],
            "队首的上一首应环回队尾"
        );
        assert_eq!(s.queue_neighbor_indexes(2), vec![4, 1, 3, 2]);

        s.models.playback.mode = PlayMode::Sequential;
        assert_eq!(
            s.queue_neighbor_indexes(1),
            vec![1],
            "顺序模式队首没有上一首"
        );

        s.models.playback.track = s.models.queue.songs.get(4).cloned();
        assert_eq!(
            s.queue_neighbor_indexes(1),
            vec![3],
            "顺序模式队尾没有下一首"
        );
        Ok(())
    }

    /// `queue_current_index` 命中在播歌下标;无在播曲返回 `None`。
    #[test]
    fn queue_current_index_finds_playing() -> color_eyre::Result<()> {
        let mut s = AppState::test_default()?;
        let queue = endserenading(5);
        s.models.playback.track = queue.get(2).cloned();
        s.models.queue.songs = queue;
        assert_eq!(s.queue_current_index(), Some(2));

        s.models.playback.track = None;
        assert_eq!(s.queue_current_index(), None);
        Ok(())
    }

    /// 重复曲:`queue_current_index` 采纳 server 锚点,精确指向在播的那个
    /// 副本,而非按身份回退到首个副本。
    #[test]
    fn queue_current_index_prefers_anchor_over_identity() -> color_eyre::Result<()> {
        let mut s = AppState::test_default()?;
        s.models.queue.songs = vec![song("a"), song("b"), song("a"), song("b")];
        s.models.playback.track = Some(song("a"));
        s.models.queue.cursor = PlayCursor::InQueue(2); // 第二个 a 正在播
        assert_eq!(s.queue_current_index(), Some(2), "应采纳锚点,而非首个 a@0");

        // 锚点不指向在播歌(在播曲不在队列)→ 退回身份匹配,找不到返回 None。
        s.models.playback.track = Some(song("z"));
        s.models.queue.cursor = PlayCursor::InQueue(2);
        assert_eq!(s.queue_current_index(), None, "在播曲不在队列时仍返回 None");
        Ok(())
    }
}
