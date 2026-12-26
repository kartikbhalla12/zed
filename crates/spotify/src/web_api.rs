//! The part of Spotify that needs a login: search, playlists, Liked Songs, the queue and devices.

use crate::player::{Command, Track};
use anyhow::{Context as _, Result};
use base64::Engine as _;
use futures::{AsyncReadExt as _, channel::mpsc::UnboundedSender, lock::Mutex};
use gpui::{
    BackgroundExecutor, SharedString,
    http_client::{AsyncBody, HttpClient, HttpRequestExt as _, Method, RedirectPolicy, Request},
};
use rand::Rng as _;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use url::form_urlencoded;

const AUTHORIZE_URL: &str = "https://accounts.spotify.com/authorize";
const TOKEN_URL: &str = "https://accounts.spotify.com/api/token";
const API_URL: &str = "https://api.spotify.com/v1";
/// Lets Kade play the music itself.
const PLAYING_SCOPES: &str = "streaming user-read-email user-read-private";
const SCOPES: &str = "user-read-playback-state user-modify-playback-state \
    playlist-read-private playlist-read-collaborative user-library-read user-library-modify";
const TIMEOUT: Duration = Duration::from_secs(20);
/// Replaces a token before it ends, so that it doesn't end on the way to Spotify.
const EXPIRY_MARGIN: Duration = Duration::from_secs(60);
/// The pauses before trying again to move the music to another device. Spotify often answers with
/// a server error when the music moves several times in a row.
const MOVE_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_millis(700),
    Duration::from_millis(1500),
    Duration::from_secs(3),
];

/// Spotify no longer accepts the saved login, so the user has to log in again.
#[derive(Debug, thiserror::Error)]
#[error("Your Spotify login has ended. Log in again.")]
pub(crate) struct LoginEnded;

#[derive(Debug, thiserror::Error)]
#[cfg_attr(
    target_os = "macos",
    error("No device is ready to play. Open Spotify on this Mac or on another device.")
)]
#[cfg_attr(
    not(target_os = "macos"),
    error("No device is ready to play. Open Spotify on this computer or on another device.")
)]
pub(crate) struct NoActiveDevice;

/// Either the user or the owner of the Client ID has a free account.
#[derive(Debug, thiserror::Error)]
#[error("This needs Spotify Premium")]
pub(crate) struct NeedsPremium;

#[derive(Debug, thiserror::Error)]
#[error("Too many requests to Spotify. Try again {}.", match .retry_after {
    Some(time) => format!("in {} seconds", time.as_secs()),
    None => "later".to_string(),
})]
pub(crate) struct TooManyRequests {
    pub retry_after: Option<Duration>,
}

#[derive(Debug, thiserror::Error)]
#[error("Spotify has a problem right now (error {status}). Try again in a moment.")]
pub(crate) struct ServerError {
    pub status: u16,
}

#[derive(Debug, thiserror::Error)]
#[error("Spotify can't reach this device anymore. Open Spotify on it and try again.")]
pub(crate) struct DeviceGone;

pub(crate) struct Pkce {
    pub verifier: String,
    pub challenge: String,
    /// Shows that an answer belongs to the login that was started here.
    pub state: String,
}

impl Pkce {
    pub fn generate() -> Self {
        let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let random_text = || {
            let mut bytes = [0u8; 32];
            rand::rng().fill(&mut bytes);
            engine.encode(bytes)
        };
        let verifier = random_text();
        Self {
            challenge: engine.encode(Sha256::digest(verifier.as_bytes())),
            verifier,
            state: random_text(),
        }
    }
}

fn encode_form(fields: &[(&str, &str)]) -> String {
    form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields)
        .finish()
}

pub(crate) fn authorize_url(client_id: &str, redirect_uri: &str, pkce: &Pkce) -> String {
    let scopes = if crate::PLAYS_WITHOUT_APP {
        format!("{PLAYING_SCOPES} {SCOPES}")
    } else {
        SCOPES.to_string()
    };
    let query = encode_form(&[
        ("client_id", client_id),
        ("response_type", "code"),
        ("redirect_uri", redirect_uri),
        ("code_challenge_method", "S256"),
        ("code_challenge", &pkce.challenge),
        ("state", &pkce.state),
        ("scope", &scopes),
    ]);
    format!("{AUTHORIZE_URL}?{query}")
}

#[derive(Deserialize)]
struct TokenAnswer {
    access_token: String,
    expires_in: u64,
    refresh_token: Option<String>,
}

struct AccessToken {
    token: String,
    expires_at: Instant,
}

