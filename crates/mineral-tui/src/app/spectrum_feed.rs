//! 频谱面板的每帧供数:PCM 镜像窗口消费 + 按渲染风格分路。
//! (封面配色协调在 `crate::image::accent`——频谱色场只是封面色的消费方之一。)

use crate::app::App;
use crate::config::SpectrumStyle;

impl App {
    /// 把 client 的 PCM 近期窗口喂给 fft computer。所有启动模式走同一路径。
    /// 消费口按渲染风格分路:scope 直接吃时域样本(state 侧聚合成滚动包络),
    /// 其余走 FFT 条高。样本无条件进 FFT 环形窗,风格切回条形家族时窗还是热的。
    pub(super) fn update_spectrum(&mut self) {
        let pcm = self.client.drain_pcm();
        let spectrum = &mut self.state.ui.spectrum;
        let fft = &mut self.state.resources.fft;
        // 换代 / 缺口:重置需要连续窗口的 FFT 与 scope 状态;动画衰减照常推进。
        if pcm.discontinuity {
            fft.reset();
            spectrum.reset_stream();
        }
        let playing = self.state.models.playback.playing;
        let volume_pct = self.state.models.playback.volume_pct;
        let Some(sample_rate) = pcm.sample_rate else {
            spectrum.tick(playing, volume_pct, None);
            return;
        };
        fft.push(&pcm.samples);
        // 同一批样本顺路喂氛围背景的响度包络(空样本 = 静音,包络自然回落)。
        self.ambient_pulse
            .feed(&pcm.samples, sample_rate, self.state.cfg.ambient().pulse());
        let Some(bar_count) = spectrum.visible_columns() else {
            if !pcm.samples.is_empty() {
                spectrum.reset_stream();
            }
            spectrum.tick(playing, volume_pct, None);
            return;
        };
        if *self.state.cfg.spectrum().style() == SpectrumStyle::Scope {
            spectrum.tick_scope(volume_pct, &pcm.samples, sample_rate);
        } else {
            // 暂停时条形进入释音，瀑布和山脊保留暂停前的轮廓。
            let bars = if playing {
                fft.compute(sample_rate, bar_count)
            } else {
                None
            };
            spectrum.tick(playing, volume_pct, bars);
        }
    }
}
