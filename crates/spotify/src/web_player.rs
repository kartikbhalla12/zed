//! Plays music without the Spotify app. The songs are copy-protected, so this needs Spotify's own
//! player, which only runs in a web page. The page is never shown.

use crate::player::Track;
use anyhow::Result;
use futures::channel::mpsc::{UnboundedReceiver, unbounded};
use gpui::SharedString;
use serde::Deserialize;

#[cfg(target_os = "windows")]
#[path = "web_player_windows.rs"]
mod system;

/// Not tested on the Mac yet, where nothing starts this.
#[cfg(not(target_os = "windows"))]
mod system {
    use super::*;

    pub(super) struct Page;

    impl Page {
        pub(super) fn open(
            _: futures::channel::mpsc::UnboundedSender<WebPlayerEvent>,
        ) -> Result<Self> {
            anyhow::bail!("it only works on Windows so far")
        }

        pub(super) fn run_script(&self, _: String) {}
    }
}

#[derive(Debug, PartialEq, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub(crate) enum WebPlayerEvent {
    TokenNeeded,
    /// Kade is a device now, with this ID.
    Ready(SharedString),
    NotReady,
    /// `None` when the music goes on somewhere else.
    State(Option<Track>),
    InitializationError(String),
    AuthenticationError(String),
    /// The account has no Premium.
    AccountError(String),
    PlaybackError(String),
}

pub(crate) struct WebPlayer {
    page: system::Page,
}

impl WebPlayer {
    pub fn start() -> Result<(Self, UnboundedReceiver<WebPlayerEvent>)> {
        let (sender, receiver) = unbounded();
        let page = system::Page::open(sender)?;
        Ok((Self { page }, receiver))
    }

    pub fn set_token(&self, token: &str) {
        self.call("setToken", &[token.into()]);
    }

    /// `command` is a function of Spotify's player.
    pub fn run(&self, command: &str, value: Option<serde_json::Value>) {
        let arguments = [Some(command.into()), value];
        self.call("run", &arguments.into_iter().flatten().collect::<Vec<_>>());
    }

    fn call(&self, function: &str, arguments: &[serde_json::Value]) {
        let arguments = arguments
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",");
        self.page
            .run_script(format!("window.kade.{function}({arguments})"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_reads_the_messages_of_the_page() {
        let read = |message| serde_json::from_str::<WebPlayerEvent>(message).ok();
        assert_eq!(
            read(r#"{"type":"token_needed"}"#),
            Some(WebPlayerEvent::TokenNeeded)
        );
        assert_eq!(
            read(r#"{"type":"ready","value":"device"}"#),
            Some(WebPlayerEvent::Ready("device".into()))
        );
        assert_eq!(
            read(r#"{"type":"state","value":null}"#),
            Some(WebPlayerEvent::State(None))
        );
        let playing = read(
            r#"{"type":"state","value":{"is_playing":true,"is_shuffling":false,"position_seconds":1,
                "duration_milliseconds":2000,"uri":"spotify:track:1","name":"Song","artist":"A, B",
                "album":"Album","cover_url":"https://i.scdn.co/image/1"}}"#,
        );
        assert!(
            matches!(playing, Some(WebPlayerEvent::State(Some(track))) if track.name == "Song")
        );
        assert_eq!(read(r#"{"type":"other"}"#), None);
    }
}
