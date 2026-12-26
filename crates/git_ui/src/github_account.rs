use anyhow::{Context as _, Result, ensure};
use collections::BTreeMap;
use futures::AsyncReadExt as _;
use gpui::{
    Anchor, AnyElement, App, Context, Entity, ImageSource, Render, SharedString, Subscription,
    Task, WeakEntity, Window,
    http_client::{AsyncBody, HttpClient},
};
use project::git_store::{GitStore, GitStoreEvent};
use serde::Deserialize;
use settings::Settings as _;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use ui::{Avatar, ContextMenu, PopoverMenu, Tooltip, prelude::*};
use util::{ResultExt as _, command::new_command};
use workspace::{HideStatusItem, StatusBarSettings, StatusItemView, Workspace, item::ItemHandle};

const GITHUB_HOST: &str = "github.com";
const USERNAME_KEY: &str = "credential.https://github.com.username";
const HELPER_KEY: &str = "credential.https://github.com.helper";
const AVATAR_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// The accounts that the GitHub CLI is signed in to.
#[derive(Clone, Debug, Default, PartialEq)]
struct CliAccounts {
    active: Option<SharedString>,
    all: Vec<SharedString>,
    /// Whether `gh` is a wrapper that uses the account of the repository it runs
    /// in, instead of one account for the whole computer.
    follows_repository: bool,
}

#[derive(Clone, Debug, PartialEq)]
enum Remote {
    Https { username: Option<SharedString> },
    Ssh,
}

#[derive(Clone, Debug, PartialEq)]
struct Account {
    remote: Remote,
    /// The account chosen in the project's git config.
    configured: Option<SharedString>,
    cli: CliAccounts,
}

impl Account {
    /// The account that pushes use, when something names one.
    fn pushes_as(&self) -> Option<&SharedString> {
        match &self.remote {
            // Git prefers the name in the URL over the configured one.
            Remote::Https { username } => username.as_ref().or(self.configured.as_ref()),
            Remote::Ssh => None,
        }
    }

    fn shown(&self) -> Option<&SharedString> {
        self.pushes_as().or(self.cli.active.as_ref())
    }

    /// The account that the `gh` command uses in this repository.
    fn cli_account(&self) -> Option<&SharedString> {
        let username = match &self.remote {
            Remote::Https { username } => username.as_ref(),
            Remote::Ssh => None,
        };
        username
            .or(self.configured.as_ref())
            .filter(|_| self.cli.follows_repository)
            .or(self.cli.active.as_ref())
    }

    fn cli_differs(&self) -> bool {
        self.pushes_as()
            .zip(self.cli_account())
            .is_some_and(|(push, cli)| !push.eq_ignore_ascii_case(cli))
    }

    fn can_switch(&self) -> bool {
        matches!(self.remote, Remote::Https { username: None })
    }

    fn describe(&self) -> (String, String) {
        let cli = match self.cli_account() {
            Some(active) => format!("The gh command uses {active}"),
            None => "The gh command is not signed in".to_string(),
        };
        match (&self.remote, self.pushes_as()) {
            (_, Some(account)) => (format!("This project pushes as {account}"), cli),
            (Remote::Ssh, None) => ("This project pushes with your SSH key".to_string(), cli),
            (Remote::Https { .. }, None) => {
                ("No account is chosen for this project".to_string(), cli)
            }
        }
    }
}

/// Shows which GitHub account the active repository pushes with, and switches it.
pub struct GitHubAccountButton {
    workspace: WeakEntity<Workspace>,
    git_store: Entity<GitStore>,
    work_directory: Option<Arc<Path>>,
    account: Option<Account>,
    refresh_task: Task<()>,
    switch_task: Task<()>,
    avatar_task: Task<()>,
    _subscriptions: [Subscription; 2],
}

