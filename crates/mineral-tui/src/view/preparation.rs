//! 主视图的准备与只读借用：按页面组合调用组件准备，终端提交由主循环单独执行。

use crate::app::App;
use crate::components::layout::browse::lyrics;
use crate::components::layout::browse::spectrum::SpectrumPreparation;
use crate::components::layout::flight;
use crate::components::layout::shared::compute::{
    Areas, FullscreenLayout, compute, compute_fullscreen, compute_search,
};
use crate::components::layout::shared::transform;
use crate::components::lifecycle::{Component, ComponentView};
use crate::image::{CoverSlot, GlowFade, ImageContent, ImageNeeds, ImageRenderPhase};
use crate::render::ambient::{self, AmbientField};
use crate::render::anim::lerp_u16;
use crate::runtime::state::{AppState, CoverTransition};
use ratatui::layout::{Position, Rect};
use std::time::Instant;

/// 绘制所需的只读状态；不包含后端连接或终端输出能力。
pub(crate) struct FrameView<'a> {
    /// 本帧环境。
    pub(super) env: crate::components::frame::FrameEnv<'a>,

    /// 浏览页的两个列表视图。
    pub(super) browse: super::browse::BrowseView<'a>,

    /// 选中项详情视图。
    pub(super) selected:
        ComponentView<'a, crate::components::layout::browse::now_playing::NowPlayingView<'a>>,

    /// 歌词组件视图。
    pub(super) lyrics: ComponentView<'a, crate::components::layout::browse::lyrics::LyricsView<'a>>,

    /// 搜索结果与输入视图。
    pub(super) search: ComponentView<'a, crate::components::layout::search::SearchView<'a>>,

    /// 当前详情栈。
    pub(super) detail: crate::components::layout::search::detail::DetailView<'a>,

    /// 播放栏视图。
    pub(super) transport:
        ComponentView<'a, crate::components::layout::shared::transport::TransportView<'a>>,

    /// 顶栏事实。
    pub(super) status: crate::components::layout::shared::top_status::StatusInput<'a>,

    /// 频谱的本帧显示状态。
    pub(super) spectrum: &'a Component<crate::components::layout::browse::spectrum::SpectrumState>,

    /// 全屏页面过渡。
    pub(super) fullscreen: &'a crate::render::anim::Toggle,

    /// 全屏稳态、页面形变和封面飞行共用的布局端点。
    pub(super) fullscreen_areas: Areas,

    /// 氛围背景的揭示进度。
    pub(super) ambient_reveal: &'a crate::render::anim::TrailingToggle,

    /// 已就绪图片资源。
    pub(super) images: crate::image::ReadyImages<'a>,

    /// 在播歌曲，供全屏主封面使用。
    pub(super) playing: Option<&'a mineral_model::Song>,

    /// 全屏切歌封面的既定过渡。
    pub(super) cover_transition: Option<&'a CoverTransition>,

    pub(super) fullscreen_cover: &'a CoverSlot,

    pub(super) cover_glow: &'a GlowFade,

    /// 待机唱片的既定旋转相位。
    pub(super) vinyl: &'a crate::components::layout::shared::vinyl::VinylSpin,

    /// 已确定的搜索页面封面端点。
    pub(super) search_flight: Option<flight::FlightPlan>,

    /// 已确定的全屏页面封面端点。
    pub(super) fullscreen_flight: Option<flight::FlightPlan>,

    /// 各浮层内容的独立输入。
    pub(super) overlay_inputs: crate::app::overlays::input::OverlayInputs<'a>,

    /// 已采样的氛围动画。
    pub(super) ambient: &'a ambient::AmbientGradient,

    /// 本拍响度包络。
    pub(super) ambient_pulse: &'a ambient::LoudnessPulse,

    /// 浮层的只读显示状态。
    pub(super) overlays: &'a crate::components::popup::OverlayStack<crate::app::AppOverlay>,

    /// 已更新生命周期的通知。
    pub(super) notifications: &'a Component<crate::components::toast::notifications::Notifications>,

    /// 通知关闭键提示。
    pub(super) notice_hint: &'a str,

    /// 启动或退出的显示进度。
    pub(super) transition: &'a Option<crate::render::anim::Transition>,

    /// 整屏动画锚点。
    pub(super) launch_anchor: Option<Position>,
}

