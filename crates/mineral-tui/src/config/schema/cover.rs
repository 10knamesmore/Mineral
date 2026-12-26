//! 封面段(挂在 `TuiConfig` 下):显示适配、抓取、缓存、并发与 kmeans 取色参数。

use std::num::NonZeroU32;

use mineral_config_macros::{config_section, lua_enum};
use serde::Deserialize;

use mineral_config::de;

/// 封面配置。
#[config_section]
pub struct CoverConfig {
    /// 封面图像协议，修改后需重启 TUI；Kitty 需要 POSIX 共享内存
    protocol: CoverProtocolMode,

    /// 主封面边缘与字符格的适配；不改变横图、竖图的整体外框，不影响行内缩略图
    cell_fit: CoverCellFit,

    /// 主图的圆角、模糊与透明羽化，不影响行内缩略图
    edge: CoverEdgeConfig,

    /// 曲库和全屏主封面的边缘光
    glow: CoverGlowConfig,

    /// 封面下载超时
    http_timeout_secs: u64,

    /// 高清封面加载防抖
    debounce_ms: u64,

    /// 下载并发数，至少 1
    download_workers: usize,

    /// 编码并发数，至少 1
    encode_workers: usize,

    /// 解码目标尺寸，修改不影响已缓存图片
    decode_pixels: CoverDecodePixelsConfig,

    /// 封面取色
    kmeans: KmeansConfig,

    /// 封面缓存容量
    cache: CoverCacheConfig,
}

/// 边缘尺寸均按图片短边的百分比填写，5.2 表示 5.2%。
#[config_section]
pub struct CoverEdgeConfig {
    /// 关闭时同时去掉圆角、模糊和羽化
    enabled: bool,

    /// 边缘滤镜；none 仍可保留圆角
    mode: CoverEdgeMode,

    /// 从轮廓向内的处理宽度（%）
    width_pct: f32,

    /// 模糊半径（%）
    blur_pct: f32,

    /// 圆角半径（%），0 为直角
    radius_pct: f32,
}

/// 主图边缘滤镜
#[lua_enum]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverEdgeMode {
    /// 保留轮廓内的原始像素
    None,

    /// 柔化边缘细节
    Blur,

    /// 沿轮廓向外渐隐
    Feather,

    /// 柔化边缘并向外渐隐
    BlurFeather,
}

/// 局部边缘光可独立于 ambient 背景启用。
#[config_section]
pub struct CoverGlowConfig {
    /// 总开关
    enabled: bool,

    /// 贴近边缘时的混色强度（0–1）
    intensity: f32,

    /// 扩散距离相对封面短边的比例
    sigma: f32,

    /// 每侧留白占可用短边的比例（0–0.5）
    padding: f32,

    /// 将泛光延伸到图下，透过圆角和羽化边缘显示
    under_cover: bool,

    /// 曲库选中项
    browse: CoverGlowPageConfig,

    /// 全屏在播项
    fullscreen: CoverGlowPageConfig,

    /// 曲库和全屏共用的浮光，暂停播放时仍缓慢流动
    drift: CoverGlowDriftConfig,

    /// 全屏边缘光的音乐响应
    pulse: CoverGlowPulseConfig,

    /// 进退全屏时跟随封面移动的泛光
    flight: CoverGlowFlightConfig,
}

/// 页面上的封面边缘光
#[config_section]
pub struct CoverGlowPageConfig {
    /// 是否启用本页泛光及留白
    enabled: bool,

    /// 换图时的光色渐变时长（毫秒），0 表示立即切换
    fade_ms: u32,
}

/// 封面周围的亮度、扩散范围和采样位置随时间变化。
#[config_section]
pub struct CoverGlowDriftConfig {
    /// 是否启用浮光；关闭后仍可随音乐脉冲变化
    enabled: bool,

    /// 动幅（0–100%），同时控制明暗、扩散和色移
    strength_pct: f32,

    /// 主波周期（秒），值越大流动越慢
    cycle_secs: f32,