impl GitHubAccountButton {
    pub fn new(workspace: &Workspace, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let git_store = workspace.project().read(cx).git_store().clone();
        let subscriptions = [
            cx.subscribe(&git_store, |this, _, event, cx| match event {
                GitStoreEvent::ActiveRepositoryChanged(_)
                | GitStoreEvent::RepositoryAdded
                | GitStoreEvent::RepositoryUpdated(_, _, true) => this.refresh_if_moved(cx),
                GitStoreEvent::GlobalConfigurationUpdated => this.refresh(cx),
                _ => {}
            }),
            // Accounts are also switched in terminals, which nothing reports.
            cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    this.refresh(cx);
                }
            }),
        ];
        let mut this = Self {
            workspace: workspace.weak_handle(),
            git_store,
            work_directory: None,
            account: None,
            refresh_task: Task::ready(()),
            switch_task: Task::ready(()),
            avatar_task: Task::ready(()),
            _subscriptions: subscriptions,
        };
        this.refresh(cx);
        this
    }

    fn active_repository(&self, cx: &App) -> Option<(Arc<Path>, String)> {
        let repository = self.git_store.read(cx).active_repository()?;
        let repository = repository.read(cx);
        // Unlike `default_remote_url`, this prefers the remote that is pushed to.
        let url = repository
            .remote_origin_url
            .clone()
            .or_else(|| repository.remote_upstream_url.clone())?;
        Some((repository.work_directory_abs_path.clone(), url))
    }

    fn refresh_if_moved(&mut self, cx: &mut Context<Self>) {
        let work_directory = self.active_repository(cx).map(|(directory, _)| directory);
        if work_directory != self.work_directory {
            self.refresh(cx);
        }
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let repository = self.active_repository(cx);
        let work_directory = repository.as_ref().map(|(directory, _)| directory.clone());
        if work_directory != self.work_directory {
            self.work_directory = work_directory;
            self.account = None;
            cx.notify();
        }
        let Some((directory, url)) = repository else {
            self.refresh_task = Task::ready(());
            return;
        };
        let Some(remote) = parse_remote(&url) else {
            self.refresh_task = Task::ready(());
            self.account = None;
            return;
        };
        let account = cx.background_spawn(async move {
            Account {
                remote,
                configured: configured_username(&directory).await.log_err().flatten(),
                cli: CliAccounts {
                    follows_repository: cli_follows_repository(),
                    ..load_cli_accounts().log_err().unwrap_or_default()
                },
            }
        });
        self.refresh_task = cx.spawn(async move |this, cx| {
            let account = account.await;
            this.update(cx, |this, cx| {
                this.cache_avatars(account.cli.all.clone(), cx);
                if this.account.as_ref() != Some(&account) {
                    this.account = Some(account);
                    cx.notify();
                }
            })
            .ok();
        });
    }

    /// Keeps the photos on disk, so that the menu doesn't wait for GitHub to show them.
    fn cache_avatars(&mut self, logins: Vec<SharedString>, cx: &mut Context<Self>) {
        let http_client = cx.http_client();
        self.avatar_task = cx.background_spawn(async move {
            for login in logins {
                cache_avatar(&login, &http_client).await.log_err();
            }
        });
    }

    fn switch_to(&mut self, account: SharedString, cx: &mut Context<Self>) {
        let Some(directory) = self.work_directory.clone() else {
            return;
        };
        let switched = cx
            .background_spawn(async move { use_account_in_repository(&directory, &account).await });
        self.switch_task = cx.spawn(async move |this, cx| {
            let result = switched.await;
            this.update(cx, |this, cx| {
                if let Err(error) = result {
                    this.workspace
                        .update(cx, |workspace, cx| {
                            workspace.show_error(
                                format!("Could not switch the GitHub account: {error:#}"),
                                cx,
                            );
                        })
                        .log_err();
                }
                this.refresh(cx);
            })
            .ok();
        });
    }

    fn build_menu(
        this: &WeakEntity<Self>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Entity<ContextMenu>> {
        let account = this
            .read_with(cx, |this, _| this.account.clone())
            .ok()
            .flatten()?;
        let this = this.clone();
        Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
            menu = menu.header("GitHub Account for This Project");
            if account.cli.all.is_empty() {
                return menu.label("Run `gh auth login` to add an account");
            }
            if !account.can_switch() {
                menu = menu.label(match account.remote {
                    Remote::Ssh => "Pushes use your SSH key, not an account",
                    Remote::Https { .. } => "The remote's URL names the account",
                });
            }
            menu = menu.separator();
            for login in &account.cli.all {
                let is_current = account
                    .pushes_as()
                    .is_some_and(|current| current.eq_ignore_ascii_case(login));
                let is_cli_account = account
                    .cli_account()
                    .is_some_and(|cli| cli.eq_ignore_ascii_case(login));
                let can_switch = account.can_switch();
                let row_login = login.clone();
                let avatar = avatar_source(login);
                let login = login.clone();
                let this = this.clone();
                menu = menu.custom_entry(
                    move |_, _| {
                        render_account_row(
                            &row_login,
                            avatar.clone(),
                            is_current,
                            is_cli_account,
                            can_switch,
                        )
                    },
                    move |_, cx| {
                        if can_switch && !is_current {
                            this.update(cx, |this, cx| this.switch_to(login.clone(), cx))
                                .log_err();
                        }
                    },
                );
            }
            menu
        }))
    }
}

