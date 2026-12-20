//! Client 调用面:同进程业务句柄与其 wire 适配。

mod handle;
mod wire;

pub(crate) use handle::ClientHandle;
