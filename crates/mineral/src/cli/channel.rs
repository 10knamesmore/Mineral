//! `mineral channel ...` 解析来源参数，交给对应的登录流程。

use std::process::ExitCode;

use clap::{Args, Subcommand};
use mineral_channel_apple_music::cli::{AppleMusicCli, run as run_apple_music};
use mineral_channel_bilibili::cli::{BilibiliCli, run as run_bilibili};
use mineral_channel_netease::cli::{NeteaseCli, run as run_netease};

use super::config::load_daemon;
use crate::error::Result;
use crate::sources::{apple_music_config, bilibili_config, netease_config};

#[derive(Debug, Args)]
pub(super) struct ChannelArgs {
    /// choose a source
    #[command(subcommand)]
    channel: ChannelCommand,
}

#[derive(Debug, Subcommand)]
enum ChannelCommand {
    /// Apple Music
    Am(AppleMusicCli),

    /// NetEase Cloud Music
    Netease(NeteaseCli),

    /// Bilibili
    Bilibili(BilibiliCli),
}

pub(super) async fn run(args: ChannelArgs) -> Result<ExitCode> {
    let config = load_daemon().await?;
    let sources = config.sources();
    match args.channel {
        ChannelCommand::Am(cli) => {
            return Ok(run_apple_music(cli, &apple_music_config(sources)).await);
        }
        ChannelCommand::Netease(cli) => run_netease(cli, &netease_config(sources)).await?,
        ChannelCommand::Bilibili(cli) => run_bilibili(cli, &bilibili_config(sources)).await?,
    }
    Ok(ExitCode::SUCCESS)
}
