use crate::{
    PLAYS_WITHOUT_APP,
    account::{Account, Login},
    web_api::{NoActiveDevice, Play, TooManyRequests, WebApi},
    web_player::{WebPlayer, WebPlayerEvent},
};
#[cfg(not(target_os = "windows"))]
use anyhow::Context as _;
use anyhow::Result;
use futures::StreamExt as _;
use gpui::{
    App, AppContext as _, AsyncApp, Context, Entity, Global, SharedString, Subscription, Task,
    WeakEntity,
};
use serde::Deserialize;
use settings::{Settings as _, SettingsStore};
use std::time::{Duration, Instant};
#[cfg(not(target_os = "windows"))]
use util::command::new_command;
use workspace::StatusBarSettings;

#[cfg(not(target_os = "windows"))]
const PLAYER_SCRIPT: &str = include_str!("player_script.js");
/// Spotify reports a change before it has finished it. Asking a Spotify that is about to quit
/// would also start it again.
const SETTLE_TIME: Duration = Duration::from_millis(400);
/// How long Spotify needs until it reports a change that it was asked for.
const CHANGE_DELAY: Duration = Duration::from_millis(700);
/// How often to ask what other devices play. Spotify only allows a number of requests that it
/// doesn't tell.
const WATCHED_INTERVAL: Duration = Duration::from_secs(10);
const PLAYING_INTERVAL: Duration = Duration::from_secs(30);
const PAUSE_AFTER_LIMIT: Duration = Duration::from_secs(60);
const PLAYER_START_TIMEOUT: Duration = Duration::from_secs(15);
/// What macOS answers when the user has not allowed Kade to control Spotify.
#[cfg(not(target_os = "windows"))]
const NOT_ALLOWED_ERROR: &str = "-1743";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Command {
    PlayPause,
    Next,
    Previous,
    ToggleShuffle,
    Seek(Duration),
}

