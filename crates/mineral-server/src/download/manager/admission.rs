//! Song admission and deduplication after commands or playlist expansion results arrive.

use mineral_model::{Playlist, PlaylistId, Song};
use mineral_protocol::{
    DownloadId, DownloadOrigin, DownloadStatus, FailureNotice, PlaylistRef, SongDownloadView,
};
use uuid::Uuid;

use super::state::{DownloadKey, ManagerState, SongDownload};
use crate::complete_playlist::Error as ExpansionError;
use crate::notify::Notifier;

/// Admits the fetched songs using the config in effect when expansion completes.
pub(super) fn apply_playlist(
    state: &mut ManagerState,
    notify: &Notifier,
    id: PlaylistId,
    result: Result<Playlist, ExpansionError>,
) {
    state.preparing_playlists.remove(&id);
    match result {
        Ok(playlist) => {
            let origin = DownloadOrigin::Playlist(PlaylistRef {
                id: playlist.id,
                name: playlist.name,
            });
            for entry in playlist.entries {
                admit_song(state, Box::new(entry.song), origin.clone());
            }
        }
        Err(error) => {
            mineral_log::warn!(target: "download", playlist_id = %id.qualified(), error = mineral_log::chain(&error), "playlist expansion failed");
            notify.failure(FailureNotice::PlaylistDownloadFailed { id });
        }
    }
}

/// Deduplicates queued/active identities without promoting an existing playlist row.
pub(super) fn admit_song(state: &mut ManagerState, song: Box<Song>, origin: DownloadOrigin) {
    let key = DownloadKey {
        song_id: song.id.clone(),
        quality: state.quality,
    };
    if let Some(existing) = state.dedup.get(&key) {
        mineral_log::info!(
            target: "download",
            download_id = %existing,
            song_id = %song.id.qualified(),
            source = song.source().name(),
            "download submission deduplicated"
        );
        return;
    }
    let id = DownloadId::new(Uuid::new_v4().to_string());
    let admission_order = state.next_admission;
    state.next_admission = state.next_admission.next();
    match &origin {
        DownloadOrigin::Direct => state.direct_queue.push_back(id.clone()),
        DownloadOrigin::Playlist(_) => state.playlist_queue.push_back(id.clone()),
    }
    let row = SongDownload {
        view: SongDownloadView {
            id: id.clone(),
            song,
            origin,
            status: DownloadStatus::Queued,
            quality: state.quality,
            bytes_done: 0,
            bytes_total: None,
            speed_bps: 0,
            failure: None,
        },
        key: key.clone(),
        admission_order,
    };
    mineral_log::info!(
        target: "download",
        download_id = %id,
        song_id = %key.song_id.qualified(),
        source = key.song_id.namespace().name(),
        "Song download admitted"
    );
    state.dedup.insert(key, id.clone());
    state.rows.insert(id, row);
    state.open_wave();
}
