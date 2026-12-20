//! Song details and catalog/library identity resolution without acquiring media.

use mineral_model::{Song, SongId};

use super::data::{ResourceId, ResourceKind, SongResource};
use super::request::{SongRelationships, resource_id};
use super::{MetadataClient, mapping};
use crate::{Error, Result};

fn is_catalog_song_id(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

/// The Apple identity accepted by playback asset requests.
pub(crate) enum SongIdentity {
    /// A catalog recording, including a library song's catalog equivalent.
    Catalog(String),

    /// A library recording without a mapped catalog resource.
    Library(String),
}

impl MetadataClient {
    /// Preserve the requested IDs even when metadata comes from a catalog equivalent.
    pub(crate) async fn songs_detail(&self, ids: &[SongId]) -> Result<Vec<Song>> {
        let catalog = ids
            .iter()
            .map(SongId::as_str)
            .filter(|id| is_catalog_song_id(id));
        let mut details = self
            .catalog_songs(catalog, SongRelationships::ArtistsAndAlbums)
            .await?;
        let mut songs = Vec::with_capacity(ids.len());
        for id in ids {
            let value = id.as_str();
            let resource = if let Some(resource) = details.get(value) {
                resource
            } else if is_catalog_song_id(value) {
                return Err(Error::Http { status: 404 });
            } else {
                let address = resource_id(ResourceKind::Song, value)?;
                let resource = self.resource(&address).await?;
                details.entry(value.to_owned()).or_insert(resource)
            };
            let mut song = mapping::song(resource);
            song.id = id.clone();
            songs.push(song);
        }
        Ok(songs)
    }

    /// Numeric catalog IDs need no lookup; library IDs may resolve to a catalog recording.
    pub(crate) async fn song_identity(&self, id: &SongId) -> Result<SongIdentity> {
        let value = id.as_str();
        if is_catalog_song_id(value) {
            return Ok(SongIdentity::Catalog(value.to_owned()));
        }
        let address = resource_id(ResourceKind::Song, value)?;
        let resource: SongResource = self.resource(&address).await?;
        Ok(match &resource.recording().id {
            ResourceId::Catalog(id) => SongIdentity::Catalog(id.clone()),
            ResourceId::Library(id) => SongIdentity::Library(id.clone()),
        })
    }
}