#[cfg(not(target_os = "windows"))]
impl Command {
    fn arguments(self) -> Vec<String> {
        let name = match self {
            Self::PlayPause => "play_pause",
            Self::Next => "next",
            Self::Previous => "previous",
            Self::ToggleShuffle => "toggle_shuffle",
            Self::Seek(position) => {
                return vec!["seek".into(), position.as_secs_f64().to_string()];
            }
        };
        vec![name.into()]
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub(crate) struct Track {
    pub is_playing: bool,
    pub is_shuffling: bool,
    pub position_seconds: f64,
    pub duration_milliseconds: f64,
    pub uri: SharedString,
    pub name: SharedString,
    pub artist: SharedString,
    pub album: SharedString,
    pub cover_url: Option<SharedString>,
}

impl Track {
    pub fn duration(&self) -> Duration {
        Duration::try_from_secs_f64(self.duration_milliseconds / 1000.).unwrap_or_default()
    }

    fn position_after(&self, elapsed: Duration) -> Duration {
        let position = Duration::try_from_secs_f64(self.position_seconds).unwrap_or_default();
        let elapsed = if self.is_playing {
            elapsed
        } else {
            Duration::ZERO
        };
        position.saturating_add(elapsed).min(self.duration())
    }

    /// Songs from the user's own files have no cover.
    pub fn cover_url(&self) -> Option<SharedString> {
        self.cover_url
            .clone()
            .filter(|url| url.starts_with("https://"))
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) enum PlayerState {
    /// Spotify is closed, or has nothing to play.
    #[default]
    Hidden,
    #[cfg_attr(target_os = "windows", allow(dead_code))]
    NotAllowed,
    Active {
        track: Track,
        measured_at: Instant,
    },
}

pub(crate) struct Player {
    state: PlayerState,
    is_enabled: bool,
    is_app_installed: bool,
    /// Whether the player is open.
    is_watched: bool,
    account: Entity<Account>,
    /// Whether Spotify was used through the login the last time the account changed.
    had_api: bool,
    web_player: Option<WebPlayer>,
    web_player_task: Option<Task<()>>,
    /// The ID of Kade as a device, once its own player is ready.
    own_device: Option<SharedString>,
    /// Then the own player reports every change.
    plays_here: bool,
    error: Option<SharedString>,
    /// Spotify wants no requests until then.
    quiet_until: Option<Instant>,
    refresh_task: Option<Task<()>>,
    _change_task: Task<()>,
    _settings_subscription: Subscription,
    _account_subscription: Subscription,
}

struct GlobalPlayer(Entity<Player>);

impl Global for GlobalPlayer {}

impl Player {
    pub fn global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalPlayer>()
            .map(|player| player.0.clone())
    }

    pub fn set_global(
        mut changes: futures::channel::mpsc::UnboundedReceiver<crate::PlaybackChange>,
        cx: &mut App,
    ) {
        let account = Account::global(cx);
        if PLAYS_WITHOUT_APP {
            account.update(cx, |account, cx| account.read_saved_login(cx));
        }
        let player = cx.new(|cx: &mut Context<Self>| {
            let mut this = Self {
                state: PlayerState::Hidden,
                is_enabled: StatusBarSettings::get_global(cx).spotify_button,
                is_app_installed: true,
                is_watched: false,
                had_api: false,
                web_player: None,
                web_player_task: None,
                own_device: None,
                plays_here: false,
                error: None,
                quiet_until: None,
                _account_subscription: cx.observe(&account, |this, _, cx| this.account_changed(cx)),
                account,
                refresh_task: None,
                _change_task: cx.spawn(async move |this, cx| {
                    while let Some(change) = changes.next().await {
                        let is_alive = this.update(cx, |this, cx| match change {
                            crate::PlaybackChange::Stopped => {
                                this.refresh_task = None;
                                this.set_state(PlayerState::Hidden, cx);
                            }
                            crate::PlaybackChange::Changed => this.refresh(SETTLE_TIME, cx),
                        });
                        if is_alive.is_err() {
                            break;
                        }
                    }
                }),
                _settings_subscription: cx.observe_global::<SettingsStore>(|this, cx| {
                    let is_enabled = StatusBarSettings::get_global(cx).spotify_button;
                    if this.is_enabled != is_enabled {
                        this.is_enabled = is_enabled;
                        this.refresh(Duration::ZERO, cx);
                    }
                }),
            };
            this.refresh(Duration::ZERO, cx);
            this
        });
        cx.set_global(GlobalPlayer(player));
    }

    pub fn state(&self) -> &PlayerState {
        &self.state
    }

    pub fn position(&self) -> Option<Duration> {
        match &self.state {
            PlayerState::Active { track, measured_at } => {
                Some(track.position_after(measured_at.elapsed()))
            }
            PlayerState::Hidden | PlayerState::NotAllowed => None,
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.is_enabled
    }

    pub fn is_app_installed(&self) -> bool {
        self.is_app_installed
    }

    pub fn error(&self) -> Option<&SharedString> {
        self.error.as_ref()
    }

    /// With this, everything goes through the login, and the Spotify app isn't needed.
    fn api(&self, cx: &App) -> Option<WebApi> {
        if !PLAYS_WITHOUT_APP {
            return None;
        }
        let account = self.account.read(cx);
        match account.login() {
            Login::LoggedIn(api) if !account.needs_premium() => Some(api.clone()),
            _ => None,
        }
    }

    fn account_changed(&mut self, cx: &mut Context<Self>) {
        let has_api = self.api(cx).is_some();
        if self.had_api == has_api {
            return;
        }
        self.had_api = has_api;
        self.error = None;
        self.quiet_until = None;
        if !has_api {
            self.stop_web_player();
        } else if self.is_watched {
            self.start_web_player(cx);
        }
        self.set_state(PlayerState::Hidden, cx);
        self.refresh(Duration::ZERO, cx);
    }

    pub fn set_watched(&mut self, is_watched: bool, cx: &mut Context<Self>) {
        self.is_watched = is_watched;
        if !is_watched {
            return;
        }
        self.error = None;
        self.start_web_player(cx);
        #[cfg(target_os = "windows")]
        cx.spawn(async move |this, cx| {
            let is_installed = cx
                .background_spawn(async { crate::app_windows::is_installed() })
                .await;
            this.update(cx, |this, cx| {
                this.is_app_installed = is_installed;
                cx.notify();
            })
            .ok();
        })
        .detach();
        self.refresh(Duration::ZERO, cx);
    }

    fn start_web_player(&mut self, cx: &mut Context<Self>) {
        if self.web_player.is_some() || !self.is_enabled || self.api(cx).is_none() {
            return;
        }
        match WebPlayer::start() {
            Ok((web_player, mut events)) => {
                self.web_player = Some(web_player);
                self.web_player_task = Some(cx.spawn(async move |this, cx| {
                    while let Some(event) = events.next().await {
                        if this
                            .update(cx, |this, cx| this.handle_web_player(event, cx))
                            .is_err()
                        {
                            break;
                        }
                    }
                }));
            }
            Err(error) => self.web_player_failed(&format!("{error:#}"), cx),
        }
    }

    fn stop_web_player(&mut self) {
        self.web_player = None;
        self.web_player_task = None;
        self.own_device = None;
        self.plays_here = false;
    }

    /// Other devices still work without it.
    fn web_player_failed(&mut self, error: &str, cx: &mut Context<Self>) {
        log::error!("The Spotify player failed: {error}");
        let was_playing = self.plays_here;
        self.stop_web_player();
        self.error = Some("Kade can't play music itself right now".into());
        if was_playing {
            self.refresh(CHANGE_DELAY, cx);
        }
        cx.notify();
    }

    fn handle_web_player(&mut self, event: WebPlayerEvent, cx: &mut Context<Self>) {
        match event {
            WebPlayerEvent::TokenNeeded => {
                let Some(api) = self.api(cx) else {
                    return;
                };
                cx.spawn(async move |this, cx| {
                    let token = cx
                        .background_spawn(async move { api.access_token(None).await })
                        .await;
                    this.update(cx, |this, cx| match token {
                        Ok(token) => {
                            if let Some(web_player) = &this.web_player {
                                web_player.set_token(&token);
                            }
                        }
                        Err(error) => {
                            this.account
                                .update(cx, |account, cx| account.handle_error(&error, cx));
                            this.web_player_failed(&format!("{error:#}"), cx);
                        }
                    })
                    .ok();
                })
                .detach();
            }
            WebPlayerEvent::Ready(device) => {
                self.own_device = Some(device);
                cx.notify();
            }
            WebPlayerEvent::NotReady => self.own_device = None,
            WebPlayerEvent::State(Some(track)) => {
                self.plays_here = true;
                self.refresh_task = None;
                self.set_state(
                    PlayerState::Active {
                        track,
                        measured_at: Instant::now(),
                    },
                    cx,
                );
            }
            WebPlayerEvent::State(None) => {
                if self.plays_here {
                    self.plays_here = false;
                    self.refresh(CHANGE_DELAY, cx);
                }
            }
            WebPlayerEvent::AccountError(_) => self
                .account
                .update(cx, |account, cx| account.set_needs_premium(cx)),
            WebPlayerEvent::InitializationError(error)
            | WebPlayerEvent::AuthenticationError(error) => self.web_player_failed(&error, cx),
            WebPlayerEvent::PlaybackError(error) => {
                log::error!("Spotify could not play a song: {error}");
                self.error = Some("Spotify could not play this song".into());
                cx.notify();
            }
        }
    }

    /// Plays on the device that is active, or else in Kade.
    pub fn play(&mut self, play: Play, api: WebApi, cx: &mut Context<Self>) -> Task<Result<()>> {
        let executor = cx.background_executor().clone();
        if !PLAYS_WITHOUT_APP {
            return cx.background_spawn(async move {
                match &play {
                    Play::On(device) => api.move_to(device, &executor).await,
                    _ => api.play(&play).await,
                }
            });
        }
        self.error = None;
        self.start_web_player(cx);
        cx.spawn(async move |this, cx| {
            let play = std::sync::Arc::new(play);
            let played = cx
                .background_spawn({
                    let (api, play) = (api.clone(), play.clone());
                    async move {
                        match &*play {
                            Play::On(device) => api.move_to(device, &executor).await,
                            _ => api.play_on(&play, None).await,
                        }
                    }
                })
                .await;
            match played {
                Err(error) if error.is::<NoActiveDevice>() => {}
                played => return played,
            }
            let device = wait_for_own_device(&this, cx).await;
            cx.background_spawn(async move {
                match device {
                    Some(device) => api.play_on(&play, Some(&device)).await,
                    None => api.play(&play).await,
                }
            })
            .await
        })
    }

    pub fn run(&mut self, command: Command, cx: &mut Context<Self>) {
        if let Some(api) = self.api(cx) {
            self.run_with_api(command, api, cx);
            return;
        }
        // Not in `refresh_task`, where a change of song would cancel it.
        cx.spawn(async move |this, cx| {
            let result = ask_app(Some(command), cx).await;
            this.update(cx, |this, cx| this.apply(result, cx)).ok();
        })
        .detach();
    }

    fn run_with_api(&mut self, command: Command, api: WebApi, cx: &mut Context<Self>) {
        self.error = None;
        let track = match &self.state {
            PlayerState::Active { track, .. } => Some(track.clone()),
            PlayerState::Hidden | PlayerState::NotAllowed => None,
        };
        if self.plays_here
            && let Some(web_player) = &self.web_player
        {
            match command {
                Command::PlayPause => return web_player.run("togglePlay", None),
                Command::Next => return web_player.run("nextTrack", None),
                Command::Previous => return web_player.run("previousTrack", None),
                Command::Seek(position) => {
                    let position = position.as_secs_f64() * 1000.;
                    return web_player.run("seek", Some(position.into()));
                }
                // Spotify's player has no function for this.
                Command::ToggleShuffle => {}
            }
        }
        let task = match (command, track) {
            (_, Some(track)) if command != Command::PlayPause || track.is_playing => {
                cx.background_spawn(async move { api.control(command, &track).await })
            }
            (Command::PlayPause, _) => self.play(Play::Resume, api, cx),
            _ => return,
        };
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if let Err(error) = result {
                    log::error!("Spotify request failed: {error:#}");
                    this.error = Some(error.to_string().into());
                    this.account
                        .update(cx, |account, cx| account.handle_error(&error, cx));
                    cx.notify();
                }
                this.refresh(CHANGE_DELAY, cx);
            })
            .ok();
        })
        .detach();
    }

    pub fn seek(&mut self, position: Duration, cx: &mut Context<Self>) {
        let PlayerState::Active { track, measured_at } = &mut self.state else {
            return;
        };
        track.position_seconds = position.min(track.duration()).as_secs_f64();
        *measured_at = Instant::now();
        cx.notify();
        if let Some(api) = self.api(cx) {
            self.run_with_api(Command::Seek(position), api, cx);
            return;
        }
        cx.spawn(async move |this, cx| {
            let result = ask_app(Some(Command::Seek(position)), cx).await;
            this.update(cx, |this, cx| match result {
                // The answer can still have the old position.
                Ok(PlayerState::Active { .. }) => this.refresh(SETTLE_TIME, cx),
                result => this.apply(result, cx),
            })
            .ok();
        })
        .detach();
    }

    pub fn refresh(&mut self, delay: Duration, cx: &mut Context<Self>) {
        if !self.is_enabled {
            self.refresh_task = None;
            self.stop_web_player();
            self.set_state(PlayerState::Hidden, cx);
            return;
        }
        if self.plays_here {
            return;
        }
        let Some(api) = self.api(cx) else {
            self.refresh_task = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(delay).await;
                let result = ask_app(None, cx).await;
                this.update(cx, |this, cx| this.apply(result, cx)).ok();
            }));
            return;
        };
        let quiet = self
            .quiet_until
            .map(|until| until.saturating_duration_since(Instant::now()))
            .unwrap_or_default();
        self.refresh_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay.max(quiet)).await;
            let playback = cx
                .background_spawn(async move { api.playback().await })
                .await;
            this.update(cx, |this, cx| this.apply_playback(playback, cx))
                .ok();
        }));
    }

    fn apply_playback(&mut self, playback: Result<Option<Track>>, cx: &mut Context<Self>) {
        if self.plays_here {
            return;
        }
        match playback {
            Ok(track) => {
                let state = track.map_or(PlayerState::Hidden, |track| PlayerState::Active {
                    track,
                    measured_at: Instant::now(),
                });
                self.set_state(state, cx);
            }
            Err(error) => {
                log::error!("Could not ask Spotify what is playing: {error:#}");
                if let Some(limit) = error.downcast_ref::<TooManyRequests>() {
                    let pause = limit.retry_after.unwrap_or_default().max(PAUSE_AFTER_LIMIT);
                    self.quiet_until = Some(Instant::now() + pause);
                }
                self.account
                    .update(cx, |account, cx| account.handle_error(&error, cx));
                if self.api(cx).is_none() {
                    return;
                }
            }
        }
        let remaining = match &self.state {
            PlayerState::Active { track, .. } if track.is_playing => Some(
                track
                    .duration()
                    .saturating_sub(self.position().unwrap_or_default()),
            ),
            _ => None,
        };
        if let Some(delay) = time_until_next_look(self.is_watched, remaining) {
            self.refresh(delay, cx);
        }
    }

    fn apply(&mut self, result: Result<PlayerState>, cx: &mut Context<Self>) {
        // The login can have ended the need for the app while it was asked.
        if self.api(cx).is_some() {
            return;
        }
        match result {
            Ok(state) => self.set_state(state, cx),
            Err(error) => {
                log::error!("Spotify did not answer: {error:#}");
                self.set_state(PlayerState::Hidden, cx);
            }
        }
    }

    fn set_state(&mut self, state: PlayerState, cx: &mut Context<Self>) {
        self.state = state;
        cx.notify();
    }
}