impl App {
    /// 根据当前尺寸准备一份可独立重复或省略绘制的显示状态。
    /// `advance` 只在逻辑时钟走过一拍时为真；输入、resize 和资源回填不额外推进动画。
    pub(crate) fn prepare_view(&mut self, area: Rect, now: Instant, advance: bool) {
        self.state.ui.frame_now = now;
        self.state.ui.frame_area = area;
        self.state.resources.images.begin_preparation();
        if advance {
            self.state.resources.images.advance_glow(now);
        }
        if !self.state.ui.browse.fullscreen.at_max() {
            self.state.ui.cover.transition = None;
            self.state.ui.cover.displayed = CoverSlot::Empty;
        }
        let layout = self.state.cfg.layout();
        let normal = compute(area, layout);
        self.state.ui.browse.fullscreen_layout = fullscreen_layout(&self.state);
        let search = compute_search(area, layout);
        let ambient_cfg = self.state.cfg.ambient();
        let field = (self.state.ui.browse.ambient_reveal.active()
            && (*ambient_cfg.enabled() || !self.ambient.settled_at_base()))
        .then(|| ambient::rgb_of(self.theme.base))
        .flatten()
        .map(|base| {
            AmbientField::new(
                area,
                &self.ambient,
                base,
                ambient_cfg,
                self.state.ui.browse.ambient_reveal.progress(),
                self.ambient_pulse.level_permille(ambient_cfg.pulse()),
            )
        });
        let background = self.theme.background;
        let sample = |rect: Rect| {
            field.as_ref().map_or(background, |field| {
                field.color_at(rect.x + rect.width / 2, rect.y + rect.height / 2)
            })
        };
        let (spectrum_area, transport_area) = if !self.state.ui.browse.fullscreen.at_min() {
            let full = compute_fullscreen(area, layout, self.state.ui.browse.fullscreen_layout);
            if self.state.ui.browse.fullscreen.at_max() {
                if let Some(cover) = full.cover {
                    prepare_fullscreen_cover(cover, full.cover, &mut self.state, advance);
                }
                if let Some(lyric) = full.lyrics {
                    crate::view::lyrics::prepare(
                        lyric,
                        &mut self.state,
                        &self.theme,
                        lyrics::LyricMode::Immersive,
                        sample,
                        advance,
                    );
                }
                (full.spectrum, full.transport)
            } else {
                let current = transform::morph_areas(
                    &normal,
                    &full,
                    self.state.ui.browse.fullscreen.eased_in_out(),
                );
                let flight = crate::view::flight::plan_fullscreen(&normal, &full, &self.state);
                crate::view::browse::prepare(normal.left, &mut self.state, &self.theme, advance);
                if let Some(right) = normal.right {
                    crate::view::now_playing::prepare(
                        right,
                        &mut self.state,
                        &self.theme,
                        flight.is_some(),
                        advance,
                    );
                }
                if let Some(plan) = flight {
                    if let Some(slot) = full.cover {
                        prepare_fullscreen_glow(slot, &mut self.state, advance);
                    }
                    let mut images = ImageNeeds::new(self.state.resources.images.ready());
                    flight::prepare(
                        &plan,
                        &mut images,
                        self.state.ui.browse.fullscreen.eased_in_out(),
                    );
                    self.state.resources.images.reconcile(images.finish());
                } else if let Some(cover) = current.cover {
                    prepare_fullscreen_cover(cover, full.cover, &mut self.state, advance);
                }
                if let Some(lyric) = normal.lyrics {
                    crate::view::lyrics::prepare(
                        lyric,
                        &mut self.state,
                        &self.theme,
                        lyrics::LyricMode::Compact,
                        sample,
                        advance,
                    );
                }
                if let Some(lyric) = full.lyrics {
                    crate::view::lyrics::prepare(
                        lyric,
                        &mut self.state,
                        &self.theme,
                        lyrics::LyricMode::Immersive,
                        sample,
                        advance,
                    );
                }
                (current.spectrum, current.transport)
            }
        } else if !self.state.ui.channel_search.active.at_min() {
            let moving = !self.state.ui.channel_search.active.at_max();
            let flight = moving
                .then(|| crate::view::flight::plan(&normal, &search, &self.state))
                .flatten();
            if moving {
                crate::view::browse::prepare(normal.left, &mut self.state, &self.theme, advance);
                if let Some(right) = normal.right {
                    crate::view::now_playing::prepare(
                        right,
                        &mut self.state,
                        &self.theme,
                        flight.is_some(),
                        advance,
                    );
                }
                if let Some(lyric) = normal.lyrics {
                    crate::view::lyrics::prepare(
                        lyric,
                        &mut self.state,
                        &self.theme,
                        lyrics::LyricMode::Compact,
                        sample,
                        advance,
                    );
                }
            }
            crate::view::search::prepare(
                search.left,
                search.right,
                &mut self.state,
                &self.theme,
                flight.is_some(),
                advance,
            );
            if let Some(plan) = flight {
                let mut images = ImageNeeds::new(self.state.resources.images.ready());
                flight::prepare(
                    &plan,
                    &mut images,
                    self.state.ui.channel_search.active.eased_in_out(),
                );
                self.state.resources.images.reconcile(images.finish());
            }
            let current = transform::morph_search(
                &normal,
                &search,
                self.state.ui.channel_search.active.eased_in_out(),
            );
            (
                if moving { normal.spectrum } else { None },
                current.transport,
            )
        } else {
            crate::view::browse::prepare(normal.left, &mut self.state, &self.theme, advance);
            if let Some(right) = normal.right {
                crate::view::now_playing::prepare(
                    right,
                    &mut self.state,
                    &self.theme,
                    false,
                    advance,
                );
            }
            if let Some(lyric) = normal.lyrics {
                crate::view::lyrics::prepare(
                    lyric,
                    &mut self.state,
                    &self.theme,
                    lyrics::LyricMode::Compact,
                    sample,
                    advance,
                );
            }
            (normal.spectrum, normal.transport)
        };
        let mut cx = crate::components::frame::PrepareCx {
            frame: crate::components::frame::FrameEnv {
                config: &self.state.cfg,
                theme: &self.theme,
                now,
            },
            images: ImageNeeds::new(self.state.resources.images.ready()),
            motion: crate::runtime::scroll::list::ScrollMotion::Frozen,
            image_phase: self.state.image_render_phase(),
            advance,
        };
        if let Some(area) = spectrum_area {
            let fullscreen = self.state.ui.browse.fullscreen.eased_in_out();
            let outro_gain = if fullscreen > 0 {
                super::lyrics::input(&self.state.models.playback, &self.state.models.library)
                    .outro(self.state.cfg.lyrics())
                    .map_or(1000, |outro| {
                        lerp_u16(1000, outro.spectrum_gain, fullscreen)
                    })
            } else {
                1000
            };
            self.state.ui.spectrum.prepare(
                area,
                SpectrumPreparation {
                    fullscreen,
                    outro_gain,
                },
                &mut cx,
            );
        } else {
            self.state.ui.spectrum.hide();
        }
        self.state
            .ui
            .transport
            .prepare(transport_area, &self.state.models.playback, &mut cx);
        self.state.resources.images.reconcile(cx.images.finish());
        if self.transition.is_none() {
            self.overlays
                .prepare_content(area, &mut self.state, &self.theme, advance);
        }
        self.state.resources.images.finish_preparation();
    }

