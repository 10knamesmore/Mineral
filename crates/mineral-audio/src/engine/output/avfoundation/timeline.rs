//! AVFoundation owns the presentation clock. The engine thread serializes
//! enqueue, clock observations and flushes with playback commands.

use mineral_common::revision::Revision;

use super::renderer::Renderer;
use crate::decoder::PcmFormat;
use crate::engine::render::{Decoding, PlaybackState, SharedPlayback, Track};
use crate::{Error, Result};

// Bound the old audio left after a seek while allowing for the AirPods
// presentation offset (~190 ms) and the pump and decoder ticks.
const QUEUE_WINDOW_MS: u64 = 300;

pub(crate) struct Stream {
    renderer: Renderer,

    /// Frame timestamps on the continuous renderer clock, relative to the last flush.
    presented: i64,

    submitted: i64,

    /// Frames before this timestamp belong to the previous seek position.
    /// They are already in AVFoundation and absent from the rewound track.
    seek_boundary: Option<i64>,

    window_frames: usize,

    current: Option<(u64, Revision)>,

    queued_next: Option<u64>,

    samples: Vec<f32>,

    pub(crate) running: bool,

    /// A Bluetooth clock can start below zero. Its movement counts as progress
    /// for the watchdog even before the first media frame is presented.
    last_clock: Option<i64>,

    pub(crate) progress: Revision,
}

impl Stream {
    pub(crate) fn new(rate: u32, uid: Option<&str>) -> Result<Self> {
        Ok(Self {
            renderer: Renderer::new(rate, uid)?,
            presented: 0,
            submitted: 0,
            seek_boundary: None,
            window_frames: usize::try_from((u64::from(rate) * QUEUE_WINDOW_MS).div_ceil(1_000))
                .map_err(|source| Error::BufferCapacity { source })?,
            current: None,
            queued_next: None,
            samples: Vec::new(),
            running: false,
            last_clock: None,
            progress: Revision::default(),
        })
    }

    pub(crate) fn reset(&mut self) {
        self.renderer.pause();
        self.renderer.flush();
        self.running = false;
        self.last_clock = None;
        self.presented = 0;
        self.submitted = 0;
        self.seek_boundary = None;
        self.queued_next = None;
    }

    fn elapsed(&mut self, flush: Option<i64>) -> Result<usize> {
        if !self.running {
            return Ok(0);
        }
        let clock = flush.unwrap_or_else(|| self.renderer.position());
        if self.last_clock.replace(clock) != Some(clock) {
            self.progress = self.progress.next();
        }
        let position = clock.clamp(self.presented, self.submitted);
        let start = self.seek_boundary.unwrap_or(self.presented);
        let elapsed = usize::try_from((position - start).max(0))
            .map_err(|source| Error::BufferCapacity { source })?;
        if self.seek_boundary.is_some() && position >= start {
            mineral_log::debug!(target: "audio", boundary_frame = start, position, "renderer clock reached seek boundary");
            self.seek_boundary = None;
        }
        self.presented = position;
        Ok(elapsed)
    }

    /// Account for the tail played while the new device was opening.
    pub(crate) fn suspend(&mut self, playback: &SharedPlayback, pcm: PcmFormat) -> Result<()> {
        self.renderer.pause();
        let elapsed = self.elapsed(self.renderer.check()?)?;
        self.running = false;
        let mut state = playback.state.lock();
        if self.current == current_key(&state) && self.seek_boundary.is_none() {
            state.consume(elapsed, pcm, |_| {});
        }
        Ok(())
    }

