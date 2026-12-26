mod account;
#[cfg(target_os = "windows")]
mod app_windows;
mod library;
#[cfg(target_os = "macos")]
mod playback_changes;
mod player;
mod player_popover;
mod spotify_button;
mod web_api;
mod web_player;

pub use spotify_button::SpotifyButton;

use gpui::{App, actions};

actions!(
    spotify,
    [
        /// Shows the Spotify player, or hides it.
        TogglePlayer,
        /// Plays or pauses the song in Spotify.
        PlayPause,
        /// Skips to the next song in Spotify.
        NextSong,
        /// Goes back to the previous song in Spotify.
        PreviousSong,
    ]
);

/// Whether Kade can play music itself after a login. Then the button is there without a song too.
/// The Mac still has to be tested, so it only controls the app.
pub(crate) const PLAYS_WITHOUT_APP: bool = cfg!(target_os = "windows");

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PlaybackChange {
    /// Spotify also reports this when it quits.
    Stopped,
    Changed,
}

/// Spotify can only be controlled on macOS and Windows. Elsewhere, the button stays hidden.
pub fn init(cx: &mut App) {
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        #[cfg(target_os = "windows")]
        use app_windows as playback_changes;
        use util::ResultExt as _;

        if let Some(changes) = playback_changes::listen().log_err() {
            player::Player::set_global(changes, cx);
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let _ = cx;
}
