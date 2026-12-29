//! 尾奏完全跟随播放位置，暂停、跳转和切歌无需维护独立时钟。

use mineral_model::{LineKind, LyricLine};

use super::LyricsInput;
use super::panel::elapsed_permille;
use crate::config::LyricsConfig;
use crate::render::anim::{ease_in_out, lerp_u16};
use crate::render::theme::permille_of;
use crate::runtime::playback::SyncTrust;

pub(crate) struct Outro {
    pub(super) text_alpha: u16,

    pub(crate) spectrum_gain: u16,
}

impl LyricsInput<'_> {
    pub(crate) fn outro(self, config: &LyricsConfig) -> Option<Outro> {
        let cfg = config.outro();
        if !cfg.enabled() || self.trust == SyncTrust::Broken {
            return None;
        }
        let duration = self.duration_ms?;
        let start = lyrics_end(self.lines()?)?;
        if start >= duration || self.position_ms < start {
            return None;
        }
        let length = duration - start;
        let elapsed = self.position_ms - start;
        let remaining = duration.saturating_sub(self.position_ms);
        let dim = ease_in_out(elapsed_permille(elapsed, *cfg.dim_ms()));
        let alpha = lerp_u16(1000, permille_of(*cfg.text_alpha()), dim);
        let fade = ease_in_out(elapsed_permille(remaining, length.min(*cfg.fade_ms())));
        let progress = ease_in_out(elapsed_permille(elapsed, length));
        Some(Outro {
            text_alpha: lerp_u16(0, alpha, fade),
            spectrum_gain: lerp_u16(1000, permille_of(*cfg.spectrum_gain()), progress),
        })
    }
}

/// 只检查末句与紧随其后的定时空行。普通 LRC 末句的时间戳只表示起唱。
fn lyrics_end(lines: &[LyricLine]) -> Option<u64> {
    let mut blank = None;
    for line in lines.iter().rev() {
        let Some(start) = line.time_ms else {
            continue;
        };
        match &line.kind {
            LineKind::Plain(text) if !text.trim().is_empty() => return blank,
            LineKind::Words { words, .. } => {
                if let Some(last) = words.iter().rfind(|word| !word.text.trim().is_empty()) {
                    if last.dur_ms == 0 {
                        return blank;
                    }
                    return last.start_ms.checked_add(last.dur_ms);
                }
            }
            LineKind::Plain(_) => {}
        }
        blank = Some(start);
    }
    None
}
