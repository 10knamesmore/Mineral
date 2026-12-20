//! Current and prefetch playback orchestration from local/provider resolve through audio handoff.

use mineral_model::Song;
use mineral_playback::{
    CaptureReceipt, CaptureTarget, DirectMedia, DirectPreparedPlayback, OpenOptions, OpenedMedia,
    PlaybackRequest, PreparedPlayback,
};
use mineral_protocol::PlaybackOrigin;
use mineral_script::{HookDecision, HookMode};
use tokio::task::{JoinError, spawn_blocking};

use crate::download::CaptureHarvest;
use crate::hook_bridge::StreamAvailability;
use crate::playback_instance::PlaybackSlot;
use crate::player::PlayerCore;
use crate::resolve::{local_media, resolve_local};

/// Failure to resolve a playable source for one song.
#[derive(Debug, thiserror::Error)]
enum ResolveError {
    /// No provider is registered for this source.
    #[error("no playback provider for {0:?}")]
    NoProvider(mineral_model::SourceKind),

    /// The active playback attempt was cancelled.
    #[error("playback resolve cancelled")]
    Cancelled,

    #[error("local media lookup failed")]
    Local(#[from] JoinError),

    /// The provider failed to resolve the playback request.
    #[error("playback provider resolve failed")]
    Provider(#[from] mineral_playback::Error),
}

/// Current or gapless-prefetch ownership slot.
#[derive(Clone, Copy)]
enum PlaybackRole {
    /// User-visible current playback attempt.
    Current,

    /// Background gapless-prefetch attempt.
    Prefetch,
}

impl PlaybackRole {
    /// Returns the corresponding hook commit point.
    fn hook_mode(self) -> HookMode {
        match self {
            Self::Current => HookMode::Immediate,
            Self::Prefetch => HookMode::Prefetch,
        }
    }

    /// Returns whether this role is prefetch for stats.
    fn is_prefetch(self) -> bool {
        match self {
            Self::Current => false,
            Self::Prefetch => true,
        }
    }
}

/// Resolved plan plus Mineral-owned playback policy facts.
struct ResolvedPlan {
    /// Single-use source or local prepared playback.
    prepared: Box<dyn PreparedPlayback>,

    /// Playback-origin fact retained for snapshots and stats.
    origin: PlaybackOrigin,

    /// Whether prepared bytes may enter the song-id/quality cache.
    cacheable: bool,

    /// Complete local media file available for envelope calculation after audio handoff.
    local_path: Option<std::path::PathBuf>,
}

/// Provider/local resolution state presented to the hook exactly once.
enum Resolution {
    /// A single-use prepared playback is available.
    Playable(ResolvedPlan),

    /// Resolution failed before a prepared playback existed.
    Unplayable,
}

/// Starts resolve/hook/open for a current playback slot.
///
/// # Params:
///   - `player`: Playback owner.
///   - `song`: Current song snapshot.
///   - `slot`: Active current ownership slot.
pub(crate) fn start_current(player: &PlayerCore, song: Song, slot: PlaybackSlot) {
    spawn(player, song, slot, PlaybackRole::Current);
}

/// Starts resolve/hook/open for a gapless-prefetch slot.
///
/// # Params:
///   - `player`: Playback owner.
///   - `song`: Prefetched song snapshot.
///   - `slot`: Active prefetch ownership slot.
pub(crate) fn start_prefetch(player: &PlayerCore, song: Song, slot: PlaybackSlot) {
    spawn(player, song, slot, PlaybackRole::Prefetch);
}

/// Spawns one cancellation-scoped playback orchestration task.
fn spawn(player: &PlayerCore, song: Song, slot: PlaybackSlot, role: PlaybackRole) {
    let player = player.clone();
    tokio::spawn(async move {
        run(&player, song, slot, role).await;
    });
}

/// Executes resolve, hook, open, guard, and audio handoff for one slot.
async fn run(player: &PlayerCore, song: Song, slot: PlaybackSlot, role: PlaybackRole) {
    let resolution = match resolve(player, &song, &slot).await {
        Ok(plan) => {
            player.record_stream_resolution(
                &song.id,
                mineral_stats::StreamOutcome::Ok,
                role.is_prefetch(),
            );
            Resolution::Playable(plan)
        }
        Err(error) => {
            if slot.cancellation.is_cancelled() || !matches_slot(player, &slot, role) {
                return;
            }
            mineral_log::warn!(
                target: "playback",
                song_id = %song.id.qualified(),
                error = mineral_log::chain(&error),
                "playback resolve failed"
            );
            player.record_stream_resolution(
                &song.id,
                mineral_stats::StreamOutcome::Error,
                role.is_prefetch(),
            );
            Resolution::Unplayable
        }
    };
    if !matches_slot(player, &slot, role) {
        return;
    }
    let availability = match &resolution {
        Resolution::Playable(plan) => StreamAvailability::Playable(plan.prepared.direct_media()),
        Resolution::Unplayable => StreamAvailability::Unplayable,
    };
    let decision =
        crate::hook_bridge::decide_stream(player, &song, role.hook_mode(), availability).await;
    if !matches_slot(player, &slot, role) {
        return;
    }
    let Some(plan) = select_plan(player, &song, &slot, role, resolution, decision) else {
        return;
    };
    let direct = plan.prepared.direct_media().cloned();
    let ResolvedPlan {
        prepared,
        origin,
        cacheable,
        local_path,
    } = plan;
    let capture_path = cacheable
        .then(|| {
            player
                .media_cache()
                .capture_path(&song.id, player.playback_quality(), slot.instance_id)
        })
        .flatten();
    let mut options = OpenOptions::new(
        slot.cancellation.child_token(),
        player.playback_prefetch_bytes(),
    );
    if let Some(path) = &capture_path {
        options = options.capture_to(CaptureTarget::new(path.clone()));
    }
    let mut opened = tokio::select! {
        biased;
        () = slot.cancellation.cancelled() => return,
        result = prepared.open(options) => match result {
            Ok(opened) => opened,
            Err(error) => {
                if !slot.cancellation.is_cancelled() && matches_slot(player, &slot, role) {
                    mineral_log::warn!(
                        target: "playback",
                        song_id = %song.id.qualified(),
                        error = mineral_log::chain(&error),
                        "prepared playback open failed"
                    );
                    finish_unplayable(player, &song, &slot, role, local_path.as_deref());
                }
                return;
            }
        },
    };
    match opened.take_capture() {
        Some(capture) => spawn_capture_harvest(
            player,
            song.clone(),
            player.playback_quality(),
            opened.info().format.clone(),
            capture,
        ),
        None if capture_path.is_some() => {
            if let Some(path) = capture_path {
                drop(std::fs::remove_file(path));
            }
            mineral_log::warn!(
                target: "playback",
                song_id = %song.id.qualified(),
                "prepared playback ignored requested capture target"
            );
        }
        None => {}
    }
    if !matches_slot(player, &slot, role) {
        drop(opened);
        return;
    }
    let substituted = opened.info().substituted;
    let committed = match role {
        PlaybackRole::Current => start_opened_current(player, &slot, opened, direct, origin),
        PlaybackRole::Prefetch => {
            crate::gapless::arm_opened(player, song, &slot, opened, direct, origin)
        }
    };
    if committed {
        if let Some(path) = local_path {
            player.ensure_playback_envelope(&slot, path, substituted);
        } else if matches!(role, PlaybackRole::Current) {
            player.replay_current_envelope();
        }
    }
}

/// Waits for producer capture completion, then harvests the verified file into cache.
///
/// # Params:
///   - `player`: Playback owner.
///   - `song`: Song metadata used to build the readable cache path.
///   - `quality`: Cache quality key for this playback request.
///   - `format`: Prepared media format used for the cache extension.
///   - `capture`: Producer-owned completion receipt.
fn spawn_capture_harvest(
    player: &PlayerCore,
    song: Song,
    quality: mineral_model::BitRate,
    format: Option<mineral_model::AudioFormat>,
    capture: CaptureReceipt,
) {
    let player = player.clone();
    tokio::spawn(async move {
        match capture.wait().await {
            Ok(captured) => {
                mineral_log::info!(
                    target: "playback",
                    song_id = %song.id.qualified(),
                    bytes = captured.bytes(),
                    "playback capture completed"
                );
                crate::download::harvest_capture(
                    &player,
                    CaptureHarvest {
                        song,
                        quality,
                        format,
                        path: captured.into_path(),
                    },
                )
                .await;
            }
            Err(error) => {
                mineral_log::warn!(
                    target: "playback",
                    song_id = %song.id.qualified(),
                    error = mineral_log::chain(&error),
                    "playback capture failed"
                );
            }
        }
    });
}

/// Applies one hook decision to playable or unplayable resolution.
///
/// # Params:
///   - `player`: Playback owner.
///   - `song`: Target song snapshot.
///   - `slot`: Instance that requested the hook.
///   - `role`: Current or prefetch behavior on Skip/failure.
///   - `resolution`: Provider/local resolution outcome.
///   - `decision`: Single hook decision for the attempt.
fn select_plan(
    player: &PlayerCore,
    song: &Song,
    slot: &PlaybackSlot,
    role: PlaybackRole,
    resolution: Resolution,
    decision: HookDecision,
) -> Option<ResolvedPlan> {
    match decision {
        HookDecision::Continue => match resolution {
            Resolution::Playable(plan) => Some(plan),
            Resolution::Unplayable => {
                finish_unplayable(player, song, slot, role, None);
                None
            }
        },
        HookDecision::Rewrite(rewrite) => {
            let original = match &resolution {
                Resolution::Playable(plan) => plan.prepared.direct_media(),
                Resolution::Unplayable => None,
            };
            let Some(prepared) = crate::hook_bridge::rewrite_prepared(&song.id, original, &rewrite)
            else {
                finish_unplayable(player, song, slot, role, None);
                return None;
            };
            // Keep file location separate from cache/download provenance.
            let local_path = prepared
                .direct_media()
                .and_then(|media| media.locator().local_path())
                .map(std::path::Path::to_owned);
            let origin = PlaybackOrigin::Remote;
            if role.is_prefetch() {
                crate::gapless::record_prefetch(
                    player,
                    song.id.clone(),
                    crate::gapless::prefetch_source(local_path.as_deref()),
                    mineral_stats::PrefetchResolution::Rewritten,
                );
            }
            Some(ResolvedPlan {
                prepared,
                origin,
                cacheable: false,
                local_path,
            })
        }
        HookDecision::Skip { reason } => {
            crate::hook_bridge::apply_skip(player, slot, role.hook_mode(), &reason);
            None
        }
    }
}

/// Resolves local media first, then the song source provider.
async fn resolve(
    player: &PlayerCore,
    song: &Song,
    slot: &PlaybackSlot,
) -> Result<ResolvedPlan, ResolveError> {
    let lookup = player.clone();
    let candidate = song.clone();
    let local = spawn_blocking(move || {
        let hit = resolve_local(
            lookup.media_cache(),
            lookup.music_dir(),
            &candidate,
            lookup.playback_quality(),
        )?;
        let media = local_media(&candidate, &hit.path);
        Some(ResolvedPlan {
            prepared: DirectPreparedPlayback::boxed(media),
            origin: hit.origin,
            cacheable: false,
            local_path: Some(hit.path),
        })
    })
    .await?;
    if slot.cancellation.is_cancelled() {
        return Err(ResolveError::Cancelled);
    }
    if let Some(plan) = local {
        return Ok(plan);
    }
    let provider = player
        .playback()
        .get(song.source())
        .ok_or(ResolveError::NoProvider(song.source()))?;
    let request = PlaybackRequest::new(song.id.clone(), player.playback_quality());
    let prepared = tokio::select! {
        biased;
        () = slot.cancellation.cancelled() => {
            return Err(ResolveError::Cancelled);
        }
        result = provider.resolve(request, slot.cancellation.child_token()) => result?,
    };
    let local_path = prepared
        .direct_media()
        .and_then(|media| media.locator().local_path())
        .map(std::path::Path::to_owned);
    let local = local_path.is_some();
    Ok(ResolvedPlan {
        prepared,
        origin: PlaybackOrigin::Remote,
        cacheable: !local,
        local_path,
    })
}

/// Starts already-opened current media and updates snapshot/stats facts.
fn start_opened_current(
    player: &PlayerCore,
    slot: &PlaybackSlot,
    opened: OpenedMedia,
    direct: Option<DirectMedia>,
    origin: PlaybackOrigin,
) -> bool {
    let info = opened.info().clone();
    player.with_state(|state| {
        if !state
            .current_slot
            .as_ref()
            .is_some_and(|active| active.matches(slot.instance_id, &slot.song_id))
        {
            return false;
        }
        player.audio().play(opened);
        state.play_origin = Some(origin);
        player.enrich_from_media_info(&info, origin);
        state.media_info = Some(info);
        state.direct_media = direct;
        state.bump_current();
        true
    })
}

/// Returns whether the active role slot still owns an async completion.
fn matches_slot(player: &PlayerCore, slot: &PlaybackSlot, role: PlaybackRole) -> bool {
    player.with_state(|state| {
        let active = match role {
            PlaybackRole::Current => state.current_slot.as_ref(),
            PlaybackRole::Prefetch => state.prefetch.slot(),
        };
        active.is_some_and(|active| active.matches(slot.instance_id, &slot.song_id))
    })
}

/// Applies the established unresolved/open-failure behavior for one role.
///
/// # Params:
///   - `player`: Playback owner.
///   - `song`: Failed song.
///   - `slot`: Instance that failed.
///   - `role`: Current or prefetch failure behavior.
///   - `local_path`: 已解析出的文件路径(open 失败时)；resolve 失败时为 `None`。
fn finish_unplayable(
    player: &PlayerCore,
    song: &Song,
    slot: &PlaybackSlot,
    role: PlaybackRole,
    local_path: Option<&std::path::Path>,
) {
    match role {
        PlaybackRole::Current => player.with_state(|st| {
            if st
                .current_slot
                .as_ref()
                .is_some_and(|active| active.matches(slot.instance_id, &song.id))
            {
                crate::hook_bridge::finish_failed(player, song);
            }
        }),
        // 预取失败不走错误完播(当前曲还在响),记一条 prefetches(Failed) 裁决即可。
        PlaybackRole::Prefetch => crate::gapless::record_prefetch(
            player,
            song.id.clone(),
            crate::gapless::prefetch_source(local_path),
            mineral_stats::PrefetchResolution::Failed,
        ),
    }
}
