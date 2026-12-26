use crate::{
    library::{self, LibraryList, SavedLibrary},
    player_popover::Tab,
    web_api::{Library, LoginEnded, NeedsPremium, Pkce, WebApi, authorize_url},
};
use anyhow::{Context as _, Result, ensure};
use db::kvp::KeyValueStore;
use futures::{StreamExt as _, channel::mpsc::unbounded};
use gpui::{App, AppContext as _, Context, Entity, Global, SharedString, Task, TaskExt as _};
use oauth_callback_server::{OAuthCallbackServerConfig, start_oauth_callback_server_with_config};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use util::ResultExt as _;

const CREDENTIALS_URL: &str = "kade-spotify://accounts.spotify.com";
const CLIENT_ID_KEY: &str = "spotify_client_id";
/// Has to be entered in the user's Spotify app. Spotify accepts any port for this address.
pub(crate) const REDIRECT_URI: &str = "http://127.0.0.1:8000/callback";

struct CachedRows {
    list: LibraryList,
    /// False while only the first part of a long list is there.
    is_complete: bool,
    /// `None` if the rows are known to be outdated.
    loaded_at: Option<Instant>,
}

/// What the player showed last, so that opening it again doesn't start from nothing.
#[derive(Default)]
struct Cache {
    rows: HashMap<Tab, CachedRows>,
    errors: HashMap<Tab, SharedString>,
    /// They go on when the player is closed, because long lists take a while.
    tasks: HashMap<Tab, Task<()>>,
    /// The song that was asked about last, and whether the user likes it.
    liked: Option<(SharedString, bool)>,
}

impl Cache {
    fn needs_rows(&self, tab: Tab) -> bool {
        self.rows
            .get(&tab)
            .and_then(|cached| cached.loaded_at)
            .is_none_or(|loaded_at| loaded_at.elapsed() >= tab.max_age())
    }

    fn to_save(&self) -> SavedLibrary {
        let list = |tab| {
            self.rows
                .get(&tab)
                .filter(|cached| cached.is_complete)
                .map(|cached| cached.list.clone())
        };
        SavedLibrary {
            playlists: list(Tab::Playlists),
            liked_songs: list(Tab::LikedSongs),
        }
    }
}

pub(crate) enum Login {
    /// The keychain wasn't read yet.
    Unknown,
    Reading,
    LoggedOut {
        error: Option<SharedString>,
    },
    WaitingForBrowser,
    LoggedIn(WebApi),
}

pub(crate) struct Account {
    login: Login,
    /// Only known once Spotify has refused something.
    needs_premium: bool,
    client_id: SharedString,
    cache: Cache,
    login_task: Option<Task<()>>,
    save_task: Option<Task<()>>,
    library_task: Option<Task<()>>,
}

struct GlobalAccount(Entity<Account>);

impl Global for GlobalAccount {}

impl Account {
    pub fn global(cx: &mut App) -> Entity<Self> {
        if let Some(account) = cx.try_global::<GlobalAccount>() {
            return account.0.clone();
        }
        let client_id = KeyValueStore::global(cx)
            .read_kvp(CLIENT_ID_KEY)
            .log_err()
            .flatten()
            .unwrap_or_default();
        let account = cx.new(|_| Self {
            login: Login::Unknown,
            needs_premium: false,
            client_id: client_id.into(),
            cache: Cache::default(),
            login_task: None,
            save_task: None,
            library_task: None,
        });
        cx.set_global(GlobalAccount(account.clone()));
        account
    }

    pub fn login(&self) -> &Login {
        &self.login
    }

    /// Whether the user is logged in, but Spotify only lets Premium accounts do the rest.
    pub fn needs_premium(&self) -> bool {
        self.needs_premium && matches!(self.login, Login::LoggedIn(_))
    }

    pub fn set_needs_premium(&mut self, cx: &mut Context<Self>) {
        self.needs_premium = true;
        cx.notify();
    }

    pub fn list(&self, tab: Tab) -> Option<&LibraryList> {
        self.cache.rows.get(&tab).map(|cached| &cached.list)
    }

    pub fn list_error(&self, tab: Tab) -> Option<&SharedString> {
        self.cache.errors.get(&tab)
    }

    pub fn is_loading(&self, tab: Tab) -> bool {
        self.cache.tasks.contains_key(&tab)
    }

