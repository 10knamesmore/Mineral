//! client 侧 PCM 近期窗口:有界、可辨认断续,不追已经过时的动画样本。

use std::collections::VecDeque;
use std::mem;

use mineral_common::revision::Revision;
use mineral_protocol::PcmChunk;

/// 一次取走的连续单声道样本及其播放格式。
#[derive(Debug, Default)]
pub struct PcmBatch {
    /// 上次读取以来的最新连续片段。
    pub samples: Vec<f32>,

    /// 输出流的采样率（Hz），可能与音源不同。尚未收到格式时为 `None`。
    pub sample_rate: Option<u32>,

    /// 切歌、跳转或丢样本后为真；消费本批之前应重置依赖连续输入的历史。
    pub discontinuity: bool,
}

/// 有界 PCM 窗口。
pub(super) struct PcmWindow {
    /// 样本容量上限(超出丢最旧)。
    capacity: usize,

    /// 近期样本。
    samples: VecDeque<f32>,

    /// 当前播放代次(`None` = 尚未收到样本)。
    generation: Option<Revision>,

    /// Rate of these rendered samples, independent of the encoded track's rate.
    sample_rate: Option<u32>,

    /// 上一块的结束流位置(样本数)。
    next_position: Option<u64>,

    /// 待处理的断续事实(换代 / 缺口)。
    discontinuity: bool,
}

impl PcmWindow {
    /// 构造空窗口。
    ///
    /// # Params:
    ///   - `capacity`: 样本容量上限
    #[must_use]
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            samples: VecDeque::new(),
            generation: None,
            sample_rate: None,
            next_position: None,
            discontinuity: false,
        }
    }

    /// 换代或跳过样本后只保留缺口之后的片段，避免 FFT 跨缺口拼窗。
    pub(super) fn push(&mut self, chunk: PcmChunk) {
        if chunk.gap
            || self.generation != Some(chunk.generation)
            || self.next_position != Some(chunk.position)
        {
            self.samples.clear();
            self.discontinuity = true;
        }
        self.generation = Some(chunk.generation);
        self.sample_rate = chunk.sample_rate;
        self.next_position = Some(
            chunk
                .position
                .saturating_add(u64::try_from(chunk.samples.len()).unwrap_or(u64::MAX)),
        );
        if self.samples.is_empty() {
            self.samples = chunk.samples.into();
        } else {
            self.samples.extend(chunk.samples);
        }
        let overflow = self.samples.len().saturating_sub(self.capacity);
        if overflow > 0 {
            self.samples.drain(..overflow);
            self.discontinuity = true;
        }
    }

    /// 样本与断续标记一起消费；空批仍带上次收到的采样率。
    #[must_use]
    pub(super) fn drain(&mut self) -> PcmBatch {
        PcmBatch {
            samples: mem::take(&mut self.samples).into(),
            sample_rate: self.sample_rate,
            discontinuity: mem::take(&mut self.discontinuity),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::PcmWindow;
    use mineral_common::revision::Revision;
    use mineral_protocol::PcmChunk;

    /// 造一块样本。
    fn chunk(generation: Revision, position: u64, gap: bool, samples: &[f32]) -> PcmChunk {
        PcmChunk {
            generation,
            position,
            gap,
            sample_rate: Some(44_100),
            samples: samples.to_vec(),
        }
    }

    /// 换代清空窗口并标断续。
    #[test]
    fn generation_change_clears_window() {
        let mut window = PcmWindow::new(/*capacity*/ 16);
        window.push(chunk(Revision::default(), 0, false, &[1.0]));
        let _ = window.drain();
        window.push(chunk(Revision::default(), 1, false, &[2.0]));
        window.push(chunk(Revision::default().next(), 2, false, &[3.0]));
        let batch = window.drain();
        assert!(batch.discontinuity, "换代应标断续");
        assert_eq!(batch.samples, vec![3.0], "换代应清空旧流样本");
    }

    /// 缺口标记与位置跳变都标断续。
    #[test]
    fn gaps_mark_discontinuity() {
        let mut window = PcmWindow::new(/*capacity*/ 16);
        window.push(chunk(Revision::default(), 0, false, &[1.0]));
        let _ = window.drain();
        window.push(chunk(Revision::default(), 1, false, &[2.0]));
        window.push(chunk(Revision::default(), 5, false, &[3.0]));
        let batch = window.drain();
        assert!(batch.discontinuity, "位置跳变应标断续");
        assert_eq!(batch.samples, vec![3.0]);
        window.push(chunk(Revision::default(), 6, true, &[4.0]));
        assert!(window.drain().discontinuity, "gap 标记应标断续");
    }

    /// 超容量丢最旧并标断续。
    #[test]
    fn window_is_bounded() {
        let mut window = PcmWindow::new(/*capacity*/ 4);
        window.push(chunk(
            Revision::default(),
            0,
            false,
            &[1.0, 2.0, 3.0, 4.0, 5.0, 6.0],
        ));
        let batch = window.drain();
        assert_eq!(batch.samples, vec![3.0, 4.0, 5.0, 6.0]);
        assert!(batch.discontinuity, "溢出应标断续");
    }

    /// drain 是消费式;断续标记取后清除。
    #[test]
    fn drain_consumes_once() {
        let mut window = PcmWindow::new(/*capacity*/ 16);
        window.push(chunk(Revision::default(), 0, false, &[1.0]));
        let first = window.drain();
        assert_eq!(first.samples, vec![1.0]);
        assert!(first.discontinuity);
        let second = window.drain();
        assert!(second.samples.is_empty());
        assert!(!second.discontinuity, "标记取后应清除");
    }
}
