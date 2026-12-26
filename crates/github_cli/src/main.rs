//! The `gh` of Kade's terminals and chats. It runs the real `gh` as the account that is chosen for
//! the current repository, instead of one account for the whole computer.

#![allow(
    clippy::disallowed_methods,
    reason = "this is a program of its own, which has nothing else to do while it waits"
)]

use std::{
    env,
    ffi::{OsStr, OsString},
    path::Path,
    process::{Command, ExitCode, Stdio},
};

const HOST: &str = "github.com";
const TOKEN_VARIABLES: [&str; 2] = ["GH_TOKEN", "GITHUB_TOKEN"];
/// GitHub allows no longer names, but tokens are longer.
const MAX_LOGIN_LENGTH: usize = 39;

fn main() -> ExitCode {
    let arguments = env::args_os().skip(1).collect::<Vec<_>>();
    let found = env::var_os("PATH").and_then(|path| {
        let own_folder = env::current_exe().ok()?.parent()?.to_path_buf();
        let program = github_cli::find_gh(&path, &own_folder)?;
        Some((program, github_cli::path_without(&path, &own_folder)?))
    });
    let Some((program, path)) = found else {
        eprintln!("gh is not installed. Get it from https://cli.github.com");
        return ExitCode::from(127);
    };

    let mut command = Command::new(&program);
    command.args(&arguments).env("PATH", &path);
    if needs_account(&arguments)
        && let Some(login) = repository_login()
    {
        let Some(token) = token_of(&program, &path, &login) else {
            // Going on would act as somebody else.
            eprintln!(
                "gh is not signed in as {login}, the account of this project in Kade. \
                 Run `gh auth login`, or choose another account in Kade's status bar."
            );
            return ExitCode::from(4);
        };
        command.env("GH_TOKEN", token);
    }
    run(command)
}

/// Whether the command acts on GitHub, and nothing else already decides as whom.
fn needs_account(arguments: &[OsString]) -> bool {
    let Some(first) = arguments.first().and_then(|argument| argument.to_str()) else {
        return false;
    };
    let is_local = matches!(
        first,
        "auth"
            | "help"
            | "--help"
            | "-h"
            | "version"
            | "--version"
            | "completion"
            | "config"
            | "alias"
    );
    let is_decided = TOKEN_VARIABLES
        .iter()
        .any(|name| env::var_os(name).is_some_and(|token| !token.is_empty()));
    let is_other_host =
        env::var("GH_HOST").is_ok_and(|host| !host.is_empty() && !host.eq_ignore_ascii_case(HOST));
    !is_local && !is_decided && !is_other_host
}

/// The same account as Kade's status bar shows, or `None` if none is chosen.
fn repository_login() -> Option<String> {
    let url = git(&["config", "--get", "remote.origin.url"])
        .or_else(|| git(&["config", "--get", "remote.upstream.url"]))?;
    if !is_on_github(&url) {
        return None;
    }
    let configured = || {
        git(&[
            "config",
            "--get-urlmatch",
            "credential.username",
            &format!("https://{HOST}"),
        ])
    };
    login_in_url(&url)
        .or_else(configured)
        .filter(|login| is_login(login))
}

/// The part between the scheme and the path, such as `user@github.com`.
fn authority(url: &str) -> Option<&str> {
    match url.split_once("://") {
        Some((_, rest)) => rest.split('/').next(),
        // The short form, such as `git@github.com:owner/repository`.
        None => url.split_once(':').map(|(authority, _)| authority),
    }
}

fn is_on_github(url: &str) -> bool {
    authority(url).is_some_and(|authority| {
        let host = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        let host = host.split_once(':').map_or(host, |(host, _)| host);
        host.eq_ignore_ascii_case(HOST)
    })
}

/// With SSH, the name in the address is always `git`.
fn login_in_url(url: &str) -> Option<String> {
    if !url.starts_with("https://") {
        return None;
    }
    let (user, _) = authority(url)?.rsplit_once('@')?;
    is_login(user).then(|| user.to_string())
}

fn is_login(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_LOGIN_LENGTH
        && name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
}

fn git(arguments: &[&str]) -> Option<String> {
    read_output(Command::new("git").args(arguments))
}

fn token_of(program: &Path, path: &OsStr, login: &str) -> Option<String> {
    read_output(
        Command::new(program)
            .args(["auth", "token", "--hostname", HOST, "--user", login])
            .env("PATH", path),
    )
}

fn read_output(command: &mut Command) -> Option<String> {
    let output = command
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8(output.stdout).ok()?.trim().to_string();
    (output.status.success() && !text.is_empty()).then_some(text)
}

#[cfg(unix)]
fn run(mut command: Command) -> ExitCode {
    use std::os::unix::process::CommandExt as _;

    // Only returns if it could not start.
    let error = command.exec();
    eprintln!("Could not start gh: {error}");
    ExitCode::from(126)
}

#[cfg(windows)]
fn run(mut command: Command) -> ExitCode {
    let status = command.spawn().and_then(|mut child| {
        ignore_ctrl_c();
        child.wait()
    });
    match status {
        // Windows allows larger codes than `ExitCode`.
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(error) => {
            eprintln!("Could not start gh: {error}");
            ExitCode::from(126)
        }
    }
}

/// The real `gh` decides what Ctrl+C does. Without this, the shell would go on before it has ended.
#[cfg(windows)]
fn ignore_ctrl_c() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(
            handler: Option<unsafe extern "system" fn(u32) -> i32>,
            add: i32,
        ) -> i32;
    }
    // SAFETY: Without a handler, this only makes this process ignore Ctrl+C.
    if unsafe { SetConsoleCtrlHandler(None, 1) } == 0 {
        eprintln!("Ctrl+C may not work as usual");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_reads_the_account_from_the_address() {
        for (url, is_github, login) in [
            ("https://github.com/owner/repo", true, None),
            ("https://work@github.com/owner/repo.git", true, Some("work")),
            ("https://user:secret@github.com/owner/repo", true, None),
            ("git@github.com:owner/repo.git", true, None),
            ("ssh://git@github.com:22/owner/repo", true, None),
            ("https://github.com@example.com/owner/repo", false, None),
            ("https://gitlab.com/github.com/repo", false, None),
            ("/local/repo", false, None),
        ] {
            assert_eq!(is_on_github(url), is_github, "{url}");
            if is_github {
                assert_eq!(login_in_url(url).as_deref(), login, "{url}");
            }
        }
        let token = format!("https://ghp_{}@github.com/owner/repo", "a".repeat(36));
        assert_eq!(login_in_url(&token), None, "a token is not a name");
    }

    #[test]
    fn test_leaves_local_commands_alone() {
        for arguments in [&["auth", "status"][..], &["--version"], &[]] {
            let arguments = arguments.iter().map(OsString::from).collect::<Vec<_>>();
            assert!(!needs_account(&arguments));
        }
    }
}
