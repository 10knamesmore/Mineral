//! Current and prefetch playback orchestration from local/provider resolve through audio handoff.

use std::fs;
use std::path::{Path, PathBuf};

use mineral_model::{AudioFormat, BitRate, Song, SourceKind};
use mineral_playback::{
    CaptureReceipt, CaptureTarget, DirectMedia, DirectPreparedPlayback, Error as PlaybackError,
    OpenOptions, OpenedMedia, PlaybackRequest, PreparedPlayback,
};
use mineral_protocol::PlaybackOrigin;
use mineral_script::{HookDecision, HookMode};
use mineral_stats::{PrefetchResolution, PrefetchSource, StreamOutcome};
use tokio::task::JoinError;

use crate::download::{CaptureHarvest, harvest_capture};
use crate::gapless::{arm_opened, prefetch_source, record_prefetch};
use crate::hook_bridge::{
    StreamAvailability, apply_skip, decide_stream, finish_failed, rewrite_prepared,
};
use crate::playback_instance::PlaybackSlot;
use crate::player::{PlayerCore, PlayerHandle};
use crate::resolve::{local_media, resolve_local};

/// Failure to resolve a playable source for one song.
#[derive(Debug, thiserror::Error)]
enum ResolveError {
    /// No provider is registered for this source.
    #[error("no playback provider for {0:?}")]
    NoProvider(SourceKind),

