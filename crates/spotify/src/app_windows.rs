//! Controls the Spotify app through the media controls of Windows, which need no login.

use crate::{
    PlaybackChange,
    player::{Command, PlayerState, Track},
};
use anyhow::Result;
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use std::{
    sync::{Mutex, OnceLock, PoisonError},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use util::ResultExt as _;
use windows::{
    Foundation::{TypedEventHandler, Uri},
    Media::Control::{
        GlobalSystemMediaTransportControlsSession as Session,
        GlobalSystemMediaTransportControlsSessionManager as SessionManager,
        GlobalSystemMediaTransportControlsSessionPlaybackStatus as PlaybackStatus,
    },
    System::{LaunchQuerySupportStatus, LaunchQuerySupportType, Launcher},
    core::h,
};

const TICKS_PER_SECOND: f64 = 10_000_000.;
/// Windows counts time from 1601.
const UNIX_EPOCH_TICKS: i64 = 116_444_736_000_000_000;

static MANAGER: OnceLock<SessionManager> = OnceLock::new();
/// Its events stop when it is dropped.
static WATCHED: Mutex<Option<Session>> = Mutex::new(None);

pub(crate) fn listen() -> Result<UnboundedReceiver<PlaybackChange>> {
    let (sender, receiver) = unbounded();
    // Windows takes a moment to answer.
    std::thread::Builder::new()
        .name("spotify app".into())
        .spawn(move || start(sender).log_err())?;
    Ok(receiver)
}

fn start(changes: UnboundedSender<PlaybackChange>) -> Result<()> {
    let manager = SessionManager::RequestAsync()?.join()?;
    manager.SessionsChanged(&TypedEventHandler::<SessionManager, _>::new({
        let changes = changes.clone();
        move |manager, _| {
            if let Some(manager) = manager.as_ref() {
                watch(manager, &changes)?;
            }
            Ok(())
        }
    }))?;
    watch(&manager, &changes)?;
    MANAGER.get_or_init(|| manager);
    report(&changes);
    Ok(())
}

fn report(changes: &UnboundedSender<PlaybackChange>) {
    if changes.unbounded_send(PlaybackChange::Changed).is_err() {
        log::debug!("nothing listens to Spotify anymore");
    }
}

fn watch(
    manager: &SessionManager,
    changes: &UnboundedSender<PlaybackChange>,
) -> windows::core::Result<()> {
    let session = find_session(manager)?;
    if let Some(session) = &session {
        let sender = changes.clone();
        session.MediaPropertiesChanged(&TypedEventHandler::new(move |_, _| {
            report(&sender);
            Ok(())
        }))?;
        let sender = changes.clone();
        session.PlaybackInfoChanged(&TypedEventHandler::new(move |_, _| {
            report(&sender);
            Ok(())
        }))?;
    }
    *WATCHED.lock().unwrap_or_else(PoisonError::into_inner) = session;
    report(changes);
    Ok(())
}

fn find_session(manager: &SessionManager) -> windows::core::Result<Option<Session>> {
    for session in manager.GetSessions()? {
        if is_spotify(&session.SourceAppUserModelId()?.to_string_lossy()) {
            return Ok(Some(session));
        }
    }
    Ok(None)
}

/// Spotify in a browser belongs to the browser, which can play anything else too.
fn is_spotify(app_id: &str) -> bool {
    let app_id = app_id.to_ascii_lowercase();
    app_id == "spotify.exe" || app_id.starts_with("spotifyab.spotifymusic_")
}

/// Waits for Windows, so it must not run on the main thread.
pub(crate) fn is_installed() -> bool {
    let query = || -> windows::core::Result<bool> {
        let address = Uri::CreateUri(h!("spotify:track:1"))?;
        let support =
            Launcher::QueryUriSupportAsync(&address, LaunchQuerySupportType::Uri)?.join()?;
        Ok(support == LaunchQuerySupportStatus::Available)
    };
    query().log_err().unwrap_or(false)
}

/// Waits for the app, so it must not run on the main thread.
pub(crate) fn ask(command: Option<Command>) -> Result<PlayerState> {
    let Some(manager) = MANAGER.get() else {
        return Ok(PlayerState::Hidden);
    };
    let Some(session) = find_session(manager)? else {
        return Ok(PlayerState::Hidden);
    };
    if let Some(command) = command {
        let is_done = match command {
            Command::PlayPause => session.TryTogglePlayPauseAsync()?,
            Command::Next => session.TrySkipNextAsync()?,
            Command::Previous => session.TrySkipPreviousAsync()?,
            Command::ToggleShuffle => {
                let is_shuffling = is_shuffling(&session)?;
                session.TryChangeShuffleActiveAsync(!is_shuffling)?
            }
            Command::Seek(position) => session.TryChangePlaybackPositionAsync(
                (position.as_secs_f64() * TICKS_PER_SECOND) as i64,
            )?,
        }
        .join()?;
        if !is_done {
            log::warn!("The Spotify app refused {command:?}");
        }
    }

    let status = session.GetPlaybackInfo()?.PlaybackStatus()?;
    let song = session.TryGetMediaPropertiesAsync()?.join()?;
    let name = song.Title()?.to_string_lossy();
    if name.is_empty() || matches!(status, PlaybackStatus::Closed | PlaybackStatus::Stopped) {
        return Ok(PlayerState::Hidden);
    }
    let is_playing = status == PlaybackStatus::Playing;
    let timeline = session.GetTimelineProperties()?;
    let mut position = timeline.Position()?.Duration;
    if is_playing {
        position += ticks_since(timeline.LastUpdatedTime()?.UniversalTime, SystemTime::now());
    }
    Ok(PlayerState::Active {
        track: Track {
            is_playing,
            is_shuffling: is_shuffling(&session)?,
            position_seconds: position as f64 / TICKS_PER_SECOND,
            duration_milliseconds: timeline.EndTime()?.Duration as f64 / TICKS_PER_SECOND * 1000.,
            // Windows knows neither the address of the song nor that of its cover.
            uri: "".into(),
            name: name.into(),
            artist: song.Artist()?.to_string_lossy().into(),
            album: song.AlbumTitle()?.to_string_lossy().into(),
            cover_url: None,
        },
        measured_at: Instant::now(),
    })
}

/// Spotify gives no answer before it has played something.
fn is_shuffling(session: &Session) -> windows::core::Result<bool> {
    let info = session.GetPlaybackInfo()?;
    Ok(info
        .IsShuffleActive()
        .and_then(|is_active| is_active.Value())
        .unwrap_or(false))
}

/// The position is only right at the time of its last update.
fn ticks_since(updated_at: i64, now: SystemTime) -> i64 {
    let now = now.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO);
    let now = i64::try_from(now.as_nanos() / 100).unwrap_or(i64::MAX - UNIX_EPOCH_TICKS);
    // Without an update, the time is 0.
    if updated_at < UNIX_EPOCH_TICKS {
        return 0;
    }
    (now + UNIX_EPOCH_TICKS - updated_at).max(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_only_controls_the_spotify_app() {
        assert!(is_spotify("Spotify.exe"));
        assert!(is_spotify("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"));
        for app_id in [
            "Chrome",
            "MSEdge",
            "Spotify.exe.other",
            "NotSpotify.exe",
            "",
        ] {
            assert!(!is_spotify(app_id), "{app_id}");
        }
    }

    #[test]
    fn test_time_since_the_last_update() {
        let now = UNIX_EPOCH + Duration::from_secs(100);
        let updated_at = UNIX_EPOCH_TICKS + 97 * TICKS_PER_SECOND as i64;
        assert_eq!(ticks_since(updated_at, now), 3 * TICKS_PER_SECOND as i64);
        assert_eq!(ticks_since(0, now), 0);
        assert_eq!(ticks_since(updated_at + i64::from(u32::MAX), now), 0);
    }
}