fn render_account_row(
    login: &SharedString,
    avatar: ImageSource,
    is_current: bool,
    is_cli_account: bool,
    can_switch: bool,
) -> AnyElement {
    let description = match (is_current, is_cli_account) {
        (true, true) => "Used by this project and the gh command",
        (true, false) => "Used by this project",
        (false, true) => "Used by the gh command",
        (false, false) if can_switch => "Switch to this account",
        (false, false) => "Signed in",
    };
    h_flex()
        .w_full()
        .min_w(rems(16.))
        .py_1()
        .gap_2()
        .child(Avatar::new(avatar).size(rems(1.75)))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(Label::new(login.clone()).truncate())
                .child(
                    Label::new(description)
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                ),
        )
        .when(is_current, |this| {
            this.child(
                Icon::new(IconName::Check)
                    .size(IconSize::Small)
                    .color(Color::Accent),
            )
        })
        .into_any_element()
}

/// GitHub redirects this to the account's photo. Shown at 28 pixels, so 64 stays
/// sharp on a retina display.
fn avatar_url(login: &str) -> SharedString {
    format!("https://{GITHUB_HOST}/{login}.png?size=64").into()
}

/// `None` for names that GitHub doesn't allow, which could point outside of the folder.
fn avatar_path(login: &str) -> Option<PathBuf> {
    let is_valid = !login.is_empty()
        && login
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'));
    is_valid.then(|| {
        paths::data_dir()
            .join("github_avatars")
            .join(login.to_ascii_lowercase())
    })
}

pub fn avatar_source(login: &str) -> ImageSource {
    match avatar_path(login).filter(|path| path.exists()) {
        Some(path) => path.into(),
        None => avatar_url(login).into(),
    }
}

async fn cache_avatar(login: &str, http_client: &Arc<dyn HttpClient>) -> Result<()> {
    let Some(path) = avatar_path(login) else {
        return Ok(());
    };
    let is_fresh = std::fs::metadata(&path)
        .and_then(|metadata| metadata.modified())
        .is_ok_and(|modified| modified.elapsed().is_ok_and(|age| age < AVATAR_MAX_AGE));
    if is_fresh {
        return Ok(());
    }

    let mut response = http_client
        .get(&avatar_url(login), AsyncBody::default(), true)
        .await?;
    ensure!(
        response.status().is_success(),
        "GitHub returned {} for the photo of {login}",
        response.status()
    );
    let mut photo = Vec::new();
    response.body_mut().read_to_end(&mut photo).await?;
    ensure!(!photo.is_empty(), "GitHub returned no photo for {login}");

    let folder = path.parent().context("the photo has no folder")?;
    std::fs::create_dir_all(folder)?;
    // Renamed into place, so that another window never reads half a photo.
    let partial = folder.join(format!("{login}.{:x}.partial", rand::random::<u64>()));
    std::fs::write(&partial, photo)?;
    std::fs::rename(&partial, &path)?;
    Ok(())
}

