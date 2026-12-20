//! 将播放镜像投影为 UI 状态:轻量字段每帧更新,队列与当前曲按版本替换。

use super::App;

impl App {
    /// 模式、来源和游标可独立变化。队列和当前曲按各自版本从同一次镜像读取中取得。
    pub(crate) fn sync_player(&mut self) {
        let models = &mut self.state.models;
        let known = models.versions;
        let mut queue = None;
        let mut current = None;
        self.client.with_player(&mut |player| {
            models.playback.mode = player.play_mode();
            models.playback.play_origin = player.play_origin();
            models.queue.cursor = player.cursor();
            models.versions = player.versions();
            if models.versions.queue != known.queue {
                queue = Some(player.queue().to_vec());
            }
            if models.versions.current != known.current {
                current = player.current().cloned();
            }
        });

        self.state
            .ui
            .transport
            .sync_mode(models.playback.mode, self.state.cfg.animation());
        if let Some(songs) = queue {
            if let Some(previous) = self.queue_cursor_memo.take() {
                mineral_log::debug!(
                    target: "tui",
                    previous,
                    queue_version = ?models.versions.queue,
                    "cleared remembered queue position after queue replacement"
                );
            }
            models.queue.songs = songs;
            self.overlays.clamp_queue(models.queue.songs.len());
            self.advance_queue_edits();
        }
        if let Some(current) = current {
            let ticks = self.state.waveform_reveal_ticks();
            let playback = &mut self.state.models.playback;
            playback.track = current.current_song;
            playback.advance = current.advance;
            playback.direct_media = current.direct_media;
            playback.media_info = current.media_info;
            let song_id = playback.track.as_ref().map(|song| song.id.clone());
            playback.sync_envelope(song_id, current.current_envelope, ticks);
            if let (Some(id), Some(lyrics)) =
                (current.current_lyrics_song_id, current.current_lyrics)
            {
                self.state.models.library.lyrics.entry(id).or_insert(lyrics);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use mineral_common::revision::Revision;
    use mineral_protocol::{AdvanceKind, CurrentSync, PlayMode, PlayerSync, PlayerVersions};

    use crate::test_support::{app_with_queue, endserenading, sync_player};

    /// 四档模式都能仅靠轻段更新,重段缺席时保留已有队列与当前曲。
    #[test]
    fn light_only_sync_keeps_queue_and_current() -> color_eyre::Result<()> {
        let mut app = app_with_queue(6, /*current_idx*/ 2)?;
        let queue_before = app.state.models.queue.songs.clone();
        let current_before = app.state.models.playback.track.clone();
        assert!(current_before.is_some(), "前置:有在播歌");

        for mode in [
            PlayMode::Shuffle,
            PlayMode::RepeatAll,
            PlayMode::RepeatOne,
            PlayMode::Sequential,
        ] {
            let sync = PlayerSync {
                play_mode: mode,
                ..Default::default()
            };
            sync_player(&mut app, sync);

            assert_eq!(app.state.models.playback.mode, mode);
            assert_eq!(
                app.state.models.queue.songs, queue_before,
                "queue 应保持原值"
            );
            assert_eq!(
                app.state.models.playback.track, current_before,
                "current 应保持原值"
            );
        }
        Ok(())
    }

    /// 进入档位随 current 段到达并留在镜像里(重段缺席不改它),供切歌转场定向。
    #[test]
    fn current_advance_follows_current_segment() -> color_eyre::Result<()> {
        let mut app = app_with_queue(2, /*current_idx*/ 0)?;
        let song = app
            .state
            .models
            .queue
            .songs
            .first()
            .cloned()
            .ok_or_else(|| color_eyre::eyre::eyre!("前置:队列应有歌"))?;
        let sync = PlayerSync {
            versions: PlayerVersions {
                queue: None,
                current: Some(Revision::default().next()),
            },
            current: Some(CurrentSync {
                current_song: Some(song),
                advance: Some(AdvanceKind::Prev),
                ..Default::default()
            }),
            ..Default::default()
        };
        sync_player(&mut app, sync);
        assert_eq!(app.state.models.playback.advance, Some(AdvanceKind::Prev));

        // 轻段同步(无 current 重段)不碰它——档位描述的是当前这首歌。
        app.sync_player();
        assert_eq!(
            app.state.models.playback.advance,
            Some(AdvanceKind::Prev),
            "重段缺席应保留"
        );
        Ok(())
    }

    /// 队列变化时，界面记录本次应用的版本。
    #[test]
    fn sync_with_sections_replaces_and_records_versions() -> color_eyre::Result<()> {
        let mut app = app_with_queue(2, /*current_idx*/ 0)?;
        let versions = PlayerVersions {
            queue: Some(Revision::default().next()),
            current: Some(Revision::default().next().next()),
        };
        let sync = PlayerSync {
            versions,
            queue: Some(endserenading(4)),
            ..Default::default()
        };
        sync_player(&mut app, sync);
        assert_eq!(
            app.state.models.queue.songs.len(),
            4,
            "queue 重段应整体替换"
        );
        assert_eq!(app.state.models.versions, versions, "记录界面已应用的版本");
        Ok(())
    }
}