    #[error("local media lookup failed")]
    Local(#[from] JoinError),

    /// The provider failed to resolve the playback request.
    #[error("playback provider resolve failed")]
    Provider(#[from] PlaybackError),
}

/// The slot and song snapshot used for one before-stream decision.
pub(crate) struct Attempt {
    slot: PlaybackSlot,

    song: Song,

    mode: HookMode,
}

pub(crate) struct Opened {
    media: OpenedMedia,

    direct: Option<DirectMedia>,

    origin: PlaybackOrigin,

    local_path: Option<PathBuf>,
}

/// Only the player actor can commit a worker result to audio or advance the queue.
pub(crate) enum Completion {
    Opened(Attempt, Box<Opened>),

    Skipped(Attempt, String),

    Failed(Attempt, PrefetchSource),
}

impl Completion {
    pub(crate) fn apply(self, core: &mut PlayerCore) {
        let attempt = match &self {
            Self::Opened(attempt, _) | Self::Skipped(attempt, _) | Self::Failed(attempt, _) => {
                attempt
            }
        };
        // Cancellation may race with a result already waiting in the actor's inbox.
        let active = match attempt.mode {
            HookMode::Immediate => core.state.current_slot.as_ref(),
            HookMode::Prefetch => core.state.prefetch.slot(),
        };
        if !active.is_some_and(|slot| {
            slot.matches(attempt.slot.instance_id, &attempt.song.id)
                && !slot.cancellation.is_cancelled()
        }) {
            return;
        }
        match self {
            Self::Opened(attempt, opened) => commit_opened(core, attempt, *opened),
            Self::Skipped(attempt, reason) => {
                apply_skip(core, &attempt.song.id, attempt.mode, &reason);
            }
            Self::Failed(attempt, source) => match attempt.mode {
                HookMode::Immediate => finish_failed(&core.handle, &attempt.song),
                HookMode::Prefetch => record_prefetch(
                    &core.handle,
                    attempt.song.id,
                    source,
                    PrefetchResolution::Failed,
                ),
            },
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
    local_path: Option<PathBuf>,
}

/// Starts resolve/hook/open for a current playback slot.
///
/// # Params:
///   - `player`: Playback owner.
///   - `song`: Current song snapshot.
///   - `slot`: Active current ownership slot.
pub(crate) fn start_current(player: &PlayerHandle, song: Song, slot: PlaybackSlot) {
    spawn(player, song, slot, HookMode::Immediate);
}

/// Starts resolve/hook/open for a gapless-prefetch slot.
///
/// # Params:
///   - `player`: Playback owner.
///   - `song`: Prefetched song snapshot.
///   - `slot`: Active prefetch ownership slot.
pub(crate) fn start_prefetch(player: &PlayerHandle, song: Song, slot: PlaybackSlot) {
    spawn(player, song, slot, HookMode::Prefetch);
}

/// Spawns one cancellation-scoped playback orchestration task.
fn spawn(player: &PlayerHandle, song: Song, slot: PlaybackSlot, mode: HookMode) {
    let handle = player.clone();
    let spawner = &player.inner.spawner;
    spawner.spawn("server.playback.prepare", async move {
        let attempt = Attempt { slot, song, mode };
        if let Some(result) = run(&handle, attempt).await {
            handle.playback_completed(result);
        }
    });
}

/// A failed resolve still gives the script one opportunity to supply playable media.
async fn run(player: &PlayerHandle, attempt: Attempt) -> Option<Completion> {
    let Attempt { song, slot, mode } = &attempt;
    let prefetch = *mode == HookMode::Prefetch;
    let resolution = match slot
        .cancellation
        .run_until_cancelled(resolve(player, song, slot))
        .await?
    {
        Ok(plan) => {
            player.record_stream_resolution(&song.id, StreamOutcome::Ok, prefetch);
            Some(plan)
        }
        Err(error) => {
            mineral_log::warn!(
                target: "playback",
                song_id = %song.id.qualified(),
                error = mineral_log::chain(&error),
                "playback resolve failed"
            );
            player.record_stream_resolution(&song.id, StreamOutcome::Error, prefetch);
            None
        }
    };
    let availability = match &resolution {
        Some(plan) => StreamAvailability::Playable(plan.prepared.direct_media()),
        None => StreamAvailability::Unplayable,
    };
    // A dispatched script hook records its outcome even if playback changes mid-call.
    let decision = decide_stream(player, song, *mode, availability).await;
    if slot.cancellation.is_cancelled() {
        return None;
    }
    let plan = match (decision, resolution) {
        (HookDecision::Continue, plan) => plan,
        (HookDecision::Skip { reason }, _) => return Some(Completion::Skipped(attempt, reason)),
        (HookDecision::Rewrite(rewrite), resolution) => {
            let original = resolution
                .as_ref()
                .and_then(|plan| plan.prepared.direct_media());
            rewrite_prepared(&song.id, original, &rewrite).map(|prepared| {
                let plan = ResolvedPlan::remote(prepared, /*cacheable*/ false);
                if prefetch {
                    record_prefetch(
                        player,
                        song.id.clone(),
                        prefetch_source(plan.local_path.as_deref()),
                        PrefetchResolution::Rewritten,
                    );
                }
                plan
            })
        }
    };
    let Some(plan) = plan else {
        return Some(Completion::Failed(attempt, PrefetchSource::Remote));
    };
    open(player, attempt, plan).await
}

async fn open(player: &PlayerHandle, attempt: Attempt, plan: ResolvedPlan) -> Option<Completion> {
    let Attempt { song, slot, .. } = &attempt;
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
    let mut opened = match slot
        .cancellation
        .run_until_cancelled(prepared.open(options))
        .await?
    {
        Ok(opened) => opened,
        Err(error) => {
            mineral_log::warn!(
                target: "playback",
                song_id = %song.id.qualified(),
                error = mineral_log::chain(&error),
                "prepared playback open failed"
            );
            return Some(Completion::Failed(
                attempt,
                prefetch_source(local_path.as_deref()),
            ));
        }
    };
    // A verified capture remains useful even when the actor has already moved to another slot.
    match (opened.take_capture(), capture_path) {
        (Some(capture), _) => spawn_capture_harvest(
            player,
            song.clone(),
            player.playback_quality(),
            opened.info().format.clone(),
            capture,
        ),
        (None, Some(path)) => {
            drop(fs::remove_file(path));
            mineral_log::warn!(
                target: "playback",
                song_id = %song.id.qualified(),
                "prepared playback ignored requested capture target"
            );
        }
        (None, None) => {}
    }
    Some(Completion::Opened(
        attempt,
        Box::new(Opened {
            media: opened,
            direct,
            origin,
            local_path,
        }),
    ))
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
    player: &PlayerHandle,
    song: Song,
    quality: BitRate,
    format: Option<AudioFormat>,
    capture: CaptureReceipt,
) {
    let handle = player.clone();
    let spawner = &player.inner.spawner;
    spawner.spawn("server.playback.capture", async move {
        match capture.wait().await {
            Ok(captured) => {
                mineral_log::info!(
                    target: "playback",
                    song_id = %song.id.qualified(),
                    bytes = captured.bytes(),
                    "playback capture completed"
                );
                harvest_capture(
                    &handle,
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

impl ResolvedPlan {
    /// A provider or hook can point at a local file without making it a cache/library hit.
    fn remote(prepared: Box<dyn PreparedPlayback>, cacheable: bool) -> Self {
        let local_path = prepared
            .direct_media()
            .and_then(|media| media.locator().local_path())
            .map(Path::to_owned);
        Self {
            prepared,
            origin: PlaybackOrigin::Remote,
            cacheable: cacheable && local_path.is_none(),
            local_path,
        }
    }
}

/// Resolves local media first, then the song source provider.
async fn resolve(
    player: &PlayerHandle,
    song: &Song,
    slot: &PlaybackSlot,
) -> Result<ResolvedPlan, ResolveError> {
    let lookup = player.clone();
    let candidate = song.clone();
    let local = player
        .inner
        .spawner
        .spawn_blocking("server.playback.resolve_local", move || {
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
    if let Some(plan) = local {
        return Ok(plan);
    }
    let provider = player
        .playback()
        .get(song.source())
        .ok_or(ResolveError::NoProvider(song.source()))?;
    let request = PlaybackRequest::new(song.id.clone(), player.playback_quality());
    let prepared = provider
        .resolve(request, slot.cancellation.child_token())
        .await?;
    Ok(ResolvedPlan::remote(prepared, /*cacheable*/ true))
}

fn commit_opened(core: &mut PlayerCore, attempt: Attempt, opened: Opened) {
    let Attempt { song, slot, mode } = attempt;
    let Opened {
        media,
        direct,
        origin,
        local_path,
    } = opened;
    let substituted = media.info().substituted;
    match mode {
        HookMode::Immediate => {
            let info = media.info().clone();
            core.handle.audio().play(media);
            core.state.play_origin = Some(origin);
            core.handle.enrich_from_media_info(&info, origin);
            core.state.media_info = Some(info);
            core.state.direct_media = direct;
            core.state.bump_current();
        }
        HookMode::Prefetch => {
            if !arm_opened(core, song, &slot, media, direct, origin) {
                return;
            }
        }
    }
    if let Some(path) = local_path {
        core.handle
            .ensure_playback_envelope(&slot, path, substituted);
    } else if mode == HookMode::Immediate {
        core.replay_current_envelope();
    }
}