async fn wait_for_own_device(
    player: &WeakEntity<Player>,
    cx: &mut AsyncApp,
) -> Option<SharedString> {
    let started_at = Instant::now();
    while started_at.elapsed() < PLAYER_START_TIMEOUT {
        let (device, is_starting) = player
            .read_with(cx, |player, _| {
                (player.own_device.clone(), player.web_player.is_some())
            })
            .ok()?;
        if device.is_some() || !is_starting {
            return device;
        }
        cx.background_executor()
            .timer(Duration::from_millis(100))
            .await;
    }
    None
}

/// `remaining` is the rest of the song, if one is playing. Without one, nothing changes by itself.
fn time_until_next_look(is_watched: bool, remaining: Option<Duration>) -> Option<Duration> {
    let interval = if is_watched {
        WATCHED_INTERVAL
    } else {
        remaining.map(|_| PLAYING_INTERVAL)?
    };
    let song_end = remaining.map(|remaining| remaining + Duration::from_secs(1));
    Some(song_end.map_or(interval, |song_end| song_end.min(interval)))
}

#[cfg(target_os = "windows")]
async fn ask_app(command: Option<Command>, cx: &AsyncApp) -> Result<PlayerState> {
    cx.background_spawn(async move { crate::app_windows::ask(command) })
        .await
}

