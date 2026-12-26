use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use collections::HashMap;
use fs::Fs;
use futures::FutureExt as _;
use gpui::BackgroundExecutor;
use semver::Version;

use crate::agent_server_store::AgentServerCommand;

const EXECUTABLE_VARIABLE: &str = "CLAUDE_CODE_EXECUTABLE";

/// The adapter starts the file directly, so npm's `claude.cmd` wouldn't run on Windows.
const EXECUTABLE_NAME: &str = if cfg!(windows) {
    "claude.exe"
} else {
    "claude"
};

/// The adapter hands sessions their settings over stdin, which older versions reject.
const MINIMUM_VERSION: Version = Version::new(2, 1, 327);

const NEW_VERSION_CHECK_INTERVAL: Duration = Duration::from_secs(5 * 60);

pub(crate) fn is_claude_adapter(command: &AgentServerCommand) -> bool {
    const ADAPTER_NAME: &str = "claude-agent-acp";

    command.path.to_string_lossy().contains(ADAPTER_NAME)
        || command
            .args
            .iter()
            .any(|argument| argument.contains(ADAPTER_NAME))
}

/// The adapter's npm package and the arguments after it, if `npx` runs it.
pub(crate) fn claude_adapter_package(
    command: &AgentServerCommand,
) -> Option<(String, Vec<String>)> {
    if command.path != Path::new("npx") {
        return None;
    }
    let (package, arguments) = match command.args.as_slice() {
        [flag, package, arguments @ ..] if flag == "-y" || flag == "--yes" => (package, arguments),
        [package, arguments @ ..] => (package, arguments),
        [] => return None,
    };
    package
        .starts_with("@agentclientprotocol/claude-agent-acp")
        .then(|| (package.clone(), arguments.to_vec()))
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ClaudeExecutable {
    path: PathBuf,
    version: Version,
}

impl ClaudeExecutable {
    /// Makes the adapter run the user's own Claude Code, which updates itself, instead of the
    /// copy bundled with the adapter, which gets new models late. Returns the executable that
    /// the adapter will run, if its version is known.
    pub(crate) async fn configure(
        fs: &dyn Fs,
        env: &mut HashMap<String, String>,
        home_directory: &Path,
    ) -> Option<Self> {
        if let Some(path) = env.get(EXECUTABLE_VARIABLE) {
            let path = PathBuf::from(path);
            let version = installed_version(fs, &path).await?;
            return Some(Self { path, version });
        }

        // Windows ignores the case of variable names, and usually spells this one `Path`.
        let search_path = env
            .iter()
            .find(|(name, _)| {
                *name == "PATH" || (cfg!(windows) && name.eq_ignore_ascii_case("PATH"))
            })
            .map(|(_, value)| value.as_str())
            .unwrap_or_default();
        let candidates = std::env::split_paths(search_path)
            .filter(|directory| directory.is_absolute())
            .chain([home_directory.join(".local/bin")])
            .map(|directory| directory.join(EXECUTABLE_NAME))
            .collect::<Vec<_>>();
        for path in candidates {
            // An npm or Homebrew copy earlier in PATH has no version in its path, and
            // shouldn't hide the self-updating one.
            if let Some(version) = installed_version(fs, &path).await
                && version >= MINIMUM_VERSION
            {
                // The symlink itself, so that sessions started after an update use it.
                env.insert(
                    EXECUTABLE_VARIABLE.to_owned(),
                    path.to_string_lossy().into_owned(),
                );
                return Some(Self { path, version });
            }
        }
        None
    }

    /// Reports the first version that is newer than the one the agent was started with.
    /// Ends once that is sent, or when nothing is waiting for it anymore.
    pub(crate) async fn watch_for_new_version(
        self,
        fs: Arc<dyn Fs>,
        new_version_available: watch::Sender<Option<String>>,
        executor: BackgroundExecutor,
    ) {
        watch_for_new_versions(Some(self), None, fs, new_version_available, executor).await
    }
}

/// Like [`ClaudeExecutable::watch_for_new_version`], but also passes on new versions of the
/// adapter, which the agent registry reports.
pub(crate) async fn watch_for_new_versions(
    executable: Option<ClaudeExecutable>,
    mut adapter_versions: Option<watch::Receiver<Option<String>>>,
    fs: Arc<dyn Fs>,
    mut new_version_available: watch::Sender<Option<String>>,
    executor: BackgroundExecutor,
) {
    loop {
        let adapter_changed = async {
            match &mut adapter_versions {
                Some(versions) => versions.changed().await.is_ok(),
                None => std::future::pending().await,
            }
        };
        let changed = futures::select_biased! {
            is_open = adapter_changed.boxed().fuse() => Some(is_open),
            _ = executor.timer(NEW_VERSION_CHECK_INTERVAL).fuse() => None,
        };
        if !new_version_available.has_receiver() {
            return;
        }
        let new_version = match changed {
            Some(true) => adapter_versions
                .as_mut()
                .and_then(|versions| versions.borrow().clone()),
            Some(false) => {
                adapter_versions = None;
                None
            }
            None => match &executable {
                Some(executable) => installed_version(fs.as_ref(), &executable.path)
                    .await
                    .filter(|version| *version > executable.version)
                    .map(|version| version.to_string()),
                None => None,
            },
        };
        if new_version.is_some() {
            new_version_available.send(new_version).ok();
            return;
        }
    }
}

async fn installed_version(fs: &dyn Fs, executable: &Path) -> Option<Version> {
    let target = fs.canonicalize(executable).await.ok()?;
    match version_from_path(&target) {
        Some(version) => Some(version),
        None => reported_version(executable).await,
    }
}

/// On Windows the installer copies the executable instead of linking to it, so its path doesn't
/// say which version it is.
#[cfg(windows)]
async fn reported_version(executable: &Path) -> Option<Version> {
    use util::ResultExt as _;

    let output = util::command::new_command(executable)
        .arg("--version")
        .output()
        .await
        .log_err()?;
    version_from_output(std::str::from_utf8(&output.stdout).log_err()?)
}

#[cfg(not(windows))]
async fn reported_version(_executable: &Path) -> Option<Version> {
    None
}

/// Reads what `claude --version` prints, such as `2.1.358 (Claude Code)`.
#[cfg(any(windows, test))]
fn version_from_output(output: &str) -> Option<Version> {
    Version::parse(output.split_whitespace().next()?).ok()
}

/// Claude Code's installer names each executable after its version, such as
/// `~/.local/share/claude/versions/2.1.356`.
fn version_from_path(path: &Path) -> Option<Version> {
    Version::parse(path.file_name()?.to_str()?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use fs::FakeFs;
    #[cfg(unix)]
    use gpui::TestAppContext;

    fn command(path: &str, args: &[&str]) -> AgentServerCommand {
        AgentServerCommand {
            path: path.into(),
            args: args.iter().map(|argument| argument.to_string()).collect(),
            env: None,
        }
    }

    #[test]
    fn recognizes_the_claude_adapter() {
        for command in [
            command(
                "npx",
                &["-y", "@agentclientprotocol/claude-agent-acp@latest"],
            ),
            command("/usr/local/bin/claude-agent-acp", &[]),
            command("node", &["/opt/claude-agent-acp/dist/index.js"]),
        ] {
            assert!(is_claude_adapter(&command), "{command:?}");
        }
        for command in [
            command("npx", &["-y", "@zed-industries/codex-acp"]),
            command("claude", &["--acp"]),
        ] {
            assert!(!is_claude_adapter(&command), "{command:?}");
        }
    }

    #[gpui::test]
    async fn passes_on_new_adapter_versions(cx: &mut gpui::TestAppContext) {
        let (mut adapter_tx, adapter_rx) = watch::channel(None);
        let (new_version_tx, mut new_version_rx) = watch::channel(None);
        cx.executor()
            .spawn(watch_for_new_versions(
                None,
                Some(adapter_rx),
                fs::FakeFs::new(cx.executor()),
                new_version_tx,
                cx.executor(),
            ))
            .detach();
        cx.run_until_parked();
        assert_eq!(*new_version_rx.borrow(), None);

        adapter_tx.send(Some("2.0.0".to_string())).unwrap();
        cx.run_until_parked();
        assert_eq!(*new_version_rx.borrow(), Some("2.0.0".to_string()));
    }

    #[gpui::test]
    async fn stops_watching_without_a_receiver(cx: &mut gpui::TestAppContext) {
        let (adapter_tx, adapter_rx) = watch::channel(None);
        let (new_version_tx, new_version_rx) = watch::channel(None);
        let task = cx.executor().spawn(watch_for_new_versions(
            None,
            Some(adapter_rx),
            fs::FakeFs::new(cx.executor()),
            new_version_tx,
            cx.executor(),
        ));
        drop((adapter_tx, new_version_rx));
        task.await;
    }

    #[test]
    fn finds_the_package_that_npx_runs() {
        const PACKAGE: &str = "@agentclientprotocol/claude-agent-acp@latest";
        assert_eq!(
            claude_adapter_package(&command("npx", &["-y", PACKAGE, "--debug"])),
            Some((PACKAGE.to_string(), vec!["--debug".to_string()]))
        );
        assert_eq!(
            claude_adapter_package(&command("npx", &[PACKAGE])),
            Some((PACKAGE.to_string(), Vec::new()))
        );
        for command in [
            command("npx", &["-y", "@zed-industries/codex-acp"]),
            command("npx", &["-p", "other", PACKAGE]),
            command("node", &[PACKAGE]),
            command("npx", &[]),
        ] {
            assert_eq!(claude_adapter_package(&command), None, "{command:?}");
        }
    }

    #[test]
    fn parses_and_compares_versions() {
        let version = |path: &str| version_from_path(Path::new(path));

        assert_eq!(
            version("/home/.local/share/claude/versions/2.1.356"),
            Some(Version::new(2, 1, 356))
        );
        for path in [
            "/lib/node_modules/@anthropic-ai/claude-code/bin/claude.exe",
            "/versions/2.1",
            "/versions/latest",
            "/",
        ] {
            assert_eq!(version(path), None, "{path}");
        }

        assert!(version("/versions/2.1.327") >= Some(MINIMUM_VERSION));
        assert!(version("/versions/2.1.99") < Some(MINIMUM_VERSION));
        assert!(version("/versions/2.2.0") > Some(MINIMUM_VERSION));
    }

    #[test]
    fn reads_the_version_that_claude_reports() {
        assert_eq!(
            version_from_output("2.1.358 (Claude Code)\r\n"),
            Some(Version::new(2, 1, 358))
        );
        assert_eq!(version_from_output("command not found"), None);
        assert_eq!(version_from_output(""), None);
    }

    #[cfg(unix)]
    async fn install(fs: &FakeFs, executable: &str, version: &str) {
        let target = PathBuf::from(format!("/home/versions/{version}"));
        fs.insert_file(&target, Vec::new()).await;
        fs.insert_symlink(executable, target).await;
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn configures_the_first_usable_claude(cx: &mut TestAppContext) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/",
            serde_json::json!({
                "npm": { "claude": "" },
                "old": {},
                "bin": {},
                "home": { ".local": { "bin": {} }, "versions": {} },
            }),
        )
        .await;
        install(&fs, "/old/claude", "2.1.326").await;
        install(&fs, "/home/.local/bin/claude", "2.1.327").await;

        let mut env = HashMap::from_iter([("PATH".to_owned(), "/npm:/old:/bin".to_owned())]);
        let executable = ClaudeExecutable::configure(fs.as_ref(), &mut env, Path::new("/home"))
            .await
            .expect("installed in the home directory");
        assert_eq!(executable.version, Version::new(2, 1, 327));
        assert_eq!(
            env.get(EXECUTABLE_VARIABLE).map(String::as_str),
            Some("/home/.local/bin/claude")
        );

        install(&fs, "/bin/claude", "2.1.400").await;
        env.remove(EXECUTABLE_VARIABLE);
        ClaudeExecutable::configure(fs.as_ref(), &mut env, Path::new("/home")).await;
        assert_eq!(
            env.get(EXECUTABLE_VARIABLE).map(String::as_str),
            Some("/bin/claude")
        );

        env.insert(EXECUTABLE_VARIABLE.to_owned(), "/npm/claude".to_owned());
        let executable =
            ClaudeExecutable::configure(fs.as_ref(), &mut env, Path::new("/home")).await;
        assert_eq!(executable, None);
        assert_eq!(
            env.get(EXECUTABLE_VARIABLE).map(String::as_str),
            Some("/npm/claude"),
            "the user's own choice is kept"
        );
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn reports_a_new_version_until_the_receiver_is_dropped(cx: &mut TestAppContext) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/home",
            serde_json::json!({ ".local": { "bin": {} }, "versions": {} }),
        )
        .await;
        let path = "/home/.local/bin/claude";
        install(&fs, path, "2.1.356").await;

        let watch_versions = |cx: &mut TestAppContext| {
            let (sender, receiver) = watch::channel(None);
            let task = cx.executor().spawn(
                ClaudeExecutable {
                    path: path.into(),
                    version: Version::new(2, 1, 356),
                }
                .watch_for_new_version(fs.clone(), sender, cx.executor()),
            );
            (task, receiver)
        };
        let (_task, mut receiver) = watch_versions(cx);
        let (abandoned, abandoned_receiver) = watch_versions(cx);
        drop(abandoned_receiver);

        cx.executor().advance_clock(NEW_VERSION_CHECK_INTERVAL);
        cx.run_until_parked();
        assert!(abandoned.is_ready());
        assert_eq!(*receiver.borrow(), None);

        install(&fs, path, "2.1.357").await;
        cx.executor().advance_clock(NEW_VERSION_CHECK_INTERVAL);
        cx.run_until_parked();
        assert_eq!(receiver.borrow().as_deref(), Some("2.1.357"));
    }
}