impl Render for GitHubAccountButton {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !StatusBarSettings::get_global(cx).github_account_button {
            return div().hidden();
        }
        let Some((account, login)) = self
            .account
            .as_ref()
            .and_then(|account| Some((account, account.shown()?.clone())))
        else {
            return div().hidden();
        };
        let (title, meta) = account.describe();
        let icon_color = if account.cli_differs() {
            Color::Warning
        } else {
            Color::Muted
        };
        let this = cx.weak_entity();
        div().child(
            PopoverMenu::new("github-account-menu")
                .anchor(Anchor::BottomLeft)
                .menu(move |window, cx| Self::build_menu(&this, window, cx))
                .trigger_with_tooltip(
                    Button::new("github-account", login)
                        .label_size(LabelSize::Small)
                        .start_icon(
                            Icon::new(IconName::Github)
                                .size(IconSize::Small)
                                .color(icon_color),
                        ),
                    move |_, cx| Tooltip::with_meta(title.clone(), None, meta.clone(), cx),
                ),
        )
    }
}

impl StatusItemView for GitHubAccountButton {
    fn set_active_pane_item(
        &mut self,
        _: Option<&dyn ItemHandle>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
    }

    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
        Some(HideStatusItem::new(|settings| {
            settings
                .status_bar
                .get_or_insert_default()
                .github_account_button = Some(false);
        }))
    }
}

/// `None` when the remote is not on GitHub.
fn parse_remote(url: &str) -> Option<Remote> {
    if let Ok(url) = url::Url::parse(url) {
        if !url.host_str()?.eq_ignore_ascii_case(GITHUB_HOST) {
            return None;
        }
        return match url.scheme() {
            "https" => Some(Remote::Https {
                username: (!url.username().is_empty()).then(|| url.username().to_string().into()),
            }),
            "ssh" => Some(Remote::Ssh),
            _ => None,
        };
    }
    // The short form, such as `git@github.com:owner/repository`.
    let (host, _) = url.split_once(':')?;
    let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
    host.eq_ignore_ascii_case(GITHUB_HOST)
        .then_some(Remote::Ssh)
}

async fn configured_username(directory: &Path) -> Result<Option<SharedString>> {
    let output = new_command("git")
        .current_dir(directory)
        .args(["config", "--get-urlmatch", "credential.username"])
        .arg(format!("https://{GITHUB_HOST}"))
        .output()
        .await
        .context("failed to run git")?;
    // Git exits with 1 when the setting is missing.
    if !output.status.success() {
        return Ok(None);
    }
    let username = String::from_utf8(output.stdout)?.trim().to_string();
    Ok((!username.is_empty()).then(|| username.into()))
}

