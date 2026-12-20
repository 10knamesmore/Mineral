//! 详情组件的布局准备：滚动边界、标题相位和图片需求在绘制之前确定。

use super::{body::album_widths, geometry, meta, track_table::TrackColumns};
use crate::app::channel_search::DetailRows;
use crate::components::frame::PrepareCx;
use crate::components::layout::shared::{marquee, thumbnails};
use crate::image::{ImageNeeds, ImageRenderPhase};
use crate::runtime::scroll::list::ScrollMotion;
use crate::runtime::state::{ArtistSection, DetailFrame, EntityRef, LibraryData, SearchPage};
use ratatui::layout::Rect;
use ratatui::widgets::{Block, Borders};

/// 准备当前详情帧及仍参与过渡的出发帧。
pub(crate) fn prepare(
    area: Rect,
    page: &mut SearchPage,
    library: &LibraryData,
    cx: &mut PrepareCx<'_>,
    cover_in_flight: bool,
) {
    let inner = Block::new().borders(Borders::ALL).inner(area);
    if inner.height < 2 || inner.width == 0 {
        return;
    }
    let phase = cx.image_phase;
    let motion = cx.motion;
    let ticks = cx.frame.cursor_ticks();
    let thumbnail_phase = thumbnails::thumbnail_phase(
        phase,
        motion,
        cx.frame.now,
        page.last_sel_change,
        std::time::Duration::from_millis(*cx.frame.config.cover().debounce_ms()),
    );
    let now = cx.frame.now;
    let theme = cx.frame.theme;
    let advance = cx.advance;
    let images = &mut cx.images;
    let Some(results) = page.active_results_mut() else {
        return;
    };
    let show_back = results.detail.depth() > 0;
    results.detail.prepare_visible(|frame, stable| {
        let (head, _, body) = geometry::split_frame(inner);
        let artist = matches!(frame.entity, EntityRef::Artist(_));
        let (cover, metadata, selected_cover) = geometry::split_head(head, artist);
        let phase = if stable {
            phase
        } else {
            ImageRenderPhase::Offscreen
        };
        if !cover_in_flight {
            images.display(frame.entity.cover(), cover, phase);
        }
        if let Some(area) = selected_cover {
            images.display(frame.selected_cover(library), area, phase);
        }
        meta::prepare(metadata, frame, library, theme, stable && show_back);
        let list_area = if frame.has_section_tabs() {
            geometry::split_artist_body(body).1
        } else {
            body
        };
        let motion = if stable && frame.section_eased().is_none() {
            motion
        } else {
            ScrollMotion::Frozen
        };
        let total = frame.list_len(library);
        frame.list_mut().prepare(
            total,
            usize::from(list_area.height.saturating_sub(1)),
            motion,
            ticks,
            advance,
        );
        let phase = if matches!(motion, ScrollMotion::Frozen) {
            ImageRenderPhase::Offscreen
        } else {
            thumbnail_phase
        };
        for section in frame.visible_sections() {
            prepare_rows(list_area, frame, library, section, images, phase, now);
        }
    });
}

/// 按该帧现有列布局准备一个可见窗口，未加载的数据不产生行需求。
fn prepare_rows(
    area: Rect,
    frame: &mut DetailFrame,
    library: &LibraryData,
    section: ArtistSection,
    images: &mut ImageNeeds<'_>,
    phase: ImageRenderPhase,
    now: std::time::Instant,
) {
    let Some((rows, list, title)) = frame.rows_for_title(library, section) else {
        return;
    };
    let show_cover = images.ready().supports_thumbnails();
    let total = rows.len();
    let viewport = usize::from(area.height.saturating_sub(1));
    let offset = list.offset(total, viewport);
    let visible = offset..offset.saturating_add(viewport).min(total);
    let cover_column = match rows {
        DetailRows::Tracks(tracks) => {
            let cols = TrackColumns::for_tracks(tracks)
                .with_thumbnails(show_cover)
                .for_width(area.width);
            let columns = marquee::resolve_column_rects(area, &cols.widths(), 2);
            if visible.contains(&list.sel())
                && let Some(song) = tracks.song(list.sel())
            {
                let width = columns
                    .get(cols.title_index())
                    .map_or(0, |column| column.width);
                marquee::prepare_song(title, song, width, now);
            }
            columns.get(1).copied()
        }
        DetailRows::Albums(_) => marquee::resolve_column_rects(area, &album_widths(show_cover), 2)
            .first()
            .copied(),
    };
    if show_cover && let Some(column) = cover_column {
        thumbnails::declare_table_thumbnails(
            images,
            column,
            visible.map(|index| rows.cover(index).map(|(_, url)| url)),
            phase,
        );
    }
}
