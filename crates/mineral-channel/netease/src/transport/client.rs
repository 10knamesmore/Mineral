use std::sync::Mutex;
use std::time::Duration;

use isahc::{
    AsyncReadResponseExt, HttpClient, Request, config::Configurable, cookies::CookieJar, http::Uri,
};
use serde_json::{Map, Value};

use crate::{Error, Result};

use crate::config::NeteaseConfig;
use crate::crypto::{eapi, weapi};
use crate::error::ApiCodeError;
use crate::request::RequestPolicy;
use crate::transport::body::{decode_response, parse_code};
use crate::transport::headers::{UaKind, pick_user_agent};
use crate::transport::url::{Crypto, rewrite};

/// 网易云 API 根 URL,所有请求都拼在此基础上。
const BASE_URL: &str = "https://music.163.com";

/// 一次请求的输入。
pub struct RequestSpec<'a> {
    /// service 写的逻辑路径(`/weapi/...` / `/eapi/...` / `/api/...`),URL 改写在内部完成。
    pub path: &'a str,

    /// 加密方案，决定路径改写和请求体编码。
    pub crypto: Crypto,

    /// 业务参数，发送时自动注入 `csrf_token`。
    pub params: Map<String, Value>,

    /// `Any` 在桌面和移动端 UA 之间随机选择。
    pub ua: UaKind,
}

/// HTTP 传输层:封装 isahc 客户端 + 全局 cookie jar + 加密 dispatcher。
pub struct Transport {
    /// 底层 isahc 客户端,持有连接池 + cookie jar。
    client: HttpClient,

    /// 缓存的 `__csrf` 值,首次需要时从 cookie jar 读出并保存。
    csrf: Mutex<String>,
}

impl Transport {
    pub fn new(config: &NeteaseConfig) -> Result<Self> {
        let mut builder = HttpClient::builder()
            .timeout(Duration::from_secs(*config.timeout_secs()))
            .max_connections(*config.max_connections())
            .cookies();
        if let Some(p) = config.proxy().as_deref() {
            builder = builder.proxy(Some(p.parse().map_err(|source| Error::Network {
                operation: "parse proxy URL",
                source: Box::new(source),
            })?));
        }
        let client = builder.build().map_err(|source| Error::Network {
            operation: "build HTTP client",
            source: Box::new(source),
        })?;
        Ok(Self {
            client,
            csrf: Mutex::new(String::new()),
        })
    }

    pub fn from_cookie_jar(config: &NeteaseConfig, jar: CookieJar) -> Result<Self> {
        let mut builder = HttpClient::builder()
            .timeout(Duration::from_secs(*config.timeout_secs()))
            .max_connections(*config.max_connections())
            .cookies()
            .cookie_jar(jar);
        if let Some(p) = config.proxy().as_deref() {
            builder = builder.proxy(Some(p.parse().map_err(|source| Error::Network {
                operation: "parse proxy URL",
                source: Box::new(source),
            })?));
        }
        let client = builder.build().map_err(|source| Error::Network {
            operation: "build HTTP client",
            source: Box::new(source),
        })?;
        Ok(Self {
            client,
            csrf: Mutex::new(String::new()),
        })
    }

    pub fn cookie_jar(&self) -> Option<&CookieJar> {
        self.client.cookie_jar()
    }

    /// 直接走 dispatcher,跳过 `code != 200` 的检查;返回 (code, full_json)。
    /// 用于联调 example —— 即使端点返回非 200 也想看到完整 body 排查。
    pub async fn ping(&self, spec: RequestSpec<'_>) -> Result<(i64, Value)> {
        let v = self.request_lax(spec).await?;
        let code = parse_code(&v)?;
        Ok((code, v))
    }

    /// 拿 csrf,优先用缓存的;若空则从 cookie jar 里读 `__csrf` 并缓存。
    fn csrf_token(&self) -> String {
        {
            let cached = self.csrf.lock().expect("csrf mutex poisoned");
            if !cached.is_empty() {
                return cached.clone();
            }
        }
        if let Some(jar) = self.cookie_jar() {
            let uri: Uri = BASE_URL.parse().unwrap();
            if let Some(cookie) = jar.get_by_name(&uri, "__csrf") {
                let val = cookie.value().to_string();
                *self.csrf.lock().expect("csrf mutex poisoned") = val.clone();
                return val;
            }
        }
        String::new()
    }

