//! 无缝边界的播放记账、事件与歌词及包络续接。
//!
//! 引擎已接上下一曲时，沿用预排实例和音频流，开始读取新曲的歌词。

use mineral_protocol::FinishReason;
use mineral_stats::{Actor, FinishReason as StatsFinishReason, PlayOrigin};

use super::{Advance, adopt_queued, decide_advance};
use crate::player::PlayerCore;
use crate::queue::advance_next;

/// gapless 边界推进:曲终(`track_finished_seq` 前进)→ 完播打点,
/// 据是否真无缝(仍出声 + 有预排)采纳已预排曲([`adopt_queued`]),否则重新起播。
pub(crate) fn check_advance(player: &PlayerCore) {
    let mut st = player.inner.state.lock();
    let snap = player.audio_snapshot();
    if snap.track_finished_seq <= player.last_seen_finished_seq() {
        return;
    }
    player.set_last_seen_finished_seq(snap.track_finished_seq);

    let has_queued = st.prefetch.is_armed();
    let boundary_song = st.current_song.as_ref().map(|s| s.id.clone());
    // 自然播完 = 听了整首;duration 未知时退用 position。
    if let Some(old) = &st.current_song {
        let listen_ms = old.duration_ms.unwrap_or(snap.position_ms);
        player.record_play_end(StatsFinishReason::Eof, listen_ms);
        player.notify().track_finished(old, FinishReason::Eof);
    }

    let action = decide_advance(/*finished_advanced*/ true, snap.playing, has_queued);
    mineral_log::info!(
        target: "player",
        action = match action {
            Advance::Adopt => "adopt",
            Advance::Fallback => "fallback",
            Advance::None => "none",
        },
        playing = snap.playing,
        has_queued,
        finished_seq = snap.track_finished_seq,
        "gapless boundary"
    );
    // 埋点:无缝边界裁决(adopt=真无缝 / fallback=有间隙;None 不记)。
    if let Some(song) = boundary_song {
        let result = match action {
            Advance::Adopt => Some(mineral_stats::GaplessResult::Adopt),
            Advance::Fallback => Some(mineral_stats::GaplessResult::Fallback),
            Advance::None => None,
        };
        if let Some(result) = result {
            player.inner.stats.event(mineral_stats::StatsEvent::System(
                mineral_stats::SystemEvent::GaplessBoundary { song, result },
            ));
        }
    }
    match action {
        Advance::Adopt => {
            adopt_queued(&mut st);
            player.on_play_start(&st, PlayOrigin::AutoAdvance, Actor::System);
            player.save_session(&mut st);
            drop(st);
            // Promotion carries the instance envelope; only missing normal-song data reads db.
            player.replay_current_envelope();
        }
        Advance::Fallback => {
            // 先按本轮 hook 的否决结果选曲，再清理预排。
            if let Some(next) = advance_next(&mut st) {
                player.start_song(&mut st, next, PlayOrigin::AutoAdvance, Actor::System);
            } else {
                st.invalidate_prefetch();
                player.audio().clear_next();
            }
        }
        Advance::None => {}
    }
}
