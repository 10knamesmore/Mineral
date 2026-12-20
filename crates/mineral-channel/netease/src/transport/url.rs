use once_cell::sync::Lazy;
use regex::Regex;

/// 网易云 API 根 URL,用于把 service 写的相对路径补全成绝对 URL。
const BASE_URL: &str = "https://music.163.com";

/// 匹配 `/{xxx}api/` 这一段(`/api/` / `/weapi/` / `/eapi/` 等),用于按 [`Crypto`] 改写。
static API_REGEX: Lazy<Regex> = Lazy::new(|| Regex::new(r"/\w*api/").unwrap());

/// 加密类型。决定 URL 改写到哪个端点。
#[derive(Clone, Copy, Debug)]
pub enum Crypto {
    Weapi,

    Eapi,
}

/// 按加密类型改写 URL。
///
/// - `Crypto::Weapi` → `/\w*api/` 替换为 `/weapi/`
/// - `Crypto::Eapi`  → `/\w*api/` 替换为 `/eapi/`
///
/// 返回完整 URL(含 host)。
pub fn rewrite(path: &str, crypto: Crypto) -> String {
    let target = match crypto {
        Crypto::Weapi => "/weapi/",
        Crypto::Eapi => "/eapi/",
    };

    let rewritten = if API_REGEX.is_match(path) {
        API_REGEX.replace(path, target).into_owned()
    } else {
        path.to_owned()
    };

    if rewritten.starts_with("http://") || rewritten.starts_with("https://") {
        rewritten
    } else {
        format!("{BASE_URL}{rewritten}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weapi_rewrites_api_to_weapi() {
        let out = rewrite("/api/song/detail", Crypto::Weapi);
        assert_eq!(out, "https://music.163.com/weapi/song/detail");
    }

    #[test]
    fn eapi_rewrites_weapi_to_eapi() {
        let out = rewrite("/weapi/song/lyric/v1", Crypto::Eapi);
        assert_eq!(out, "https://music.163.com/eapi/song/lyric/v1");
    }

    #[test]
    fn keeps_absolute_url() {
        let out = rewrite("https://interface3.music.163.com/eapi/x/y", Crypto::Eapi);
        assert_eq!(out, "https://interface3.music.163.com/eapi/x/y");
    }
}
