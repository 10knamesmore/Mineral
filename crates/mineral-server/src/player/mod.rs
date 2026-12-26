//! 服务端播放上下文、起播与队列控制，以及独立于 client 的自动续播和会话维护。

mod command;
mod context;
mod control;
mod maintenance;
mod queue_commands;
mod song_playback;
mod startup;
mod transport;

pub(crate) use command::PlayerCommand;
pub(crate) use context::{Inner, PlayerCore, PlayerHandle};
pub(crate) use startup::{PlayerStorage, Sinks};

#[cfg(test)]
mod tests;