struct Session {
    refresh_token: String,
    access: Option<AccessToken>,
}

#[derive(Clone)]
pub(crate) struct WebApi {
    http_client: Arc<dyn HttpClient>,
    client_id: Arc<str>,
    session: Arc<Mutex<Session>>,
    /// Spotify sometimes replaces the refresh token, and the old one then stops working.
    replaced_refresh_tokens: UnboundedSender<String>,
}

impl WebApi {
    pub fn new(
        http_client: Arc<dyn HttpClient>,
        client_id: Arc<str>,
        refresh_token: String,
        replaced_refresh_tokens: UnboundedSender<String>,
    ) -> Self {
        Self {
            http_client,
            client_id,
            session: Arc::new(Mutex::new(Session {
                refresh_token,
                access: None,
            })),
            replaced_refresh_tokens,
        }
    }

    /// Returns the refresh token, which is what has to be saved.
    pub async fn log_in(
        http_client: &Arc<dyn HttpClient>,
        client_id: &str,
        redirect_uri: &str,
        code: &str,
        verifier: &str,
    ) -> Result<String> {
        let answer = request_token(
            http_client,
            &[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", redirect_uri),
                ("client_id", client_id),
                ("code_verifier", verifier),
            ],
        )
        .await?;
        answer
            .refresh_token
            .context("Spotify did not return a login that can be saved")
    }