    /// 颜色采样偏移量（0–30%），0 表示固定取色位置
    color_shift_pct: f32,
}

/// 与 ambient.pulse 共用音频包络，单独控制泛光响应。
#[config_section]
pub struct CoverGlowPulseConfig {
    /// 是否随音乐响度变化
    enabled: bool,

    /// 最大强度增量
    intensity: f32,

    /// 最大扩散半径增幅，0.25 表示增加 25%
    sigma: f32,
}

/// 全屏切换动画中的边缘光
#[config_section]
pub struct CoverGlowFlightConfig {
    /// 是否在移动中绘制泛光
    enabled: bool,

    /// 移动至中点时的扩散半径倍数，两端平滑回到 1
    spread: f32,
}

/// 解码目标尺寸；保持比例，小图不放大
#[config_section]
#[derive(typed_builder::TypedBuilder)]
pub struct CoverDecodePixelsConfig {
    /// 目标宽度（像素），须大于 0
    #[lua_type("integer")]
    width: NonZeroU32,

    /// 目标高度（像素），须大于 0
    #[lua_type("integer")]
    height: NonZeroU32,
}

/// 封面缓存预算；可见图片可暂超内存预算
#[config_section]
pub struct CoverCacheConfig {
    /// 原图磁盘容量（字节）
    #[serde(deserialize_with = "de::u64_lossy")]
    disk: u64,

    /// 高清像素内存容量（字节）
    #[serde(deserialize_with = "de::u64_lossy")]
    image: u64,

    /// 预览图内存容量（字节）
    #[serde(deserialize_with = "de::u64_lossy")]
    preview: u64,

    /// 终端图像内存容量（字节）
    #[serde(deserialize_with = "de::u64_lossy")]
    protocol: u64,
}

/// 封面图像协议
#[lua_enum]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum CoverProtocolMode {
    /// 自动探测；终端无法读取 Kitty 共享内存或在 zellij 内时使用半块字符
    Auto,

    /// 半块字符
    Halfblock,

    /// Kitty；终端无法读取 POSIX 共享内存时使用半块字符
    Kitty,
}

/// 主封面按原图比例确定最小字符外框后，如何处理不足一格的边缘。
#[lua_enum]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum CoverCellFit {
    /// 裁剪
    Crop,

    /// 拉伸
    Stretch,

    /// 保持原图, 留白
    Contain,
}

/// 全屏封面转场
#[config_section]
pub struct CoverTransitionConfig {
    /// 是否启用
    enabled: bool,

    /// 转场样式
    style: CoverTransitionStyle,

    /// 转场时长
    duration_ms: u32,

    /// 滑动转场参数
    slide: SlideConfig,

    /// 缩放转场参数
    zoom: ZoomConfig,
}

/// 全屏切歌滑动
#[config_section]
pub struct SlideConfig {
    /// 两个封面画布的间隔（列）
    gap: u16,

    /// Kitty 两张图就绪时使用高清滑动，关闭后直接切换高清图
    high_resolution: bool,
}

/// 缩放转场
#[config_section]
pub struct ZoomConfig {
    /// 缩放倍数；1 为仅淡入淡出
    scale: f32,
}

/// 全屏封面转场样式
#[lua_enum]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum CoverTransitionStyle {
    /// 淡入淡出
    Fade,

    /// 向左推入
    Slide,

    /// 缩放切换
    Zoom,
}

/// 封面取色
#[config_section]
pub struct KmeansConfig {
    /// 采样边长（像素）
    sample_dim: u32,

    /// 色板颜色数，至少 1
    swatches: usize,

    /// 取色随机种子，固定可复现
    seed: u64,

    /// 最大迭代次数
    max_iter: usize,

    /// 质心位移收敛阈值
    converge: f32,

    /// 明度下限（Lab L，0-100）
    l_min: f32,

    /// 明度上限（Lab L，0-100）
    l_max: f32,

    /// 彩度下限（Lab √(a²+b²)）
    chroma_min: f32,

    /// 有效像素最小百分比，不足则取消过滤
    min_valid_pixels_pct: usize,
}
