//! 顶栏只读输入的组合。

use crate::components::layout::shared::top_status::StatusInput;
use crate::runtime::state::AppState;

/// 读取当前曲库活动和播放状态。
pub(super) fn input(state: &AppState) -> StatusInput<'_> {
    StatusInput {
        view: state.ui.browse.view.current(),
        dim: state.ui.dim.eased_in_out(),
        playback: &state.models.playback,
        reads: &state.models.reads,
        loading_images: state.resources.images.loading_count(),
    }
}