    /// `rejected` is a token that Spotify refused, even though it should still work.
    pub async fn access_token(&self, rejected: Option<&str>) -> Result<String> {
        // Held while asking, so that requests at the same time share one new token.
        let mut session = self.session.lock().await;
        if let Some(access) = &session.access
            && access.expires_at > Instant::now()
            && Some(access.token.as_str()) != rejected
        {
            return Ok(access.token.clone());
        }
        let answer = request_token(
            &self.http_client,
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", &session.refresh_token),
                ("client_id", &self.client_id),
            ],
        )
        .await?;
        if let Some(refresh_token) = answer.refresh_token
            && refresh_token != session.refresh_token
        {
            session.refresh_token = refresh_token.clone();
            if self
                .replaced_refresh_tokens
                .unbounded_send(refresh_token)
                .is_err()
            {
                log::debug!("logged out of Spotify while renewing the login");
            }
        }
        let lifetime = Duration::from_secs(answer.expires_in).saturating_sub(EXPIRY_MARGIN);
        session.access = Some(AccessToken {
            token: answer.access_token.clone(),
            expires_at: Instant::now() + lifetime,
        });
        Ok(answer.access_token)
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<Value>,
    ) -> Result<Vec<u8>> {
        let mut url = format!("{API_URL}{path}");
        if !query.is_empty() {
            url = format!("{url}?{}", encode_form(query));
        }
        let mut token = self.access_token(None).await?;
        let mut is_retry = false;
        loop {
            let body = match &body {
                Some(body) => Some(("application/json", serde_json::to_vec(body)?)),
                None => None,
            };
            let answer = send(
                &self.http_client,
                method.clone(),
                &url,
                Some(&format!("Bearer {token}")),
                body,
            )
            .await?;
            match answer.status {
                200..=299 => return Ok(answer.body),
                401 if !is_retry => {
                    is_retry = true;
                    token = self.access_token(Some(&token)).await?;
                }
                401 => return Err(LoginEnded.into()),
                _ => return Err(api_error(&answer)),
            }
        }
    }

    async fn get<T: DeserializeOwned>(&self, path: &str, query: &[(&str, &str)]) -> Result<T> {
        let body = self.request(Method::GET, path, query, None).await?;
        serde_json::from_slice(&body).context("Spotify's answer could not be read")
    }

    pub async fn library_page(&self, library: Library, offset: usize) -> Result<LibraryPage> {
        let offset = offset.to_string();
        let limit = PAGE_SIZE.to_string();
        let query = [("limit", limit.as_str()), ("offset", offset.as_str())];
        Ok(match library {
            Library::Playlists => {
                let page: Page<Playlist> = self.get("/me/playlists", &query).await?;
                LibraryPage {
                    total: page.total,
                    is_last: page.next.is_none(),
                    rows: page.into_items().map(Playlist::into_row).collect(),
                }
            }
            Library::LikedSongs => {
                let page: Page<SavedSong> = self.get("/me/tracks", &query).await?;
                LibraryPage {
                    total: page.total,
                    is_last: page.next.is_none(),
                    rows: song_rows(page.into_items().filter_map(|saved| saved.track)),
                }
            }
        })
    }

    pub async fn queue(&self) -> Result<Vec<Row>> {
        let queue: Queue = self.get("/me/player/queue", &[]).await?;
        Ok(song_rows(queue.queue.into_iter().flatten()))
    }

    pub async fn devices(&self) -> Result<Vec<Row>> {
        Ok(self
            .usable_devices()
            .await?
            .into_iter()
            .map(|(id, device)| Row {
                title: device.name,
                detail: if device.is_active {
                    "Playing here".into()
                } else {
                    device.kind
                },
                cover_url: None,
                action: RowAction::MoveTo(id),
            })
            .collect())
    }

    async fn usable_devices(&self) -> Result<Vec<(SharedString, Device)>> {
        let devices: Devices = self.get("/me/player/devices", &[]).await?;
        Ok(devices
            .devices
            .into_iter()
            .filter(|device| !device.is_restricted)
            .filter_map(|device| Some((device.id.clone()?, device)))
            .collect())
    }

    pub async fn search(&self, text: &str) -> Result<Vec<Row>> {
        let results: SearchResults = self
            .get(
                "/search",
                &[
                    ("q", text),
                    ("type", "track,artist,playlist"),
                    ("limit", "6"),
                ],
            )
            .await?;
        let songs = song_rows(results.tracks.into_items());
        let artists = results.artists.into_items().take(3).map(|artist| Row {
            title: artist.name,
            detail: "Artist".into(),
            cover_url: smallest_image(&artist.images),
            action: RowAction::PlayAll(artist.uri),
        });
        let playlists = results.playlists.into_items().map(Playlist::into_row);
        Ok(songs.into_iter().chain(artists).chain(playlists).collect())
    }

    pub async fn is_liked(&self, uri: &str) -> Result<bool> {
        let liked: Vec<bool> = self.get("/me/library/contains", &[("uris", uri)]).await?;
        Ok(liked.first().copied().unwrap_or(false))
    }

    pub async fn set_liked(&self, uri: &str, is_liked: bool) -> Result<()> {
        let method = if is_liked {
            Method::PUT
        } else {
            Method::DELETE
        };
        self.request(method, "/me/library", &[("uris", uri)], None)
            .await?;
        Ok(())
    }

    /// Without a device, this plays on the one that is active.
    pub async fn play_on(&self, play: &Play, device_id: Option<&str>) -> Result<()> {
        let (path, body) = match play {
            Play::On(device_id) => ("/me/player", json!({ "device_ids": [device_id] })),
            Play::All(uri) => ("/me/player/play", json!({ "context_uri": uri })),
            Play::Songs(uris) => ("/me/player/play", json!({ "uris": uris })),
            Play::Resume => match device_id {
                Some(device_id) => (
                    "/me/player",
                    json!({ "device_ids": [device_id], "play": true }),
                ),
                None => ("/me/player/play", json!({})),
            },
        };
        let query = device_id
            .filter(|_| path == "/me/player/play")
            .map(|device_id| ("device_id", device_id));
        self.request(Method::PUT, path, query.as_slice(), Some(body))
            .await?;
        Ok(())
    }

    /// Goes on with the current song on another device, even if Spotify fails at first.
    pub async fn move_to(&self, device_id: &str, executor: &BackgroundExecutor) -> Result<()> {
        let play = Play::On(device_id.to_string().into());
        for delay in MOVE_RETRY_DELAYS {
            match self.play_on(&play, None).await {
                Err(error) if error.is::<ServerError>() => {
                    log::warn!("Spotify could not move the music, trying again: {error:#}");
                }
                moved => return moved,
            }
            executor.timer(delay).await;
            // The music can have moved in spite of the error.
            match self.usable_devices().await {
                Ok(devices) => match devices.iter().find(|(id, _)| id.as_ref() == device_id) {
                    Some((_, device)) if device.is_active => return Ok(()),
                    Some(_) => {}
                    None => return Err(DeviceGone.into()),
                },
                Err(error) if error.is::<ServerError>() => {}
                Err(error) => return Err(error),
            }
        }
        self.play_on(&play, None).await
    }

    /// Plays on any device if none is active.
    pub async fn play(&self, play: &Play) -> Result<()> {
        let played = self.play_on(play, None).await;
        match played {
            Err(error) if error.is::<NoActiveDevice>() => {
                let devices = self.usable_devices().await?;
                let (device_id, _) = devices
                    .iter()
                    .find(|(_, device)| device.kind.eq_ignore_ascii_case("computer"))
                    .or_else(|| devices.first())
                    .ok_or(NoActiveDevice)?;
                self.play_on(play, Some(device_id)).await
            }
            played => played,
        }
    }

    /// What the user listens to, on any device.
    pub async fn playback(&self) -> Result<Option<Track>> {
        let query = [("additional_types", "episode")];
        let body = self
            .request(Method::GET, "/me/player", &query, None)
            .await?;
        if body.is_empty() {
            return Ok(None);
        }
        let playback: Playback =
            serde_json::from_slice(&body).context("Spotify's answer could not be read")?;
        Ok(playback.into_track())
    }

    /// `track` is the current state, because Spotify can't toggle anything.
    pub async fn control(&self, command: Command, track: &Track) -> Result<()> {
        let (method, path, query) = match command {
            Command::PlayPause if track.is_playing => (Method::PUT, "pause", None),
            Command::PlayPause => return self.play_on(&Play::Resume, None).await,
            Command::Next => (Method::POST, "next", None),
            Command::Previous => (Method::POST, "previous", None),
            Command::ToggleShuffle => (
                Method::PUT,
                "shuffle",
                Some(("state", (!track.is_shuffling).to_string())),
            ),
            Command::Seek(position) => (
                Method::PUT,
                "seek",
                Some(("position_ms", position.as_millis().to_string())),
            ),
        };
        let query = query.as_ref().map(|(name, value)| (*name, value.as_str()));
        self.request(
            method,
            &format!("/me/player/{path}"),
            query.as_slice(),
            Some(json!({})),
        )
        .await?;
        Ok(())
    }
}