    /// Loads a list if it is missing or old. Until then, the old one stays.
    pub fn load_list(&mut self, tab: Tab, delay: Duration, cx: &mut Context<Self>) {
        let Login::LoggedIn(api) = &self.login else {
            return;
        };
        if self.is_loading(tab) || !self.cache.needs_rows(tab) {
            return;
        }
        let api = api.clone();
        // Half a list must not pass for the whole one.
        let known = self
            .cache
            .rows
            .get(&tab)
            .filter(|cached| cached.is_complete)
            .map(|cached| cached.list.clone());
        let shows_progress = known.is_none();
        self.cache.errors.remove(&tab);
        let (progress, mut parts) = unbounded();
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let loading = cx.background_spawn(async move {
                let rows = match tab {
                    Tab::Playlists => {
                        return library::load(&api, Library::Playlists, known, progress).await;
                    }
                    Tab::LikedSongs => {
                        return library::load(&api, Library::LikedSongs, known, progress).await;
                    }
                    Tab::UpNext => api.queue().await?,
                    Tab::Devices => api.devices().await?,
                };
                Ok(LibraryList {
                    total: rows.len(),
                    rows: Arc::new(rows),
                })
            });
            while let Some(list) = parts.next().await {
                if !shows_progress {
                    continue;
                }
                this.update(cx, |this, cx| {
                    let loaded_at = None;
                    this.cache.rows.insert(
                        tab,
                        CachedRows {
                            list,
                            is_complete: false,
                            loaded_at,
                        },
                    );
                    cx.notify();
                })
                .ok();
            }
            let result = loading.await;
            this.update(cx, |this, cx| this.finish_list(tab, result, cx))
                .ok();
        });
        self.cache.tasks.insert(tab, task);
        cx.notify();
    }

    fn finish_list(&mut self, tab: Tab, result: Result<LibraryList>, cx: &mut Context<Self>) {
        self.cache.tasks.remove(&tab);
        match result {
            Ok(list) => {
                let loaded_at = Some(Instant::now());
                self.cache.rows.insert(
                    tab,
                    CachedRows {
                        list,
                        is_complete: true,
                        loaded_at,
                    },
                );
                if matches!(tab, Tab::Playlists | Tab::LikedSongs) {
                    self.save_library(cx);
                }
            }
            Err(error) => {
                log::error!("Could not load a Spotify list: {error:#}");
                self.cache.errors.insert(tab, error.to_string().into());
                self.handle_error(&error, cx);
            }
        }
        cx.notify();
    }

    fn save_library(&mut self, cx: &mut Context<Self>) {
        let library = self.cache.to_save();
        // One after the other, so that an older one never replaces a newer one.
        let previous = self.library_task.take();
        self.library_task = Some(cx.background_spawn(async move {
            if let Some(previous) = previous {
                previous.await;
            }
            library.write().log_err();
        }));
    }

    pub fn song_liked(&mut self, uri: &str, is_liked: bool) {
        if let Some(cached) = self.cache.rows.get_mut(&Tab::LikedSongs) {
            if !is_liked {
                cached.list.remove_song(uri);
            }
            cached.loaded_at = None;
        }
    }

    pub fn cached_liked(&self, uri: &str) -> Option<bool> {
        self.cache
            .liked
            .as_ref()
            .filter(|(cached_uri, _)| cached_uri == uri)
            .map(|(_, is_liked)| *is_liked)
    }

    pub fn cache_liked(&mut self, uri: SharedString, is_liked: bool) {
        self.cache.liked = Some((uri, is_liked));
    }

    pub fn client_id(&self) -> &SharedString {
        &self.client_id
    }

    /// Waits until the player is opened, because macOS can ask for permission to read the
    /// keychain.
    pub fn read_saved_login(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.login, Login::Unknown) {
            return;
        }
        if self.client_id.is_empty() {
            self.set_login(Login::LoggedOut { error: None }, cx);
            return;
        }
        self.set_login(Login::Reading, cx);
        let credentials = cx.read_credentials(CREDENTIALS_URL);
        self.login_task = Some(cx.spawn(async move |this, cx| {
            let saved = credentials.await;
            let library = cx
                .background_spawn(async { SavedLibrary::read().log_err() })
                .await
                .unwrap_or_default();
            this.update(cx, |this, cx| match saved {
                Ok(Some((client_id, refresh_token))) => match String::from_utf8(refresh_token) {
                    Ok(refresh_token) => {
                        this.client_id = client_id.into();
                        for (tab, list) in [
                            (Tab::Playlists, library.playlists),
                            (Tab::LikedSongs, library.liked_songs),
                        ] {
                            if let Some(list) = list {
                                let loaded_at = None;
                                this.cache.rows.insert(
                                    tab,
                                    CachedRows {
                                        list,
                                        is_complete: true,
                                        loaded_at,
                                    },
                                );
                            }
                        }
                        this.start_session(refresh_token, cx);
                    }
                    Err(_) => this.set_login(
                        Login::LoggedOut {
                            error: Some("The saved login could not be read".into()),
                        },
                        cx,
                    ),
                },
                Ok(None) => this.set_login(Login::LoggedOut { error: None }, cx),
                Err(error) => {
                    log::error!("Could not read the Spotify login from the keychain: {error:#}");
                    this.set_login(
                        Login::LoggedOut {
                            error: Some("The saved login could not be read".into()),
                        },
                        cx,
                    );
                }
            })
            .ok();
        }));
    }

    pub fn log_in(&mut self, client_id: &str, cx: &mut Context<Self>) {
        let client_id = client_id.trim().to_string();
        if client_id.is_empty() || !client_id.chars().all(|c| c.is_ascii_alphanumeric()) {
            self.set_login(
                Login::LoggedOut {
                    error: Some("Paste the Client ID of your Spotify app".into()),
                },
                cx,
            );
            return;
        }
        self.client_id = client_id.clone().into();
        self.set_login(Login::WaitingForBrowser, cx);

        let database = KeyValueStore::global(cx);
        let http_client = cx.http_client();
        self.login_task = Some(cx.spawn(async move |this, cx| {
            let result: Result<String> = async {
                database
                    .write_kvp(CLIENT_ID_KEY.to_string(), client_id.clone())
                    .await?;
                let (redirect_uri, callback) =
                    start_oauth_callback_server_with_config(OAuthCallbackServerConfig::default())?;
                let pkce = Pkce::generate();
                let url = authorize_url(&client_id, &redirect_uri, &pkce);
                cx.update(|cx| cx.open_url(&url));
                let answer = callback
                    .await
                    .context("The login took too long. Try again.")??;
                ensure!(
                    answer.state == pkce.state,
                    "The answer belongs to another login. Try again."
                );
                let refresh_token = cx
                    .background_spawn({
                        let client_id = client_id.clone();
                        async move {
                            WebApi::log_in(
                                &http_client,
                                &client_id,
                                &redirect_uri,
                                &answer.code,
                                &pkce.verifier,
                            )
                            .await
                        }
                    })
                    .await?;
                cx.update(|cx| {
                    cx.write_credentials(CREDENTIALS_URL, &client_id, refresh_token.as_bytes())
                })
                .await
                .context("The login could not be saved in the keychain")?;
                Ok(refresh_token)
            }
            .await;
            this.update(cx, |this, cx| match result {
                Ok(refresh_token) => {
                    this.start_session(refresh_token, cx);
                    cx.activate(true);
                }
                Err(error) => {
                    log::error!("Could not log in to Spotify: {error:#}");
                    this.set_login(
                        Login::LoggedOut {
                            error: Some(format!("{error:#}").into()),
                        },
                        cx,
                    );
                }
            })
            .ok();
        }));
    }

    pub fn cancel_login(&mut self, cx: &mut Context<Self>) {
        self.login_task = None;
        self.set_login(Login::LoggedOut { error: None }, cx);
    }

    pub fn log_out(&mut self, cx: &mut Context<Self>) {
        self.end_session(None, cx);
    }

    /// Logs out if `error` says that Spotify no longer accepts the login.
    pub fn handle_error(&mut self, error: &anyhow::Error, cx: &mut Context<Self>) {
        if error.is::<NeedsPremium>() {
            self.set_needs_premium(cx);
        }
        if error.is::<LoginEnded>() && matches!(self.login, Login::LoggedIn(_)) {
            self.end_session(Some(error.to_string().into()), cx);
        }
    }

    fn end_session(&mut self, error: Option<SharedString>, cx: &mut Context<Self>) {
        self.login_task = None;
        self.save_task = None;
        // The next login can be another person's.
        self.cache = Cache::default();
        let saving = self.library_task.take();
        self.library_task = Some(cx.background_spawn(async move {
            if let Some(saving) = saving {
                saving.await;
            }
            SavedLibrary::delete().log_err();
        }));
        self.set_login(Login::LoggedOut { error }, cx);
        cx.delete_credentials(CREDENTIALS_URL)
            .detach_and_log_err(cx);
    }

    fn start_session(&mut self, refresh_token: String, cx: &mut Context<Self>) {
        let (sender, mut replaced_refresh_tokens) = unbounded::<String>();
        let client_id = Arc::<str>::from(self.client_id.as_ref());
        self.save_task = Some(cx.spawn({
            let client_id = client_id.clone();
            async move |_, cx| {
                while let Some(refresh_token) = replaced_refresh_tokens.next().await {
                    cx.update(|cx| {
                        cx.write_credentials(CREDENTIALS_URL, &client_id, refresh_token.as_bytes())
                    })
                    .await
                    .log_err();
                }
            }
        }));
        let api = WebApi::new(cx.http_client(), client_id, refresh_token, sender);
        self.needs_premium = false;
        self.set_login(Login::LoggedIn(api), cx);
    }

    fn set_login(&mut self, login: Login, cx: &mut Context<Self>) {
        self.login = login;
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_only_complete_lists_are_kept() {
        let mut cache = Cache::default();
        assert!(cache.needs_rows(Tab::Playlists));

        for (tab, is_complete, loaded_at) in [
            (Tab::Playlists, true, None),
            (Tab::LikedSongs, false, None),
            (Tab::Devices, true, Some(Instant::now())),
        ] {
            let rows = CachedRows {
                list: LibraryList::default(),
                is_complete,
                loaded_at,
            };
            cache.rows.insert(tab, rows);
        }
        let saved = cache.to_save();
        assert!(
            saved.playlists.is_some(),
            "an outdated list is still useful"
        );
        assert!(saved.liked_songs.is_none(), "some songs are missing");

        assert!(cache.needs_rows(Tab::Playlists));
        assert!(
            cache.needs_rows(Tab::Devices),
            "devices change all the time"
        );
        if let Some(playlists) = cache.rows.get_mut(&Tab::Playlists) {
            playlists.loaded_at = Some(Instant::now());
        }
        assert!(!cache.needs_rows(Tab::Playlists));
    }
}