    pub(crate) fn pump(&mut self, playback: &SharedPlayback, pcm: PcmFormat) -> Result<()> {
        let flush = self.renderer.check()?;
        let (current, replaced_next, paused, gain) = {
            let state = playback.state.lock();
            let replaced_next = self
                .queued_next
                .is_some_and(|id| next_track(&state).is_none_or(|next| next.id != id));
            (current_key(&state), replaced_next, state.paused, state.gain)
        };
        let changed = self.current != current;
        // A full flush tears down the spatial mixer. Append the seek result
        // behind the short outstanding tail while the decoder refills in parallel.
        let splice = changed
            && self.running
            && !paused
            && self.queued_next.is_none()
            && self
                .current
                .zip(current)
                .is_some_and(|(old, new)| old.0 == new.0);
        if splice {
            self.seek_boundary = Some(self.submitted);
            mineral_log::debug!(target: "audio", boundary_frame = self.submitted, "scheduling seek on running renderer");
        }
        if self.running && (paused || replaced_next) {
            self.renderer.pause();
        }
        let reset_track = changed && !splice;
        let mut elapsed = if reset_track { 0 } else { self.elapsed(flush)? };
        if reset_track
            || (paused && self.seek_boundary.is_some())
            || replaced_next
            || flush.is_some()
            || (self.running && self.presented == self.submitted)
        {
            // The timebase keeps moving on starvation or route changes. Restart
            // at the first retained sample, without counting the gap as music.
            self.reset();
        }
        let outstanding = usize::try_from(self.submitted - self.presented)
            .map_err(|source| Error::BufferCapacity { source })?;
        let queued = usize::try_from(self.submitted - self.seek_boundary.unwrap_or(self.presented))
            .map_err(|source| Error::BufferCapacity { source })?;
        let channels = usize::from(pcm.channels.get());
        let writable = if !paused && self.renderer.ready() {
            self.window_frames.saturating_sub(outstanding) * channels
        } else {
            0
        };
        {
            let mut state = playback.state.lock();
            if replaced_next
                && let Some(track) = state.current.and_then(|slot| state.track(slot).as_ref())
            {
                // Frames from the cancelled next song do not belong to its replacement.
                elapsed = elapsed.min(track.samples.len() / usize::from(pcm.channels.get()));
            }
            let was_rendering = state.rendering;
            if self.seek_boundary.is_none() {
                state.consume(elapsed, pcm, |_| {});
            }
            self.current = current_key(&state);
            if self.queued_next == self.current.map(|(id, _)| id) {
                self.queued_next = None;
            }
            self.prepare(&mut state, queued * channels, writable);
            state.rendering =
                !state.paused && (elapsed > 0 || (was_rendering && self.running && queued > 0));
        }
        if paused {
            self.running = false;
            return Ok(());
        }
        self.renderer.set_volume(gain);
        if !self.samples.is_empty() {
            self.renderer.enqueue(&self.samples, self.submitted)?;
            self.submitted += i64::try_from(self.samples.len() / channels)
                .map_err(|source| Error::BufferCapacity { source })?;
        }
        if !self.running && self.submitted > self.presented {
            self.renderer.play(self.presented);
            self.running = true;
            // Start the watchdog interval after play returns. Flushing the spatial
            // mixer can itself consume most of the previous interval.
            self.progress = self.progress.next();
        }
        Ok(())
    }

    fn prepare(&mut self, state: &mut PlaybackState, mut queued: usize, writable: usize) {
        self.samples.clear();
        let mut enqueue = writable > 0 && !state.paused;
        for (slot, is_next) in [(state.current, false), (state.next, true)] {
            let Some(track) = slot.and_then(|slot| state.track_mut(slot).as_mut()) else {
                break;
            };
            let retained = queued.min(track.samples.len());
            queued -= retained;
            track.submitted_samples = retained;
            if enqueue && !matches!(track.decoding, Decoding::Failed(_)) {
                let extra = (track.samples.len() - retained).min(writable - self.samples.len());
                self.samples
                    .extend(track.samples.iter().skip(retained).take(extra));
                track.submitted_samples += extra;
                if is_next && track.submitted_samples > 0 {
                    self.queued_next = Some(track.id);
                }
            }
            enqueue &= matches!(track.decoding, Decoding::Ended);
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.renderer.pause();
        self.renderer.flush();
    }
}

fn current_key(state: &PlaybackState) -> Option<(u64, Revision)> {
    let track = state.track(state.current?).as_ref()?;
    Some((track.id, track.generation))
}

fn next_track(state: &PlaybackState) -> Option<&Track> {
    state
        .track(state.next?)
        .as_ref()
        .filter(|track| !matches!(track.decoding, Decoding::Failed(_)))
}