struct Answer {
    status: u16,
    retry_after: Option<String>,
    body: Vec<u8>,
}

/// Never follows redirects, so that the login only goes to Spotify.
async fn send(
    http_client: &Arc<dyn HttpClient>,
    method: Method,
    url: &str,
    authorization: Option<&str>,
    body: Option<(&str, Vec<u8>)>,
) -> Result<Answer> {
    let mut request = Request::builder()
        .method(method)
        .uri(url)
        .header("User-Agent", "Kade")
        .follow_redirects(RedirectPolicy::NoFollow)
        .timeout(TIMEOUT);
    if let Some(authorization) = authorization {
        request = request.header("Authorization", authorization);
    }
    let body = match body {
        Some((content_type, body)) => {
            request = request.header("Content-Type", content_type);
            AsyncBody::from(body)
        }
        None => AsyncBody::empty(),
    };
    let request = request
        .body(body)
        // The error is left out because it is about the headers, which hold the token.
        .ok()
        .context("could not build the request to Spotify")?;
    let mut response = http_client
        .send(request)
        .await
        .context("Could not reach Spotify")?;
    let mut body = Vec::new();
    response
        .body_mut()
        .read_to_end(&mut body)
        .await
        .context("The connection to Spotify was interrupted")?;
    Ok(Answer {
        status: response.status().as_u16(),
        retry_after: response
            .headers()
            .get("Retry-After")
            .and_then(|value| value.to_str().ok())
            .map(ToString::to_string),
        body,
    })
}

async fn request_token(
    http_client: &Arc<dyn HttpClient>,
    fields: &[(&str, &str)],
) -> Result<TokenAnswer> {
    let answer = send(
        http_client,
        Method::POST,
        TOKEN_URL,
        None,
        Some((
            "application/x-www-form-urlencoded",
            encode_form(fields).into_bytes(),
        )),
    )
    .await?;
    if (200..300).contains(&answer.status) {
        // The error is left out because it can quote the answer, which holds the tokens.
        return serde_json::from_slice(&answer.body)
            .ok()
            .context("Spotify's answer to the login could not be read");
    }

    #[derive(Deserialize)]
    struct TokenError {
        error: String,
    }
    let error = serde_json::from_slice::<TokenError>(&answer.body)
        .map(|error| error.error)
        .unwrap_or_default();
    match error.as_str() {
        "invalid_grant" => Err(LoginEnded.into()),
        "invalid_client" => anyhow::bail!("Spotify does not know this Client ID"),
        _ => anyhow::bail!("Spotify refused the login (error {})", answer.status),
    }
}