    /// 发请求并返回解析后的 JSON Value;`code != 200` 时返回 `Err`。
    pub async fn request(&self, spec: RequestSpec<'_>) -> Result<Value> {
        self.request_once(&spec, None, 1).await
    }

    /// 对调用方指定的读取端点执行限流退避；每次尝试都申请同一策略的发送额度。
    pub(crate) async fn request_with_policy(
        &self,
        spec: RequestSpec<'_>,
        policy: &RequestPolicy,
    ) -> Result<Value> {
        policy
            .retry(spec.path, |attempt| {
                self.request_once(&spec, Some(policy), attempt)
            })
            .await
    }

    /// 检查单次请求的业务码；重试时保留网易原始结构化错误。
    async fn request_once(
        &self,
        spec: &RequestSpec<'_>,
        policy: Option<&RequestPolicy>,
        attempt: usize,
    ) -> Result<Value> {
        let endpoint = spec.path;
        let value = self.request_lax_once(spec, policy, attempt).await?;
        let code = parse_code(&value)?;
        if code != 200 {
            let message = value
                .get("message")
                .or_else(|| value.get("msg"))
                .and_then(|v| v.as_str());
            mineral_log::warn!(target: "channel_netease", endpoint, code, message, "api error");
            return Err(ApiCodeError {
                code,
                message: message.map(str::to_owned),
            }
            .into());
        }
        Ok(value)
    }

    /// 发请求并返回解析后的 JSON,**不**因为 `code != 200` 报错。
    /// 用于 `CheckQR` 等用 `code` 表达业务状态的端点。
    pub async fn request_lax(&self, spec: RequestSpec<'_>) -> Result<Value> {
        self.request_lax_once(&spec, None, 1).await
    }

    /// 每次发送重新读取 csrf 并加密；仅在 HTTP 发送前消耗额度。
    async fn request_lax_once(
        &self,
        spec: &RequestSpec<'_>,
        policy: Option<&RequestPolicy>,
        attempt: usize,
    ) -> Result<Value> {
        let mut params = spec.params.clone();
        params.insert("csrf_token".into(), Value::String(self.csrf_token()));

        let url = rewrite(spec.path, spec.crypto);
        let json_text = serde_json::to_string(&params)?;
        let body = match spec.crypto {
            Crypto::Weapi => weapi(&json_text),
            // EAPI 的摘要绑定改写前的逻辑路径。
            Crypto::Eapi => eapi(spec.path, &json_text),
        };

        let req = Request::post(&url)
            .header("Cookie", "os=pc; appver=2.7.1.198277; __remember_me=true")
            .header("Accept", "*/*")
            .header("Accept-Language", "en-US,en;q=0.5")
            .header("Connection", "keep-alive")
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header("Host", "music.163.com")
            .header("Referer", BASE_URL)
            .header("User-Agent", pick_user_agent(spec.ua))
            .body(body)
            .map_err(|source| Error::Network {
                operation: "build request",
                source: Box::new(source),
            })?;

        if let Some(policy) = policy {
            policy.wait_until_ready(spec.path, attempt).await;
        }
        mineral_log::debug!(target: "channel_netease", path = spec.path, crypto = ?spec.crypto, attempt, "request");
        let mut resp = self
            .client
            .send_async(req)
            .await
            .map_err(|source| Error::Network {
                operation: "send request",
                source: Box::new(source),
            })?;
        if !resp.status().is_success() {
            mineral_log::warn!(target: "channel_netease", endpoint = spec.path, status = %resp.status(), "HTTP request failed");
        }
        let bytes = resp.bytes().await.map_err(|source| Error::Network {
            operation: "read response body",
            source: Box::new(source),
        })?;

        decode_response(bytes)
    }
}