#[cfg(not(target_os = "windows"))]
async fn ask_app(command: Option<Command>, _: &AsyncApp) -> Result<PlayerState> {
    let output = new_command("/usr/bin/osascript")
        .args(["-l", "JavaScript", "-e", PLAYER_SCRIPT])
        .args(command.map(Command::arguments).unwrap_or_default())
        .output()
        .await
        .context("failed to run osascript")?;
    parse_output(
        output.status.success(),
        &String::from_utf8_lossy(&output.stdout),
        &String::from_utf8_lossy(&output.stderr),
    )
}

#[cfg(not(target_os = "windows"))]
fn parse_output(succeeded: bool, output: &str, error: &str) -> Result<PlayerState> {
    if !succeeded {
        if error.contains(NOT_ALLOWED_ERROR) {
            return Ok(PlayerState::NotAllowed);
        }
        anyhow::bail!("{}", error.trim());
    }
    let track = serde_json::from_str::<Option<Track>>(output.trim())
        .context("the answer could not be read")?;
    Ok(match track {
        Some(track) => PlayerState::Active {
            track,
            measured_at: Instant::now(),
        },
        None => PlayerState::Hidden,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAYING: &str = r#"{"is_playing":true,"is_shuffling":false,"position_seconds":84.5,
        "duration_milliseconds":221000,"uri":"spotify:track:1","name":"Midnight Drive","artist":"The Example Band",
        "album":"Night Songs","cover_url":"https://i.scdn.co/image/1"}"#;

    fn playing_track() -> Track {
        serde_json::from_str(PLAYING).expect("the track should be valid")
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn test_reads_the_answers_of_the_script() {
        let state = parse_output(true, PLAYING, "").expect("a playing song is a valid answer");
        assert!(matches!(state, PlayerState::Active { track, .. } if track == playing_track()));

        let state = parse_output(true, "null\n", "").expect("a closed Spotify is a valid answer");
        assert!(matches!(state, PlayerState::Hidden));

        let state = parse_output(
            false,
            "",
            "execution error: Error: Not authorized to send Apple events to Spotify. (-1743)",
        )
        .expect("a missing permission is a valid answer");
        assert!(matches!(state, PlayerState::NotAllowed));

        assert!(parse_output(false, "", "execution error: Error: Oops (-600)").is_err());
        assert!(parse_output(true, "not json", "").is_err());
    }

    #[test]
    fn test_position_only_moves_while_playing() {
        let mut track = playing_track();
        let minute = Duration::from_secs(60);
        assert_eq!(track.position_after(minute), Duration::from_millis(144_500));
        assert_eq!(track.position_after(minute * 10), track.duration());

        track.is_playing = false;
        assert_eq!(track.position_after(minute), Duration::from_millis(84_500));
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn test_commands_for_the_script() {
        assert_eq!(Command::Next.arguments(), ["next"]);
        assert_eq!(
            Command::Seek(Duration::from_millis(84_500)).arguments(),
            ["seek", "84.5"]
        );
    }

    #[test]
    fn test_only_loads_covers_over_https() {
        let mut track = playing_track();
        assert!(track.cover_url().is_some());
        for url in [None, Some(""), Some("file:///etc/passwd")] {
            track.cover_url = url.map(Into::into);
            assert_eq!(track.cover_url(), None);
        }
    }

    #[test]
    fn test_asks_rarely_what_other_devices_play() {
        let seconds = Duration::from_secs;
        assert_eq!(time_until_next_look(false, None), None);
        assert_eq!(time_until_next_look(true, None), Some(seconds(10)));
        assert_eq!(
            time_until_next_look(false, Some(seconds(200))),
            Some(seconds(30))
        );
        assert_eq!(
            time_until_next_look(true, Some(seconds(4))),
            Some(seconds(5))
        );
    }
}
