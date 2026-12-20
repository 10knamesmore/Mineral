//! 网易云 weapi 和 eapi 请求加密。
//!
//! 两个入口都返回可直接用于 POST 的 `application/x-www-form-urlencoded` 请求体。

/// AES (CBC/PKCS7、ECB/PKCS7) 实现。
mod aes;
pub mod constants;
/// eapi(EAPI / `/eapi/...`)加密入口。
mod eapi;
/// 16 字节随机 secret key 生成器(weapi 二段 AES key)。
mod rand16;
/// RSA no-padding 加密(weapi 用于把 secret key 包成 `encSecKey`)。
mod rsa;
/// weapi(`/weapi/...`)加密入口。
mod weapi;

pub use eapi::eapi;
pub use weapi::weapi;

// 暴露给 tests/ 的内部 helper(`pub` 是 crate-public,通过 doc(hidden) 表示非稳定 API)
#[doc(hidden)]
pub mod __internal;
