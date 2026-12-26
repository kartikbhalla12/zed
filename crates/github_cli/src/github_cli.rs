//! Makes the `gh` command in Kade's terminals and chats use the GitHub account of the repository it
//! runs in. Kade's own `gh` (`main.rs`) comes first in their PATH, and starts the real one.

use anyhow::{Context as _, Result};
use collections::HashMap;
use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
};

const PROGRAM_NAME: &str = if cfg!(windows) { "gh.exe" } else { "gh" };
/// Not called `gh`, because it lies next to Kade, which can be in the PATH of other programs.
const BUNDLED_NAME: &str = if cfg!(windows) {
    "kade-gh.exe"
} else {
    "kade-gh"
};

/// Holds nothing but Kade's `gh`, so that it hides no other program.
fn folder() -> PathBuf {
    paths::data_dir().join("github_cli")
}

/// Puts Kade's `gh` into its folder. Reads and writes files, so it should run in the background.
pub fn install() -> Result<()> {
    let app = std::env::current_exe()?;
    let app_folder = app.parent().context("the app has no folder")?;
    let bundled = [
        app_folder.join(BUNDLED_NAME),
        app_folder.join("tools").join(BUNDLED_NAME),
    ]
    .into_iter()
    .find(|path| path.is_file());
    match bundled {
        Some(bundled) => install_into(&folder(), &bundled),
        // Only bundles always have it.
        None => {
            log::info!("{BUNDLED_NAME} is missing, so gh does not follow the project's account");
            Ok(())
        }
    }
}

fn install_into(folder: &Path, bundled: &Path) -> Result<()> {
    std::fs::create_dir_all(folder)?;
    for entry in std::fs::read_dir(folder)? {
        let path = entry?.path();
        // Windows can only remove one once it no longer runs.
        if path.file_name() != Some(OsStr::new(PROGRAM_NAME))
            && let Err(error) = std::fs::remove_file(&path)
        {
            log::debug!("an old gh is still in use: {error}");
        }
    }
    let program = folder.join(PROGRAM_NAME);
    let content = std::fs::read(bundled)?;
    if std::fs::read(&program).is_ok_and(|current| current == content) {
        return Ok(());
    }
    let id = std::process::id();
    let new = folder.join(format!("new-{id}"));
    std::fs::copy(bundled, &new)?;
    // Windows can't replace a program that runs, but can move it away.
    if cfg!(windows) && program.exists() {
        std::fs::rename(&program, folder.join(format!("old-{id}")))?;
    }
    std::fs::rename(&new, &program).context("could not put gh into its folder")
}

/// Whether `gh` follows the repository in Kade's terminals and chats.
pub fn is_installed() -> bool {
    folder().join(PROGRAM_NAME).is_file()
}

/// The PATH without Kade's own `gh`. The user's `gh` has to run with this, because it can be a script
/// that starts the next one it finds, and both would start each other forever.
pub fn path_without(path: &OsStr, own_folder: &Path) -> Option<OsString> {
    let own_folder = own_folder.canonicalize().ok();
    let folders = std::env::split_paths(path)
        .filter(|folder| own_folder.is_none() || folder.canonicalize().ok() != own_folder);
    std::env::join_paths(folders).ok()
}

/// The `gh` that the user installed.
pub fn find_gh(path: &OsStr, own_folder: &Path) -> Option<PathBuf> {
    let path = path_without(path, own_folder)?;
    which::which_in("gh", Some(path), std::env::current_dir().ok()?).ok()
}

/// The `gh` that the user installed, in the PATH of Kade itself.
pub fn gh_program() -> Option<PathBuf> {
    find_gh(&std::env::var_os("PATH")?, &folder())
}

/// Puts Kade's `gh` first in the PATH of a program that Kade starts.
pub fn add_to_environment(environment: &mut HashMap<String, String>) {
    if is_installed() {
        add_folder(environment, &folder());
    }
}

fn add_folder(environment: &mut HashMap<String, String>, folder: &Path) {
    // Windows doesn't distinguish `PATH` from `Path`, and would only use one of them.
    let name = environment
        .keys()
        .find(|name| {
            if cfg!(windows) {
                name.eq_ignore_ascii_case("PATH")
            } else {
                *name == "PATH"
            }
        })
        .cloned()
        .unwrap_or_else(|| "PATH".into());
    let Some(path) = environment
        .get(&name)
        .map(Into::into)
        .or_else(|| std::env::var_os("PATH"))
    else {
        return;
    };
    // Without the real one, programs should see that there is no `gh`.
    if find_gh(&path, folder).is_none() {
        return;
    }
    let others = std::env::split_paths(&path).filter(|other| other != folder);
    let path = std::env::join_paths(std::iter::once(folder.to_path_buf()).chain(others));
    if let Some(path) = path.ok().and_then(|path| path.into_string().ok()) {
        environment.insert(name, path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_program(folder: &Path, content: &str) -> Result<PathBuf> {
        std::fs::create_dir_all(folder)?;
        let program = folder.join(PROGRAM_NAME);
        std::fs::write(&program, content)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))?;
        }
        Ok(program)
    }

    #[test]
    fn test_kades_gh_comes_first_and_finds_the_real_one() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let own = folder.path().join("own");
        let real = folder.path().join("real");
        write_program(&own, "own")?;
        let variable = if cfg!(windows) { "Path" } else { "PATH" };
        let real_path = real.to_str().context("path")?.to_string();

        let mut environment = HashMap::from_iter([(variable.to_string(), real_path.clone())]);
        add_folder(&mut environment, &own);
        assert_eq!(environment[variable], real_path, "there is no real gh");

        let real_program = write_program(&real, "real")?;
        add_folder(&mut environment, &own);
        let once = environment[variable].clone();
        add_folder(&mut environment, &own);
        assert_eq!(environment.len(), 1);
        assert_eq!(environment[variable], once, "only added once");
        let folders = std::env::split_paths(&once).collect::<Vec<_>>();
        assert_eq!(folders, [own.clone(), real]);
        assert_eq!(find_gh(OsStr::new(&once), &own), Some(real_program));
        assert_eq!(
            path_without(OsStr::new(&once), &own).as_deref(),
            Some(OsStr::new(&real_path))
        );
        Ok(())
    }

    #[test]
    fn test_replaces_an_older_gh() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let own = folder.path().join("own");
        let bundled = folder.path().join("bundled");
        for content in ["first", "second", "second"] {
            std::fs::write(&bundled, content)?;
            install_into(&own, &bundled)?;
            assert_eq!(std::fs::read_to_string(own.join(PROGRAM_NAME))?, content);
        }
        assert_eq!(std::fs::read_dir(&own)?.count(), 1, "nothing is left over");
        Ok(())
    }
}