fn api_error(answer: &Answer) -> anyhow::Error {
    #[derive(Default, Deserialize)]
    struct Details {
        #[serde(default)]
        message: String,
        #[serde(default)]
        reason: String,
    }
    #[derive(Default, Deserialize)]
    struct ApiError {
        #[serde(default)]
        error: Details,
    }
    let details = serde_json::from_slice::<ApiError>(&answer.body)
        .unwrap_or_default()
        .error;
    if details.reason == "NO_ACTIVE_DEVICE" {
        return NoActiveDevice.into();
    }
    if details.reason == "PREMIUM_REQUIRED" {
        return NeedsPremium.into();
    }
    // The owner of the Client ID needs Premium too. Spotify gives no reason for that.
    if answer.status == 403 && details.message.to_lowercase().contains("premium") {
        return NeedsPremium.into();
    }
    if answer.status == 429 {
        let retry_after = answer
            .retry_after
            .as_ref()
            .and_then(|seconds| seconds.parse().ok())
            .map(Duration::from_secs);
        return TooManyRequests { retry_after }.into();
    }
    if (500..600).contains(&answer.status) {
        return ServerError {
            status: answer.status,
        }
        .into();
    }
    if details.message.is_empty() {
        anyhow::anyhow!("Spotify returned error {}", answer.status)
    } else {
        anyhow::anyhow!("Spotify: {}", details.message)
    }
}

/// The most that Spotify returns at once.
pub(crate) const PAGE_SIZE: usize = 50;

/// The lists that can be long, so they are loaded page by page and kept on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Library {
    Playlists,
    LikedSongs,
}

#[derive(Debug)]
pub(crate) struct LibraryPage {
    pub rows: Vec<Row>,
    /// Counts items that are no longer available too, which have no row.
    pub total: usize,
    pub is_last: bool,
}