    /// 只借出绘制所需的状态；该借用存续期间不能更新应用。
    pub(crate) fn frame_view(&self) -> ComponentView<'_, FrameView<'_>> {
        let state = &self.state;
        let theme = &self.theme;
        let normal = compute(state.ui.frame_area, state.cfg.layout());
        let fullscreen_areas = compute_fullscreen(
            state.ui.frame_area,
            state.cfg.layout(),
            state.ui.browse.fullscreen_layout,
        );
        let env = crate::components::frame::FrameEnv {
            config: &state.cfg,
            theme,
            now: state.ui.frame_now,
        };
        state.ui.bind_view(env, |_| FrameView {
            env,
            browse: super::browse::view(state, theme),
            selected: super::now_playing::view(state, theme),
            lyrics: super::lyrics::view(state, theme),
            search: super::search::view(state, theme),
            detail: super::search::detail_view(state, theme),
            transport: super::transport::view(state, theme),
            status: super::status::input(state),
            spectrum: &state.ui.spectrum,
            fullscreen: &state.ui.browse.fullscreen,
            fullscreen_areas,
            ambient_reveal: &state.ui.browse.ambient_reveal,
            images: state.resources.images.ready(),
            playing: state.models.playback.track.as_ref(),
            cover_transition: state.ui.cover.transition.as_ref(),
            fullscreen_cover: &state.ui.cover.displayed,
            cover_glow: &state.ui.cover.glow,
            vinyl: &state.ui.vinyl,
            search_flight: (!state.ui.channel_search.active.settled())
                .then(|| {
                    super::flight::plan(
                        &normal,
                        &compute_search(state.ui.frame_area, state.cfg.layout()),
                        state,
                    )
                })
                .flatten(),
            fullscreen_flight: (!state.ui.browse.fullscreen.settled())
                .then(|| super::flight::plan_fullscreen(&normal, &fullscreen_areas, state))
                .flatten(),
            overlay_inputs: crate::app::overlays::input::all(state),
            ambient: &self.ambient,
            ambient_pulse: &self.ambient_pulse,
            overlays: &self.overlays,
            notifications: &self.notifications,
            notice_hint: &self.notice_hint,
            transition: &self.transition,
            launch_anchor: self.launch_anchor,
        })
    }
}