/// Reads the CLI's own file, because `gh auth status` asks GitHub about every
/// account each time.
fn load_cli_accounts() -> Result<CliAccounts> {
    let directory = std::env::var_os("GH_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("XDG_CONFIG_HOME").map(|path| PathBuf::from(path).join("gh")))
        .or_else(|| {
            if cfg!(windows) {
                std::env::var_os("AppData").map(|path| PathBuf::from(path).join("GitHub CLI"))
            } else {
                None
            }
        })
        .unwrap_or_else(|| paths::home_dir().join(".config").join("gh"));
    match std::fs::read_to_string(directory.join("hosts.yml")) {
        Ok(contents) => parse_cli_accounts(&contents),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(CliAccounts::default()),
        Err(error) => Err(error).context("failed to read the GitHub CLI's accounts"),
    }
}

/// Kade's own `gh` does, and so can a wrapper script, which is recognized by the setting it reads
/// the account from.
fn cli_follows_repository() -> bool {
    if github_cli::is_installed() {
        return true;
    }
    const MAX_SCRIPT_SIZE: u64 = 64 * 1024;
    which::which("gh").is_ok_and(|path| {
        std::fs::metadata(&path).is_ok_and(|metadata| metadata.len() <= MAX_SCRIPT_SIZE)
            && std::fs::read_to_string(&path)
                .is_ok_and(|script| script.starts_with("#!") && script.contains(USERNAME_KEY))
    })
}

fn parse_cli_accounts(contents: &str) -> Result<CliAccounts> {
    #[derive(Deserialize)]
    struct Host {
        user: Option<String>,
        #[serde(default)]
        users: Option<BTreeMap<String, serde::de::IgnoredAny>>,
    }

    // The error is left out because it could quote a token from the file.
    let mut hosts: BTreeMap<String, Host> = serde_yaml_ng::from_str(contents)
        .ok()
        .context("failed to parse the GitHub CLI's accounts")?;
    let Some(host) = hosts.remove(GITHUB_HOST) else {
        return Ok(CliAccounts::default());
    };
    let active = host.user.filter(|user| !user.is_empty());
    let mut all: Vec<SharedString> = host
        .users
        .unwrap_or_default()
        .into_keys()
        .map(SharedString::from)
        .collect();
    // Older versions of the CLI only knew one account.
    if let Some(active) = &active
        && !all.iter().any(|login| login.as_ref() == active)
    {
        all.push(active.clone().into());
    }
    Ok(CliAccounts {
        active: active.map(Into::into),
        all,
        follows_repository: false,
    })
}

pub fn gh_program() -> Result<PathBuf> {
    // Not Kade's own one, which would end up in the settings of git.
    github_cli::gh_program()
        .or_else(|| {
            // Apps that are not started from a terminal don't get its PATH.
            ["/opt/homebrew/bin/gh", "/usr/local/bin/gh"]
                .into_iter()
                .map(PathBuf::from)
                .find(|path| path.exists())
        })
        .context(
            "The GitHub CLI, `gh`, is not installed. Install it from https://cli.github.com, \
             then run `gh auth login`",
        )
}

/// The token of the account that the repository pushes with, or else of the one
/// that `gh` uses.
pub async fn github_token(directory: &Path, remote_url: &str) -> Result<Arc<str>> {
    let remote = parse_remote(remote_url).context("The repository is not on github.com")?;
    let program = gh_program()?;
    let account = Account {
        remote,
        configured: configured_username(directory).await?,
        cli: CliAccounts {
            follows_repository: cli_follows_repository(),
            ..load_cli_accounts()?
        },
    };
    let login = account.pushes_as().or_else(|| account.cli_account());

    let mut command = new_command(&program);
    command
        .current_dir(directory)
        .args(["auth", "token", "--hostname", GITHUB_HOST]);
    if let Some(login) = login {
        command.args(["--user", login.as_ref()]);
    }
    let output = command
        .output()
        .await
        .context("Could not run the GitHub CLI, `gh`")?;
    let token = String::from_utf8(output.stdout)
        .ok()
        .context("The GitHub CLI returned an unreadable token")?;
    let token = token.trim();
    if !output.status.success() || token.is_empty() {
        match login {
            Some(login) => anyhow::bail!(
                "The GitHub CLI is not signed in as {login}. Run `gh auth login` in a terminal"
            ),
            None => {
                anyhow::bail!("The GitHub CLI is not signed in. Run `gh auth login` in a terminal")
            }
        }
    }
    Ok(token.into())
}

/// Makes git use the account in this repository only. The token stays with the
/// GitHub CLI, which is asked for it on every push.
async fn use_account_in_repository(directory: &Path, account: &str) -> Result<()> {
    let program = gh_program()?;
    let helper = credential_helper(&program, account)?;

    let token = new_command(&program)
        .args([
            "auth",
            "token",
            "--hostname",
            GITHUB_HOST,
            "--user",
            account,
        ])
        .output()
        .await
        .context("failed to run gh")?;
    anyhow::ensure!(
        token.status.success(),
        "gh has no login for {account}. Run `gh auth login`"
    );

    // An empty helper drops the ones configured elsewhere, which could answer
    // with another account or save a copy of the token.
    for args in [
        ["--replace-all", HELPER_KEY, ""],
        ["--add", HELPER_KEY, &helper],
        ["--replace-all", USERNAME_KEY, account],
    ] {
        let output = new_command("git")
            .current_dir(directory)
            .args(["config", "--local"])
            .args(args)
            .output()
            .await
            .context("failed to run git")?;
        anyhow::ensure!(
            output.status.success(),
            "git config failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

fn credential_helper(program: &Path, account: &str) -> Result<String> {
    // The account becomes part of a shell command.
    anyhow::ensure!(
        !account.is_empty()
            && account
                .chars()
                .all(|char| char.is_ascii_alphanumeric() || matches!(char, '-' | '_')),
        "{account:?} is not a GitHub account name"
    );
    let program = program
        .to_str()
        .context("the path of gh is not valid text")?
        .replace('\\', "/")
        .replace('\'', r"'\''");
    Ok(format!(
        "!f() {{ test \"$1\" = get && \
         token=$('{program}' auth token --hostname {GITHUB_HOST} --user {account}) && \
         printf 'username=%s\\npassword=%s\\n' {account} \"$token\"; }}; f"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(url: &str, configured: Option<&'static str>) -> Account {
        Account {
            remote: parse_remote(url).expect("remote should be on GitHub"),
            configured: configured.map(Into::into),
            cli: CliAccounts {
                active: Some("work".into()),
                all: vec!["personal".into(), "work".into()],
                follows_repository: false,
            },
        }
    }

    #[test]
    fn test_avatar_path_stays_in_its_folder() {
        let path = avatar_path("Some-User_1").expect("valid login");
        assert!(path.ends_with("github_avatars/some-user_1"));
        for login in ["", "..", "../settings", "a/b", "a.b"] {
            assert_eq!(avatar_path(login), None);
        }
    }

    #[test]
    fn test_shows_the_account_that_pushes() {
        let configured = account("https://github.com/owner/repo", Some("personal"));
        assert_eq!(
            configured.shown().map(|name| name.as_ref()),
            Some("personal")
        );
        assert!(configured.cli_differs());
        assert!(configured.can_switch());

        let unset = account("https://github.com/owner/repo", None);
        assert_eq!(unset.shown().map(|name| name.as_ref()), Some("work"));
        assert!(!unset.cli_differs());

        let in_url = account("https://other@github.com/owner/repo", Some("personal"));
        assert_eq!(in_url.shown().map(|name| name.as_ref()), Some("other"));
        assert!(!in_url.can_switch());

        for url in [
            "git@github.com:owner/repo.git",
            "ssh://git@github.com/owner/repo",
        ] {
            let ssh = account(url, Some("personal"));
            assert_eq!(ssh.pushes_as(), None);
            assert_eq!(ssh.shown().map(|name| name.as_ref()), Some("work"));
            assert!(!ssh.can_switch());
        }

        assert_eq!(parse_remote("https://gitlab.com/owner/repo"), None);
        assert_eq!(parse_remote("git@gitlab.com:owner/repo"), None);
        assert_eq!(parse_remote("/local/github.com/repo"), None);
    }

    #[test]
    fn test_cli_wrapper_follows_the_repository() {
        let cli_account = |url: &str, configured: Option<&'static str>| {
            let mut account = account(url, configured);
            account.cli.follows_repository = true;
            assert!(!account.cli_differs());
            account.cli_account().map(|name| name.to_string())
        };
        let https = "https://github.com/owner/repo";
        assert_eq!(
            cli_account(https, Some("personal")).as_deref(),
            Some("personal")
        );
        assert_eq!(cli_account(https, None).as_deref(), Some("work"));
        assert_eq!(
            cli_account("https://other@github.com/owner/repo", Some("personal")).as_deref(),
            Some("other")
        );
        assert_eq!(
            cli_account("git@github.com:owner/repo", Some("personal")).as_deref(),
            Some("personal")
        );
    }

    #[test]
    fn test_reads_the_accounts_of_the_cli() {
        let accounts = parse_cli_accounts(
            "github.com:\n    git_protocol: https\n    users:\n        work:\n        \
             personal:\n            oauth_token: secret\n    user: work\n",
        )
        .expect("file should parse");
        assert_eq!(accounts.active.as_deref(), Some("work"));
        assert_eq!(accounts.all, ["personal", "work"]);

        let old = parse_cli_accounts("github.com:\n    user: work\n    oauth_token: secret\n")
            .expect("file should parse");
        assert_eq!(old.all, ["work"]);

        let error = parse_cli_accounts("github.com: [secret").expect_err("file is not valid");
        assert!(!format!("{error:?}").contains("secret"));
    }

    #[test]
    fn test_credential_helper_rejects_shell_code() {
        assert!(credential_helper(Path::new("/bin/gh"), "a$(whoami)").is_err());
        assert!(credential_helper(Path::new("/bin/gh"), "").is_err());
        let helper = credential_helper(Path::new("/it's/gh"), "my-account").expect("valid account");
        assert!(helper.contains(r"'/it'\''s/gh' auth token"), "{helper}");
    }
}
