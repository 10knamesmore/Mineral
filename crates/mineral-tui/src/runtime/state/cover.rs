//! 当前播放封面的配色身份与全屏切歌转场；图片资源由图片引擎持有。

use mineral_model::MediaUrl;
use mineral_protocol::AdvanceKind;
use ratatui::layout::Rect;

use crate::config::{CoverTransitionConfig, CoverTransitionStyle, TuiConfig};
use crate::image::{BlendStyle, CoverSlot, GlowFade, ImageContent, ReadyImages};
use crate::render::anim::{Transition, ticks16_from_ms};
use crate::render::palette::CoverPalette;

/// 已应用到频谱、动态主题与氛围背景的封面配色。
/// 色板缺失表示该封面已完成取色但没有可用颜色，不能当成仍在加载。
pub(crate) struct AppliedCoverPalette {
    pub(crate) url: MediaUrl,

    /// 独立保留正在使用的色板，解码缓存逐出不改变屏上的配色目标。
    pub(crate) palette: Option<CoverPalette>,
}

/// 全屏切歌时正在过渡的两张封面。
#[derive(Clone, PartialEq)]
pub(crate) struct CoverTransition {
    pub(crate) from_url: MediaUrl,

    pub(crate) to_url: MediaUrl,

    /// 上一首反向推进，其余进入方式沿下一首方向。
    pub(crate) advance: Option<AdvanceKind>,

    pub(crate) anim: Transition,
}

impl CoverTransition {
    /// 准备和绘制使用同一对封面与同一帧进度。
    pub(crate) fn content(&self, config: &CoverTransitionConfig) -> ImageContent<'_> {
        ImageContent::Blend {
            from: &self.from_url,
            to: &self.to_url,
            progress: self.anim.eased_in_out(),
            style: BlendStyle::from(config),
            advance: self.advance,
        }
    }
}

/// 根界面的封面显示状态，与下载、编码和资源逐出生命周期独立。
#[derive(Default)]
pub(crate) struct CoverPresentation {
    pub(crate) glow: GlowFade,

    pub(crate) applied_palette: Option<AppliedCoverPalette>,

    pub(crate) transition: Option<CoverTransition>,

    pub(crate) displayed: CoverSlot,
}

impl CoverPresentation {
    /// 在全屏布局确定后选择封面。Kitty 新图的目标尺寸就绪后才开始计时。
    pub(crate) fn prepare(
        &mut self,
        current_cover: Option<&MediaUrl>,
        advance: Option<AdvanceKind>,
        area: Rect,
        images: ReadyImages<'_>,
        cfg: &TuiConfig,
        tick: bool,
    ) {
        let config = cfg.cover_transition();
        if tick && let Some(active) = self.transition.as_mut() {
            active.anim.tick();
            if active.anim.at_max() {
                self.transition = None;
            }
        }
        let previous = self.displayed.url().cloned();
        self.displayed.select(
            images,
            area,
            current_cover,
            config.enabled().then_some(*config.duration_ms()),
            tick,
        );
        if previous.as_ref() == self.displayed.url() {
            return;
        }
        self.transition = None;
        let (Some(from_url), Some(to_url)) = (previous, self.displayed.url()) else {
            return;
        };
        if !*config.enabled()
            || !images.contains_decoded(&from_url)
            || !images.contains_decoded(to_url)
            || (*config.style() == CoverTransitionStyle::Slide
                && (images.same_picture(&from_url, to_url)
                    || (images.is_kitty() && !config.slide().high_resolution())))
        {
            return;
        }
        self.transition = Some(CoverTransition {
            from_url,
            to_url: to_url.clone(),
            advance,
            anim: Transition::expanding(ticks16_from_ms(
                *config.duration_ms(),
                *cfg.animation().frame_tick_ms(),
            )),
        });
    }
}