pub(crate) enum Play {
    /// A playlist or an artist.
    All(SharedString),
    /// The songs one after the other.
    Songs(Vec<SharedString>),
    /// Goes on with the current song on another device.
    On(SharedString),
    /// Goes on with the last song.
    Resume,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) enum RowAction {
    PlayAll(SharedString),
    PlaySong(SharedString),
    MoveTo(SharedString),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Row {
    pub title: SharedString,
    pub detail: SharedString,
    pub cover_url: Option<SharedString>,
    pub action: RowAction,
}

fn song_rows(songs: impl IntoIterator<Item = Song>) -> Vec<Row> {
    songs
        .into_iter()
        .map(|song| Row {
            cover_url: smallest_image(&song.album.images).or_else(|| smallest_image(&song.images)),
            detail: song.artist(),
            title: song.name,
            action: RowAction::PlaySong(song.uri),
        })
        .collect()
}

/// Spotify lists images from large to small.
fn smallest_image(images: &Option<Vec<Image>>) -> Option<SharedString> {
    images
        .as_ref()?
        .last()
        .map(|image| image.url.clone())
        .filter(|url| url.starts_with("https://"))
}

/// Spotify leaves gaps for items that are no longer available.
#[derive(Deserialize)]
struct Page<T> {
    items: Vec<Option<T>>,
    #[serde(default)]
    total: usize,
    /// The address of the next page.
    next: Option<String>,
}

impl<T> Page<T> {
    fn into_items(self) -> impl Iterator<Item = T> {
        self.items.into_iter().flatten()
    }
}

#[derive(Deserialize)]
struct Image {
    url: SharedString,
}

#[derive(Deserialize)]
struct Count {
    total: usize,
}

#[derive(Deserialize)]
struct Playlist {
    name: SharedString,
    uri: SharedString,
    images: Option<Vec<Image>>,
    items: Option<Count>,
}

impl Playlist {
    fn into_row(self) -> Row {
        Row {
            title: self.name,
            detail: match self.items.map(|items| items.total) {
                None => "Playlist".into(),
                Some(1) => "1 song".into(),
                Some(count) => format!("{count} songs").into(),
            },
            cover_url: smallest_image(&self.images),
            action: RowAction::PlayAll(self.uri),
        }
    }
}

#[derive(Default, Deserialize)]
struct Named {
    name: SharedString,
}

#[derive(Default, Deserialize)]
struct Album {
    #[serde(default)]
    name: SharedString,
    images: Option<Vec<Image>>,
}

/// A song, or an episode of a podcast, which has a show instead of artists and an album.
#[derive(Deserialize)]
struct Song {
    name: SharedString,
    uri: SharedString,
    #[serde(default)]
    artists: Vec<Named>,
    #[serde(default)]
    album: Album,
    #[serde(default)]
    show: Named,
    images: Option<Vec<Image>>,
    #[serde(default)]
    duration_ms: f64,
}

impl Song {
    /// The podcast for an episode.
    fn artist(&self) -> SharedString {
        if self.artists.is_empty() {
            return self.show.name.clone();
        }
        self.artists
            .iter()
            .map(|artist| artist.name.as_ref())
            .collect::<Vec<_>>()
            .join(", ")
            .into()
    }
}

#[derive(Deserialize)]
struct Playback {
    is_playing: bool,
    #[serde(default)]
    shuffle_state: bool,
    progress_ms: Option<f64>,
    item: Option<Song>,
}

impl Playback {
    fn into_track(self) -> Option<Track> {
        let song = self.item?;
        let images = song.album.images.as_ref().or(song.images.as_ref());
        Some(Track {
            is_playing: self.is_playing,
            is_shuffling: self.shuffle_state,
            position_seconds: self.progress_ms.unwrap_or_default() / 1000.,
            duration_milliseconds: song.duration_ms,
            cover_url: images
                .and_then(|images| images.first())
                .map(|image| image.url.clone()),
            album: song.album.name.clone(),
            artist: song.artist(),
            uri: song.uri,
            name: song.name,
        })
    }
}

#[derive(Deserialize)]
struct SavedSong {
    track: Option<Song>,
}

#[derive(Deserialize)]
struct Queue {
    queue: Vec<Option<Song>>,
}

#[derive(Deserialize)]
struct Artist {
    name: SharedString,
    uri: SharedString,
    images: Option<Vec<Image>>,
}

#[derive(Deserialize)]
struct SearchResults {
    tracks: Page<Song>,
    artists: Page<Artist>,
    playlists: Page<Playlist>,
}

#[derive(Deserialize)]
struct Devices {
    devices: Vec<Device>,
}

#[derive(Deserialize)]
struct Device {
    id: Option<SharedString>,
    name: SharedString,
    #[serde(rename = "type")]
    kind: SharedString,
    is_active: bool,
    is_restricted: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{channel::mpsc::unbounded, executor::block_on};
    use gpui::http_client::{FakeHttpClient, Response};
    use std::sync::Mutex as StdMutex;

    type Requests = Arc<StdMutex<Vec<String>>>;

    /// Answers with each status and body in turn, and records what was asked.
    fn fake_client(answers: Vec<(u16, &'static str)>) -> (Arc<dyn HttpClient>, Requests) {
        let requests = Requests::default();
        let answers = Arc::new(StdMutex::new(answers.into_iter()));
        let client = FakeHttpClient::create({
            let requests = requests.clone();
            move |mut request| {
                let requests = requests.clone();
                let answers = answers.clone();
                async move {
                    let mut body = String::new();
                    request.body_mut().read_to_string(&mut body).await?;
                    let authorization = request
                        .headers()
                        .get("Authorization")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or("-");
                    requests.lock().expect("requests").push(format!(
                        "{} {} {authorization} {body}",
                        request.method(),
                        request.uri()
                    ));
                    let (status, body) = answers
                        .lock()
                        .expect("answers")
                        .next()
                        .context("one request too many")?;
                    Ok(Response::builder().status(status).body(body.into())?)
                }
            }
        });
        (client, requests)
    }

    fn api(
        client: Arc<dyn HttpClient>,
    ) -> (WebApi, futures::channel::mpsc::UnboundedReceiver<String>) {
        let (sender, receiver) = unbounded();
        (
            WebApi::new(client, "client".into(), "old-refresh".into(), sender),
            receiver,
        )
    }

    #[test]
    fn test_challenge_belongs_to_the_verifier() {
        let pkce = Pkce::generate();
        assert_eq!(pkce.verifier.len(), 43);
        assert_ne!(pkce.verifier, pkce.state);
        let url = authorize_url("client", "http://127.0.0.1:8000/callback", &pkce);
        assert!(url.contains(&pkce.challenge));
        assert!(!url.contains(&pkce.verifier), "the verifier is a secret");
        assert!(url.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A8000%2Fcallback"));
    }

    #[test]
    fn test_renews_a_refused_token_once_and_keeps_the_new_login() {
        let (client, requests) = fake_client(vec![
            (200, r#"{"access_token":"a1","expires_in":3600}"#),
            (401, "{}"),
            (
                200,
                r#"{"access_token":"a2","expires_in":3600,"refresh_token":"new-refresh"}"#,
            ),
            (200, "[true]"),
            (200, "[false]"),
        ]);
        let (api, mut replaced) = api(client);
        assert!(block_on(api.is_liked("spotify:track:1")).expect("liked"));
        assert!(!block_on(api.is_liked("spotify:track:2")).expect("not liked"));
        assert_eq!(replaced.try_recv().ok().as_deref(), Some("new-refresh"));

        let requests = requests.lock().expect("requests");
        assert!(requests[1].contains("Bearer a1"));
        assert!(requests[2].contains("refresh_token=old-refresh"));
        assert!(requests[3].contains("Bearer a2"));
        assert!(requests[4].contains("Bearer a2"), "the token is reused");
    }

    #[test]
    fn test_ended_login_is_recognized() {
        let (client, _) = fake_client(vec![(400, r#"{"error":"invalid_grant"}"#)]);
        let error = block_on(api(client).0.library_page(Library::Playlists, 0))
            .expect_err("the login has ended");
        assert!(error.is::<LoginEnded>());

        let (client, _) = fake_client(vec![(503, "")]);
        let error = block_on(api(client).0.library_page(Library::Playlists, 0))
            .expect_err("Spotify is down");
        assert!(!error.is::<LoginEnded>(), "an outage must not log out");
    }

    #[test]
    fn test_plays_on_a_computer_when_nothing_is_active() {
        let (client, requests) = fake_client(vec![
            (200, r#"{"access_token":"a","expires_in":3600}"#),
            (
                404,
                r#"{"error":{"status":404,"message":"No device","reason":"NO_ACTIVE_DEVICE"}}"#,
            ),
            (
                200,
                r#"{"devices":[
                    {"id":"phone","name":"Phone","type":"Smartphone","is_active":false,"is_restricted":false},
                    {"id":"mac","name":"Mac","type":"Computer","is_active":false,"is_restricted":false}
                ]}"#,
            ),
            (204, ""),
        ]);
        block_on(api(client).0.play(&Play::All("spotify:playlist:1".into()))).expect("should play");
        let requests = requests.lock().expect("requests");
        assert!(requests[3].contains("/me/player/play?device_id=mac"));
        assert!(requests[3].contains(r#"{"context_uri":"spotify:playlist:1"}"#));
    }

    const TOKEN: (u16, &str) = (200, r#"{"access_token":"a","expires_in":3600}"#);
    const SERVER_ERROR: (u16, &str) =
        (500, r#"{"error":{"status":500,"message":"Server error."}}"#);
    const PHONE_IS_IDLE: (u16, &str) = (
        200,
        r#"{"devices":[{"id":"phone","name":"Phone","type":"Smartphone","is_active":false,"is_restricted":false}]}"#,
    );
    const PHONE_IS_ACTIVE: (u16, &str) = (
        200,
        r#"{"devices":[{"id":"phone","name":"Phone","type":"Smartphone","is_active":true,"is_restricted":false}]}"#,
    );

    /// Returns how often Kade asked Spotify to move the music too.
    fn move_to_phone(
        answers: Vec<(u16, &'static str)>,
        cx: &mut gpui::TestAppContext,
    ) -> (Result<()>, usize) {
        let (client, requests) = fake_client(answers);
        let (api, _receiver) = api(client);
        let executor = cx.executor();
        let moving = cx
            .executor()
            .spawn(async move { api.move_to("phone", &executor).await });
        for delay in MOVE_RETRY_DELAYS {
            cx.run_until_parked();
            cx.executor().advance_clock(delay);
        }
        cx.run_until_parked();
        let moved = futures::FutureExt::now_or_never(moving).expect("should be done");
        let moves = requests
            .lock()
            .expect("requests")
            .iter()
            .filter(|request| request.starts_with("PUT https://api.spotify.com/v1/me/player "))
            .count();
        (moved, moves)
    }

    #[gpui::test]
    fn test_moves_the_music_in_spite_of_server_errors(cx: &mut gpui::TestAppContext) {
        let (moved, moves) = move_to_phone(
            vec![
                TOKEN,
                SERVER_ERROR,
                PHONE_IS_IDLE,
                SERVER_ERROR,
                (502, ""),
                (204, ""),
            ],
            cx,
        );
        moved.expect("should move in the end");
        assert_eq!(moves, 3);

        let (moved, moves) = move_to_phone(vec![TOKEN, SERVER_ERROR, PHONE_IS_ACTIVE], cx);
        moved.expect("has moved in spite of the error");
        assert_eq!(moves, 1);
    }

    #[gpui::test]
    fn test_stops_moving_the_music_when_it_is_no_use(cx: &mut gpui::TestAppContext) {
        let (moved, moves) =
            move_to_phone(vec![TOKEN, SERVER_ERROR, (200, r#"{"devices":[]}"#)], cx);
        assert!(moved.expect_err("the phone is gone").is::<DeviceGone>());
        assert_eq!(moves, 1);

        let (moved, moves) = move_to_phone(vec![TOKEN, (429, "")], cx);
        assert!(moved.expect_err("too many").is::<TooManyRequests>());
        assert_eq!(moves, 1, "more requests would make it worse");

        let failing = [SERVER_ERROR, PHONE_IS_IDLE].repeat(3);
        let answers = [vec![TOKEN], failing, vec![SERVER_ERROR]].concat();
        let (moved, moves) = move_to_phone(answers, cx);
        assert!(moved.expect_err("Spotify is down").is::<ServerError>());
        assert_eq!(moves, 4);
    }

    #[test]
    fn test_reads_lists_with_gaps_and_episodes() {
        let page: Page<Playlist> = serde_json::from_str(
            r#"{"items":[null,
                {"name":"Focus","uri":"spotify:playlist:1","images":null,"items":{"total":84}},
                {"name":"Shared","uri":"spotify:playlist:2","images":[{"url":"https://i/large"},{"url":"https://i/small"}]}
            ]}"#,
        )
        .expect("playlists");
        let rows = page
            .into_items()
            .map(Playlist::into_row)
            .collect::<Vec<_>>();
        assert_eq!(rows[0].detail, "84 songs");
        assert_eq!(rows[1].detail, "Playlist");
        assert_eq!(rows[1].cover_url.as_deref(), Some("https://i/small"));

        let queue: Queue = serde_json::from_str(
            r#"{"queue":[
                {"name":"Song","uri":"spotify:track:1","artists":[{"name":"A"},{"name":"B"}],"album":{"images":[]}},
                {"name":"Episode","uri":"spotify:episode:1","show":{"name":"Podcast"},"images":[{"url":"https://i/show"}]}
            ]}"#,
        )
        .expect("queue");
        let rows = song_rows(queue.queue.into_iter().flatten());
        assert_eq!(rows[0].detail, "A, B");
        assert_eq!(rows[1].detail, "Podcast");
        assert_eq!(
            rows[1].action,
            RowAction::PlaySong("spotify:episode:1".into())
        );
    }

    #[test]
    fn test_reads_and_controls_what_is_playing() {
        let (client, requests) = fake_client(vec![
            (200, r#"{"access_token":"a","expires_in":3600}"#),
            (
                200,
                r#"{"is_playing":true,"shuffle_state":true,"progress_ms":84500,"item":{
                    "name":"Song","uri":"spotify:track:1","duration_ms":221000,"artists":[{"name":"A"},{"name":"B"}],
                    "album":{"name":"Album","images":[{"url":"https://i/large"},{"url":"https://i/small"}]}}}"#,
            ),
            (204, ""),
            (204, ""),
            (204, ""),
            (204, ""),
        ]);
        let (api, _receiver) = api(client);
        let track = block_on(api.playback())
            .expect("playback")
            .expect("a song is playing");
        assert_eq!(track.artist, "A, B");
        assert_eq!(track.album, "Album");
        assert_eq!(track.cover_url().as_deref(), Some("https://i/large"));
        assert_eq!(track.duration(), Duration::from_secs(221));

        for command in [
            Command::PlayPause,
            Command::ToggleShuffle,
            Command::Seek(Duration::from_secs(3)),
        ] {
            block_on(api.control(command, &track)).expect("should work");
        }
        assert_eq!(block_on(api.playback()).expect("an empty answer"), None);
        let requests = requests.lock().expect("requests");
        assert!(requests[2].starts_with("PUT https://api.spotify.com/v1/me/player/pause "));
        assert!(requests[3].contains("/me/player/shuffle?state=false"));
        assert!(requests[4].contains("/me/player/seek?position_ms=3000"));
    }

    #[test]
    fn test_recognizes_missing_premium_and_limits() {
        let error = |status, retry_after: Option<&str>, body: &str| {
            api_error(&Answer {
                status,
                retry_after: retry_after.map(ToString::to_string),
                body: body.as_bytes().to_vec(),
            })
        };
        for message in [
            r#"{"error":{"status":403,"message":"No","reason":"PREMIUM_REQUIRED"}}"#,
            r#"{"error":{"status":403,"message":"Active premium subscription required for the owner of the app."}}"#,
        ] {
            assert!(error(403, None, message).is::<NeedsPremium>());
        }
        assert!(!error(403, None, "{}").is::<NeedsPremium>());
        assert_eq!(
            error(429, Some("30"), "").to_string(),
            "Too many requests to Spotify. Try again in 30 seconds."
        );
        assert_eq!(
            error(429, None, "").to_string(),
            "Too many requests to Spotify. Try again later."
        );
    }
}