/// 空行集确认无歌词；新曲尚未返回歌词时，维持全屏封面的位置。
fn fullscreen_layout(state: &AppState) -> FullscreenLayout {
    let browse = &state.ui.browse;
    if !*state.cfg.layout().fs_center_without_lyrics()
        || browse.fullscreen.at_min()
        || state.models.playback.track.is_none()
    {
        return FullscreenLayout::Lyrics;
    }
    match (state.current_lines(), browse.fullscreen_layout) {
        (Some([]), _) | (None, FullscreenLayout::Album) => FullscreenLayout::Album,
        (Some(_), _) => FullscreenLayout::Lyrics,
        (None, _) => FullscreenLayout::PendingLyrics,
    }
}

/// 进全屏时由页面进度接管渐变，提前放好目标色。切歌中途退出时保留正在显示的颜色。
fn prepare_fullscreen_glow(slot: Rect, state: &mut AppState, advance: bool) {
    let images = state.resources.images.ready();
    let url = state
        .models
        .playback
        .track
        .as_ref()
        .and_then(|track| track.cover_url.as_ref());
    let fullscreen = state.ui.browse.fullscreen.at_max();
    let settings = state.cfg.cover().glow().fullscreen();
    let glow = &mut state.ui.cover.glow;
    let duration = if fullscreen || (glow.progress().is_some() && url.is_some()) {
        *settings.fade_ms()
    } else {
        0
    };
    images.prepare_glow(
        glow,
        images.fullscreen_cover_area(slot),
        url,
        settings.enabled().then_some(duration),
        advance,
    );
}

/// 全屏封面准备：实际显示保活与稳定尺寸预热分别声明。
fn prepare_fullscreen_cover(area: Rect, steady: Option<Rect>, state: &mut AppState, advance: bool) {
    prepare_fullscreen_glow(area, state, advance);
    let images = state.resources.images.ready();
    let area = images.fullscreen_cover_area(area);
    let steady = steady.map(|slot| images.fullscreen_cover_area(slot));
    let url = state
        .models
        .playback
        .track
        .as_ref()
        .and_then(|track| track.cover_url.as_ref());
    if state.ui.browse.fullscreen.at_max() {
        state.ui.cover.prepare(
            url,
            state.models.playback.advance,
            area,
            images,
            &state.cfg,
            advance,
        );
        if let Some(active) = &state.ui.cover.transition {
            let content = active.content(state.cfg.cover_transition());
            state
                .resources
                .images
                .prepare_display(content, area, ImageRenderPhase::Stable);
            if Some(&active.to_url) != url
                && let Some(url) = url
            {
                state.resources.images.prepare(url, area);
            }
        } else {
            let mut needs = ImageNeeds::new(images);
            state
                .ui
                .cover
                .displayed
                .prepare(&mut needs, url, area, ImageRenderPhase::Stable);
            state.resources.images.reconcile(needs.finish());
        }
        let urls = state
            .queue_neighbor_indexes(*state.cfg.prefetch().prewarm_ahead())
            .into_iter()
            .filter_map(|index| {
                state
                    .models
                    .queue
                    .songs
                    .get(index)
                    .and_then(|song| song.cover_url.clone())
            })
            .collect::<Vec<_>>();
        for url in urls {
            state.resources.images.prepare(&url, area);
        }
    } else {
        state.resources.images.prepare_display(
            ImageContent::Display { url },
            area,
            ImageRenderPhase::Resizing,
        );
        if let (Some(url), Some(steady)) = (url, steady) {
            let mut images = ImageNeeds::new(state.resources.images.ready());
            if state.ui.browse.fullscreen.on() {
                images.prewarm(url, steady);
            }
            let end = Some((url, steady));
            images.cover_fade(
                end,
                end,
                images.ready().square_area(area),
                state.ui.browse.fullscreen.eased_in_out(),
            );
            state.resources.images.reconcile(images.finish());
        }
    }
}
