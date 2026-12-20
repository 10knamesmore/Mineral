//! 哔哩哔哩 channel 的 CLI:二维码登录。
//!
//! `mineral` 的 `cli` 模块将 `mineral channel bilibili ...` 解析为 [`BilibiliCli`]。
//! 本模块负责扫码登录、二维码渲染和凭证写入。

use std::time::Duration;

use clap::{Args as ClapArgs, Subcommand};
use isahc::http::Uri;
use qrcode::QrCode;
use qrcode::render::unicode;

use crate::api::login::{generate, poll};
use crate::credential::{StoredBilibiliAuth, save};
use crate::{BilibiliChannel, BilibiliConfig, Error};

/// B站根 URL,用于在 cookie jar 中按域名定位凭证 cookie。
const BASE_URL: &str = "https://www.bilibili.com";

/// 登录状态:成功(jar 已写入凭证)。
const STATUS_SUCCESS: i64 = 0;

/// 登录状态:二维码已生成,等待扫码。
const STATUS_NOT_SCANNED: i64 = 86101;

/// 登录状态:已扫码,等待手机确认。
const STATUS_NOT_CONFIRMED: i64 = 86090;

/// 登录状态:二维码已失效。
const STATUS_EXPIRED: i64 = 86038;

/// Bilibili operations.
#[derive(Debug, ClapArgs)]
pub struct BilibiliCli {
    /// choose an action
    #[command(subcommand)]
    pub command: BilibiliCommand,
}

/// Bilibili subcommands.
#[derive(Debug, Subcommand)]
pub enum BilibiliCommand {
    /// log in with QR code
    Login,
}

/// 执行解析后的 B站 CLI 命令。
///
/// # Params:
///   - `cli`: 已解析的子命令
///   - `config`: B站构造参数(代理 / 超时对登录同样生效)
pub async fn run(cli: BilibiliCli, config: &BilibiliConfig) -> crate::Result<()> {
    match cli.command {
        BilibiliCommand::Login => run_login(config).await,
    }
}

/// `mineral channel bilibili login` 主流程:申请二维码、终端渲染、轮询、成功后写凭证。
async fn run_login(config: &BilibiliConfig) -> crate::Result<()> {
    let channel = BilibiliChannel::new(config)?;
    let qr = generate(channel.transport()).await?;
    render_qr(&qr.url)?;
    eprintln!("Waiting for the Bilibili app to scan and confirm...");

    let mut last: Option<i64> = None;
    loop {
        let status = poll(channel.transport(), &qr.qrcode_key).await?;
        if last != Some(status.code) {
            print_status_hint(status.code);
            last = Some(status.code);
        }
        match status.code {
            STATUS_SUCCESS => {
                let auth = extract_auth(&channel)?;
                let path = save(&auth)?;
                println!("Logged in. Credentials saved to {}", path.display());
                return Ok(());
            }
            STATUS_NOT_SCANNED | STATUS_NOT_CONFIRMED => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => return Err(Error::LoginCancelled),
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                }
            }
            STATUS_EXPIRED => return Err(Error::LoginExpired),
            other => return Err(Error::LoginStatus { code: other }),
        }
    }
}

/// 把 url 编成二维码并按 unicode dense 1x2 字符块输出到 stdout。
fn render_qr(url: &str) -> crate::Result<()> {
    let code = QrCode::new(url.as_bytes())?;
    let rendered = code.render::<unicode::Dense1x2>().quiet_zone(true).build();
    println!("{rendered}");
    Ok(())
}

/// 把轮询状态码翻成中文提示(过渡态打 stderr,终态由调用方处理)。
fn print_status_hint(code: i64) {
    match code {
        STATUS_NOT_SCANNED => eprintln!("status: waiting for scan"),
        STATUS_NOT_CONFIRMED => eprintln!("status: waiting for phone confirmation"),
        _ => {}
    }
}

/// 从 channel 的 cookie jar 里取出登录凭证三件套。
fn extract_auth(channel: &BilibiliChannel) -> crate::Result<StoredBilibiliAuth> {
    let jar = channel.transport().cookie_jar().ok_or(Error::InvalidData {
        field: "QR login cookie jar",
    })?;
    let uri: Uri = BASE_URL.parse().map_err(|source| Error::Network {
        operation: "parse Bilibili base URI",
        source: Box::new(source),
    })?;
    let get = |name: &str| jar.get_by_name(&uri, name).map(|c| c.value().to_owned());
    let sessdata = get("SESSDATA").ok_or(Error::InvalidData {
        field: "SESSDATA cookie after QR login",
    })?;
    let bili_jct = get("bili_jct").unwrap_or_default();
    let dede_user_id = get("DedeUserID").ok_or(Error::InvalidData {
        field: "DedeUserID cookie after QR login",
    })?;
    Ok(StoredBilibiliAuth {
        sessdata,
        bili_jct,
        dede_user_id,
    })
}
