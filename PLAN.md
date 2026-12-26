# Personal Zed fork: plan

A personal, Claude-first build of Zed. It is not meant to go back upstream, but it should stay
easy to merge from `zed-industries/zed` (remote `upstream`).

Update this file when a step finishes or a decision changes.

## Status

| Step | Status |
|---|---|
| 0. Baseline build | Done |
| 1. Strip unneeded features | Done, except the `agent` crate (deleted in step 4) |
| 2. Claude account per project, Claude completions, no Zed login | Done |
| Commit messages through Claude | Done, confirmed by the user |
| Claude usage in the status bar | Done, waiting for the user to try it |
| **3. Git editor: VS Code style plus GitLens features** | **In progress, see the slices below** |
| Darker theme (Kade Mocha Dark) and the flat layout | Done, installed by the user |
| File History section, and the GitHub account in the status bar | Done, waiting for the user to try them |
| PDFs, videos and phone photos open in a tab | Done, waiting for the user to try it |
| Inline assist with Claude | After step 3, plan it first |
| **4. Agent window rework** | Built from the approved mockup, waiting for the user to try it |
| Chat in its own window | Built, waiting for the user to try it |
| Spotify in the status bar | Built, waiting for the user to try it |
| Kade for Windows | Works in a debug build. The installer is next, see "Windows" |
| Things to take up on the Mac | Open, see "To take up on the Mac" |
| Fixes to the look | Done, waiting for the user to try them, see "Fixes to the look" |
| Claude Duet | Parked: no way to integrate it was found |

Branches build on each other: `personal/baseline` → `strip` → `claude-completion` →
`remove-zed-login` → `claude-only` → `git-editor` (current). Nothing is pushed.

## Step 3: git editor

Goal: a git experience like VS Code's source control view, plus the GitLens features the user
relies on, written in Rust inside the existing crates.

The rule: keep Zed's look, but make it work like VS Code. The user finds VS Code's staged/unstaged
flow much better than Zed's, and relies on two views: Source Control's **Graph** and GitLens's
**Commits**. They do not use a 3-way merge editor.

| Slice | Status |
|---|---|
| 1. Staging like VS Code | Done, confirmed by the user |
| 2. Graph section inside the git panel | Done, confirmed by the user |
| 3. GitLens Commits view: commits that expand to their files | Done, confirmed by the user |
| 4. Commit & Push, and Sync | Done, confirmed by the user |
| 5. File history that opens only that file, with previous and next revision | Done, confirmed by the user |
| 6. Stage only the selected lines | Done, confirmed by the user |
| 7. History of a line or selection | Done, confirmed by the user |
| 8. Commit actions: checkout, branch from here, cherry-pick, revert, reset | Done, confirmed by the user |

Slice 1: "Staged Changes" and "Changes" groups by default, hover buttons (open, discard, stage or
unstage) instead of checkboxes, and one click opens that file's diff in a reused preview tab. Rows
show a file type icon on the left and a coloured status letter (U, M, A, D, R) on the right. File
names have no status colour, and are followed by their folder, small and grey. The
old behaviour is still there through `git_panel.status_style`, `git_panel.group_by` and `git_panel.entry_primary_click_action`.
A file with nothing in the diff base, such as a new file, opens in a single pane at any width, and
split diffs no longer flash the wrong layout while the pane is being measured (`split.rs`).

Slice 2, from the user's screenshot: a collapsible, resizable section at the bottom of the panel
(`git_graph/graph_section.rs`), one line per commit with its lanes, subject, author and first branch
chip. "Auto" shows the current branch, its upstream and the branch it was created from; "All" shows everything.
Its header has go to current commit, fetch, pull, push and open full graph. A click previews the
commit's changes and a double click keeps the tab. It reuses the full graph's lane code. Not done:
keyboard navigation. The base comes from `Repository::base_branch`: what GitLens or VS Code saved in
the git config, then the reflog, then the default branch.

Jira keys in commit messages open the issue (`issue_links.rs`), using the `git.jira_url` setting.
The user's address belongs in their own settings file, never in the repo.

Slice 3, from the user's screenshot: a "Commits" section below the graph, collapsed by default
(`git_graph/commits_section.rs`). It shows the upstream's state, "Compare with <base>", then the
branch's commits, each of which expands to a tree of its changed files. A file opens its diff in that
commit. Hover buttons: open changes, compare with the working tree, copy SHA, open on the remote.
A header button switches the files between a tree and a list.
Not done: expanding the comparison in place, and renamed files (they show as deleted plus added).

Slice 4: the commit button's menu has Commit & Push and Commit & Sync, and the button that was Push or
Pull is now Sync, which pulls and then pushes. Each step runs only if the one before it worked. They
are left out while amending, because syncing would merge the old version of the commit back in. Pull
follows each repository's own merge or rebase setting.

Slice 5: opening a commit from a file's history shows only that file. A single-file commit view has
previous and next revision buttons, which reuse the tab and follow renames, and a button that shows
the whole commit. The list comes from `Repository::file_revisions`.

Slice 6: Stage, Unstage and Discard Selected Lines, in the editor's context menu and on `cmd-k
cmd-alt-s`, `cmd-k cmd-n` and `cmd-k cmd-r`, as in VS Code. The text logic is in
`buffer_diff/src/line_selection.rs`. Selecting one side of a changed line takes the other with it.

Slice 7: View History of Selected Lines, in the editor's context menu. It opens the file history view
with only the commits that changed those lines (`LogSource::Lines`, `git log -L`). Opening one shows
the file with those lines selected, and previous and next step through the lines' own history. The
line numbers are tied to the commit the history was opened at.

Slice 8: the commit context menu (`commit_actions.rs`) has Checkout, Create Branch from Here,
Cherry-Pick, Revert, and Reset (keep or discard changes). Reset asks first and says what is lost. A
cherry-pick or revert that stops without a conflict is undone. A bar above the commit box continues
or cancels a merge, rebase, cherry-pick or revert that stopped at conflicts.

Much of this exists already, so compare before building. In `crates/git_ui/src`:

- `git_panel.rs`: the panel, staging, and the commit box with its Claude button
- `project_diff.rs`, `staged_diff.rs`, `unstaged_diff.rs`, `solo_diff_view.rs`, `branch_diff.rs`,
  `multi_diff_view.rs`: diff views; `diff_view_style` already defaults to `split`
- `blame_ui.rs`, `commit_tooltip.rs`: blame; `git.inline_blame` is already on
- `git_graph.rs`, `commit_view.rs`, `commit_context_menu.rs`: commit graph and commit details
- `conflict_view.rs`, `stash_picker.rs`, `branch_picker.rs`: conflicts, stashes, branches

Build one slice at a time and let the user try it before starting the next.

## Later steps

Order agreed with the user: faster Claude start, search inside past chats, inline assist, import from Zed,
removing Zed's own agent.

- **Global search:** built, waiting for the user to try it: a Search panel on the left (`crates/search/src/search_panel.rs`)
  that lists files first and replaces in them. Zed's search tab is removed (`project_search.rs`), with
  the outline panel's list of its results. When Zed changes that file, a merge says it was deleted
  here: keep it deleted.
- **Inline assist:** see "Inline assist" below. Needs a mockup and a yes first.
- **Search inside past chats:** possible after all. The adapter can't do it, but the chats are files
  (`<account's folder>/projects/*/*.jsonl`). A simple script searched 874 chats (836 MB) in 0.9 to 3.7 s on
  one thread. The search field of the chat list would show title matches at once, and below them chats
  with a match in the text, each with the line it was found in. Only messages, not tool output. The format
  is Claude Code's own and can change.
- **Remove Zed's own agent:** see "Removing Zed's own agent" below.

### Inline assist

Select code, say what to change, and see the change in place. Upstream removed this feature before the
fork, so it is new.

- **Use:** a shortcut or the right-click menu opens a small field above the selection, or at the cursor to
  write new code. The answer appears as a diff in the file while it is written. Accept, reject, or ask for
  a change to it. Escape rejects. One undo step takes everything back.
- **Claude gets** the instruction, the selection and the file around it, with the language. No tools, so it
  can't read or change anything else. For bigger work there is "Add to Chat".
- **Connection:** a new `Purpose` in `claude_completion/src/session.rs`, with text that streams as in
  `side_chat.rs`. It uses the project's account and stops at its limit. It starts when the field opens, so
  that it is ready when the user has typed.
- **View:** `Editor::insert_blocks` for the field. Changes are applied line by line in one transaction, and
  the old text is kept to show the diff and to reject.
- **Watch out for:** edits by the user meanwhile, more than one cursor, closing the file, read-only files,
  answers wrapped in code fences, indentation.
- **Steps:** 1. mockup, 2. the connection with tests, 3. replace a selection, accept and reject, 4. new code
  at the cursor, 5. follow-up requests. The user tries it after 3.
- **Decided:** `cmd-i`, as in VS Code, so the signature help needs another shortcut. Sonnet, with a setting
  for another model.

### Removing Zed's own agent

The `agent` crate (95,000 lines) is Zed's agent, which Kade never starts on purpose. Used by `agent_ui`,
`sidebar`, `settings_ui`, `zed`, and by tests of `remote_server` and `benchmarks`.

Still in the way:

- It is the fallback when there is no Claude account (`default_agent` in `agent_panel.rs`).
- `ThreadStore` holds its old chats, which the chat list, the archive and `@` mentions of chats read.
- Settings pages: Skills, and the hidden ones for providers, tool permissions and the sandbox.
- `ZED_AGENT_ID` marks chats without another agent in the database.

Steps, each with a build, all tests and a try before the next:

1. **Without an account,** show "Set up Claude" in place of the fallback. The user sees this, so mockup first.
2. **Chats:** take its old chats out of the chat list and mentions. Zed keeps its own copy of them.
3. **Settings:** remove its pages. First check that Claude Code doesn't need the Skills page.
4. **Unplug** it from `agent_ui`, `sidebar` and `zed`: `as_native_thread`, `NativeAgentServer` and what only
   they use. Most of the work, in `thread_view.rs` and `conversation_view.rs`.
5. **Delete** the crate, and then `sandbox`, `language_models` and others if nothing else needs them.

Do step 5 right after a merge from Zed. Later merges then report changed files that were deleted here: keep
them deleted. It makes builds faster and the app smaller, and changes nothing else for the user, so it
comes after the features.

## Step 4: agent window

The model is the Claude desktop app. Kade is only a wrapper around Claude Code, reached through the
`claude-agent-acp` adapter. In `crates/agent_ui/src/conversation_view`:

- **Connection:** ACP v2 (`acp-beta` is always on), which editing and forking need. The adapter runs
  the user's own self-updating `claude` (`project/src/claude_executable.rs`), and `agent_update.rs`
  offers a new version without losing the chat.
- **Transcript** (`thread_view/`): runs of work fold into one line and show live while they run, edits
  are cards that open by themselves up to 12 lines, and messages are bubbles with Edit, Copy and Fork.
  Claude cannot replace the first message of a chat, so Edit opens that one in a new chat.
- **Context** (`context_chips.rs`): nothing is sent unless the user adds it. The selection, terminal text
  and the open file are only offered, except for stray characters and matches of the find bar. Added lines,
  files and folders are in a row above the message box and go with the next message. Files are read when it
  is sent. `@` mentions and pasted images stay in the text. Added items are lost when Kade restarts.
- **Escape** (`stop_confirmation.rs`): only a second press within 3 seconds stops the agent.
- **Sub-agents** (`subagent_strip.rs`, `subagent_side_view.rs`): a row each above the message box, and
  their work opens beside the chat from 900 pixels wide, otherwise in its place.
- **Chats** (`sidebar/src/chat_list.rs`): includes chats that Kade did not start. They are listed from
  agents that are already connected, and get a record only once opened.

## Chat window

The chats can move to a window of their own, for a second monitor (`sidebar/src/chat_window.rs`,
`agent::ToggleChatWindow`). The code window keeps the projects and files. It is the same
`AgentPanel` in both cases, taken out of its dock.

**Check this after merging Zed.** It changes how Zed keeps panels and windows together, so an update
can break it without a conflict:

- `workspace.rs`: `detach_panel` and `attach_panel`, and `window_to_use_instead_of`, which sends
  files, modals and items to the code window when the chat window asks for them. New functions that
  open something and take a `window` need the same check. `multi_workspace.rs` has it too.
- `register_action` in `workspace.rs` passes actions that the chat window doesn't handle on to the
  code window, so new actions work without a change here.
- `agent_panel.rs`: `move_to_window` makes the views again, because editors and focus belong to the
  window that they were made for. Public functions that make a view start with
  `is_hosted_elsewhere`.
- `conversation_view.rs`: `move_out` and `move_in` hand over the running thread. A view that was
  moved must not close its session when it goes, or Claude stops in the middle of its work.

## Windows

The work happens on a Windows PC, on the branch `windows` (from `dev`). The Mac keeps its own copy for
Mac builds, and both stay in sync through GitHub. The findings below come from reading the code on
2026-12-25. **Kade was never compiled for Windows**, so step 1 can find more.

### What is broken

| | Problem | Where |
| --- | --- | --- |
| Serious | Kade shares its settings and data folders with Zed, because `APP_NAME` is "Zed". On the Mac only the settings folder is separate (`~/.config/zed-fork`). Zed rejects settings that only Kade knows | `crates/paths/src/paths.rs` |
| Serious | The check for an instance that is already running uses the name of Zed's development build, so opening one can bring up the other | `app_identifier` in `crates/release_channel/src/lib.rs`, `crates/zed/src/zed/windows_only_instance.rs` |
| Serious | The installer, the `.ico` files, the version details and the app ID are Zed's. The app ID in the installer must match `app_id` in `release_channel` | `script/bundle-windows.ps1`, `crates/zed/resources/windows/`, `crates/windows_resources` |
| Serious | Chats look for `claude`, not `claude.exe`, and read the version from the target of a link, which Windows may not have. Then the older copy inside the adapter runs | `crates/project/src/claude_executable.rs` |
| Serious | Completions look in `.local/bin/claude` without `.exe` when Claude Code is not in PATH. If npm's `claude.cmd` is found, check that the long arguments get through | `claude_program` in `crates/claude_completion/src/session.rs` |
| Medium | The search panel, chat window, Jira, pull requests, attaching files and staging single lines have no shortcuts | `assets/keymaps/default-windows.json` |
| Medium | "Find in Folder" gives a path with `\`, and `literal_folder` only splits at `/`, so an ignored folder is not recognized | `crates/search/src/search_panel.rs` |
| Medium | Some of our tests use paths like `/project` without `path!` | Mostly `sidebar`, `jira` and `pull_requests` |

GitHub accounts, pull requests and Jira look prepared for Windows, but were never tried there. The chat
window has its own title bar and window buttons, which need a try too.

### Steps

1. **Compile.** `cargo check -p zed`, then fix the errors. Run the tests of the crates that changed.
2. **Make it Kade.** Its own folders, instance name, app ID, icon and installer, so that it can be
   installed next to Zed. Don't change the folders on the Mac: people have their chats there.
3. **Claude.** Find Claude Code, then try signing in, chats and completions.
4. **The rest of the list:** shortcuts, search paths and tests.
5. **Try everything by hand:** the chat window, the installer, updating over an older version, and
   Kade next to Zed. Everything that needs no code of its own has to work here: the search panel with
   replace, the chat list, diffs, images in commits, Jira, pull requests and the icons.
6. **Everything the Mac version has.** The user wants the same features on Windows, so these are part
   of the job. One at a time, in this order, each tried by the user before the next:
   1. PDFs
   2. Spotify
   3. HEIC and AVIF photos
   4. Videos, in files and in Jira issues

### What makes it Kade on Windows

Only the Dev channel changes, and nothing changes on the Mac.

- Folders are `%APPDATA%\Kade` and `%LOCALAPPDATA%\Kade`. `APP_NAME` stays "Zed", because it has to
  match the name of the binary.
- The instance name is `Kade-Editor-Dev` and the app ID is `Kade.Kade`.
- The installed program is `Kade.exe` and the command is `kade`, so that neither overwrites what an
  installed Zed registers.
- The installer has its own ID, shows no Zed terms, and leaves `zed://` links to Zed. It is not
  signed.

### Found while trying it and in a review (2026-12-25)

Fixed, but not tried by the user yet:

- "Move Back" and the usage button in the chat window: Windows drags the window by any press in the
  title bar that nothing takes. Anything new in a title bar needs
  `on_mouse_down(.., cx.stop_propagation())` around it.
- Several copies of Kade ran at once, because the Dev channel skipped the check. Release builds check
  now. Debug builds still don't, and have an instance name of their own.
- The automatic Claude account ran the copy inside the adapter instead of the user's Claude Code.
  Fixed on both systems.
- Chats started in a terminal were missing from the list, because of the `\\?\` in front of paths.
- Most features had no shortcut on Windows. They do now, see `docs/kade/shortcuts.md`.
- A second Claude account needed Node.js. It runs on the one that Kade downloads.
- The new version notice for Claude Code didn't appear for the automatic account.
- Links to files in a chat showed `/C:/...`.
- Language servers kept running after Kade was closed, which wasted memory and blocked builds.
- New installs on Windows use Kade Mocha Dark as their dark theme.
- Messages called the app Zed, on the Mac too. The name stays where it means Zed itself: its
  account, plans and hosted models, the Zed Agent, its keymap and the names of commands.

Still to do:

- **Installer:** `script/bundle-windows.ps1` needs PowerShell 7 and Inno Setup 6, and was never run.
  `script/smoke-windows-installer.ps1` still expects Zed's names, but only runs in GitHub Actions.
- **Trying by hand:** PDFs, videos, Spotify and `gh` in a real build.
- **Check the last "zed" changes.** They were committed without compiling: `kade --uninstall` is gone,
  "Install CLI" leaves `zed://` links alone, commands show as `kade:`, the settings files say Kade, and
  the log on Windows is `Kade.log`. Run the tests of `command_palette`, `which_key`, `paths` and `cli`,
  and `./script/clippy`.
- **Import from Zed,** for both systems. Mockup `31-import-from-zed.png`, approved.
  - A Zed button on the welcome page, next to VS Code and Cursor (`basics_page.rs` in
    `crates/onboarding`). It opens a list to choose from: settings, shortcuts, themes and snippets, and
    extensions.
  - Kade's own settings are backed up first. Logins are not copied, and Zed's files are only read.
  - Zed's folders on Windows are `%APPDATA%\Zed` and `%LOCALAPPDATA%\Zed`. On the Mac the data folder is
    already shared, so mostly the settings and shortcuts in `~/.config/zed` are left to import.
- **Faster Claude start,** for both systems: built, not measured or tried in the app yet.
  - The message box is there right away (`conversation_view/starting_message.rs`). A message sent before
    Claude is ready waits, shows above the box and goes out by itself. If Claude can't start, it is kept.
    Only plain text until then: no `@` mentions, and context can't be added.
  - Claude's adapter starts when a project opens (`prepare_claude` in `agent_panel.rs`). This costs memory
    in projects where nobody chats: measure it.
  - The environment loads while the adapter is checked, instead of before it.
  - Zed's own agent is still started the same way (`ensure_native_agent_connection`), for nothing. It goes
    away with "Removing Zed's own agent".
  - Before, on Windows: 3.4 s until the adapter started and 7.8 s more until it started Claude. Later
    starts took about 1 to 1.5 s. Measure again.
  - Tried and not worth it: joining the adapter's 326 files into one with `esbuild` (0.3 s at most), and
    Node's compile cache.

`auto_update_helper` and `explorer_command` still look for `Zed.exe`. That is fine: Kade never updates
itself, and its installer leaves out the Explorer menu. Change them before adding either.

Close Kade before building it if it has this repository open. Its language server keeps files in
`target` open, and the build then stops with `LNK1104`.

### `gh` follows the project's account

`gh` in Kade's terminals and Claude chats acts as the account chosen for the current repository. Kade
ships a small program, `kade-gh` (`crates/github_cli`). At start, Kade copies it as `gh` into a folder
of its own, and puts that folder first in the PATH of its terminals and chats only. On each run it
looks up the repository's account and runs the real `gh` with that account's token.

- `gh auth` and commands that only work locally pass through unchanged. So does everything if
  `GH_TOKEN` is set.
- If `gh` isn't signed in as the chosen account, it stops, because going on would act as somebody else.
- `cargo run` doesn't build it. Run `cargo build -p github_cli` once to try it in a debug build.

### Shortcuts

Kade's own shortcuts are built in on both systems, in `default-macos.json` and `default-windows.json`. On
the Mac, the ones that only match VS Code are in `macos/vscode.json`, so other keymaps don't change.

`script/limit-target-size.ps1` is the Windows version of the script that keeps `target` small.

### The features that need Windows code

The screens are shared, and only the part that talks to the system is missing. Keep it that way: put
the Windows part behind the same functions instead of copying a view. The suggestions below are not
tried yet, so test each one with a small program before building on it.

- **PDFs:** built with `Windows.Data.Pdf` (`pdf_windows.rs`).
- **Spotify, on both the Mac and Windows:** built for Windows. On the Mac
  `PLAYS_WITHOUT_APP` keeps it off, see "To take up on the Mac". The app is only needed without a
  login. With Premium, Kade plays the music itself.

  | App | Login | What Kade shows |
  |---|---|---|
  | No | None | Two choices: log in with Premium, or get the app for play, pause and skip |
  | Yes | None | The song, play, pause and skip through the app, and "Log in for more" |
  | Any | Premium | Everything through the Web API. Kade plays the music and is a device of its own |
  | Yes | Free | The controls of the app, and a note that the rest needs Premium |
  | No | Free | Says that playing in Kade needs Premium, offers the app and "Log Out" |

  - A free account can only log in with the client ID of someone who has Premium and who added it
    (five people at most). Otherwise Spotify answers every request with 403. Kade
    then shows the screen for free accounts.
  - Playing: Spotify's Web Playback SDK in a small hidden web page (WebView2 on Windows, WKWebView on
    the Mac), because the songs are copy-protected. Tested on Windows with a small program: a hidden
    page logs in, becomes a device and plays a song. The Mac still needs the same test, before its
    screens are built. If it fails there, use a browser tab.
  - Don't use unofficial players: Spotify's terms forbid reverse engineering. The SDK is not for
    commercial projects.
  - The login needs the extra permission `streaming`, so everyone has to log in once more.
  - `/me` no longer says whether the account has Premium. The SDK reports `account_error` without it.
  - Spotify doesn't say how many requests it allows. So Kade only asks what other devices play while
    the player is open or a song is playing, and stops for a while when Spotify says so.
  - The app on Windows: `GlobalSystemMediaTransportControlsSessionManager` controls it without a login
    and reports changes, which `playback_changes.rs` needs. Only use the session that belongs to
    Spotify, never the one of a browser. The Mac keeps using AppleScript.
- **HEIC and AVIF photos:** built with the Windows Imaging Component (`image_store.rs`). The photos need
  "HEIF Image Extensions" and "HEVC Video Extensions" (HEIC, can cost a little) or "AV1 Video
  Extension" (AVIF) from the Microsoft Store. Kade names them when a photo doesn't open. Not tried with
  the extensions yet.
- **Videos:** built with `Windows.Media.Playback` (`video_windows.rs`). It hands over each frame, which
  becomes an image. 1080p at 60 frames a second kept up in a test. Larger videos are made smaller.

GitHub Actions: `build_kade.yml` builds the Windows installer and the Mac DMG, and runs a few checks, for
tags that start with `build-`. "Run workflow" appears once the file is on `dev`. The files are attached
to the run, unsigned. Zed's own workflows stay in `.github/workflows` for easier merging, but are turned
off in the repository's settings. After merging from Zed, turn off new ones too.

### Setting up

- What to install: `docs/src/development/windows.md`. Skip PostgreSQL.
- Clone to a short path such as `C:\kade`, with `git config --global core.longpaths true`.
- Until step 2 is done, start Kade with a folder of its own:
  `cargo run -- --user-data-dir C:\kade-data`.
- Cargo never cleans up `target`. Watch its size: it passed 50 GB on the Mac.
- If the download of `webrtc-sys` times out, build again.

### Working with the user

- Discuss first. For anything visible, show a mockup and wait for a yes. Then build once.
- Don't start long builds until the user says so. Commit and push only when asked, with one commit per
  feature.
- Short answers in plain language. Say clearly what was not tested.
- The repository is public: no names, email addresses, tokens or other private details in it.
- `windows` will be merged into `dev`, so it has to work on both the Mac and Windows. The user
  handles the Mac side on their Mac, including the check before the merge.

## To take up on the Mac

The user does these on the Mac, before `windows` is merged into `dev`. None of this was compiled or
tried on a Mac.

Check:

- **The build,** and the tests and `./script/clippy` of the crates that changed: done, all pass.
- **PDFs and videos.** Their code moved to `pdf_mac.rs` and `video_mac.rs` in `crates/media_viewer`. It
  should work as before.
- **Spotify.** The app is still controlled as before, but `player.rs` changed around it. Switch
  devices five times in a row in the Devices tab: Kade now tries again when Spotify answers with a
  server error.
- **`gh` in a terminal: open.** Checked with zsh: a login shell reads the profile after Kade sets the PATH,
  so a profile that adds Homebrew or `~/.local/bin` in front hides Kade's `gh`. Keep the wrapper
  `~/.local/bin/gh` until this is fixed, because it does the same. Both together work. The PATH has to be set after the
  profile, for example with a `ZDOTDIR` of Kade's own. Claude's shell can have the same problem.
- **The DMG.** `script/bundle-mac` now also builds, signs and copies `kade-gh`.
- **Messages** that said Zed say Kade.
- **The `kade` command.** "Install CLI" now creates `/usr/local/bin/kade` instead of `zed`. An older `zed`
  link made by Kade stays until it is deleted by hand.
- **`kade --uninstall`** is refused, because its script removed Zed and its data. "Install CLI" no
  longer makes `zed://` links open in Kade. A Mac that already ran it can keep the old link setting.

Build:

- **Spotify without the app.** The first test worked: in a hidden WKWebView, opened with
  `loadHTMLString` and an `https` base address, Spotify's player starts, finds FairPlay and asks for the
  login. Whether a song plays needs the user's Premium login, with the test in
  `~/Desktop/Kade-spotify-test`. If it does, write the Mac part of `web_player.rs`, turn on
  `PLAYS_WITHOUT_APP`, and find out whether the app is installed (`is_app_installed`, always true there
  now). Everybody logs in once more, because playing needs another permission.
- **Side chat,** for both systems: built, waiting for the user to try it. Not tried on Windows. The view is
  `conversation_view/side_chat.rs`, the connection `claude_completion/src/side_chat.rs`.
  - It runs the user's `claude` on a copy of the chat that is never saved (`--resume --fork-session
    --no-session-persistence`), with only the tools Read, Grep and Glob, and without hooks. One process
    answers all questions, so follow-ups work. The settings still apply, because they can forbid files.
  - It knows the chat as it was at the first question. Clearing it takes a new copy.
  - Only one question at a time. Stop waits until Claude confirms, or the next question could get the old
    answer.
  - It moves along when the chats go to a window of their own.

Decided by the user, and the same as on Windows now. Not tried in the app on the Mac yet:

- The automatic Claude account runs the user's own Claude Code, with the notice about new versions.
- Other accounts run on the Node.js that Kade downloads.
- Kade's shortcuts are built in.

## Fixes to the look

For both systems. Fixed on the Mac and checked in off-screen pictures in Kade Mocha Dark and One Light,
waiting for the user to try them. Not tried on Windows.

- **A box inside the box in inputs.** Some inputs painted a background of their own. They are see-through
  now: search panel, find bar, chat search, extensions, agent registry, commit box and the MCP server
  window. New inputs must not paint one either: use `cx.theme().system().transparent`. Only the search
  box was looked at. Still to look at: the other inputs, also in Jira, pull requests and the settings.
- **Attached files in sent messages.** The chip (`mention_crease.rs`) takes its colours from the text,
  because theme colours can be the same as the bubble. A long name is shortened in the middle
  (`fit_to_editor` in `FoldPlaceholder`), and the preview of an image shows the full name. The gap below
  a long name came from the space after it, which wrapped to a line of its own.
- In One Light the message bubble has the same colour as the panel, so it can't be seen. Not fixed.

## Decisions

- Claude only. Completions and commit messages run the `claude` command with the account's login,
  never an API key. The code is in `crates/claude_completion`.
- Accounts are the `agent_servers` entries that set `CLAUDE_CONFIG_DIR` (Work and Personal). Each
  project asks which one to use.
- Completions use Sonnet, not Haiku. If that is too slow, discuss it.
- Usage numbers come from Claude Code's `get_usage` control request. It was found by testing, so a
  Claude Code update may break it.
- The editor is called **Kade**, with a K whose arms curve like git branches (source files in
  `../kade-logo`). Only the Dev channel is renamed, because the other channel names refer to the real
  Zed apps. The data folder, bundle identifier, crate names and program file keep their names, so
  existing data still loads and upstream still merges. The command to
  type is `kade` everywhere. "Zed Agent", "Zed Pro" and the Zed keymap also keep theirs.
- Removed: Zed sign-in, collaboration, Vim mode, the debugger UI, notebooks, SSH/WSL/dev container
  projects, every other completion provider, and the Cursor agent.
- `crates/media_viewer` shows PDFs and videos with the system's own decoders, so it only works on macOS
  and Windows, and only for formats that the system supports.
  HEIC and AVIF photos are converted in `project/src/image_store.rs` and use the image viewer.
- Switching the GitHub account writes only to the repository's own git config, and git then asks `gh`
  for the token.
- To stay mergeable, unplug a feature first, and delete only code that separates cleanly. The
  `remote` crates and the debugger core in `project` are kept because other code needs them.

## Working notes

- Run the fork with `./target/debug/zed`. Its settings are in `~/.config/zed-fork/`. Never put
  fork-only values in `~/.config/zed/`, which belongs to the daily Zed Preview.
- Both apps log to `~/Library/Logs/Zed/Zed.log`.
- To try a build without touching the running copy, pass `--user-data-dir <empty folder>`. That
  folder then also holds the settings, in `config/settings.json`.
- Load Rust with `. ~/.cargo/env`, and build with `CARGO_INCREMENTAL=0` because the disk is often
  nearly full (`target/` reaches 100 GB).
- The user wants the whole project folder to stay at 30 to 40 GB. Run `script/limit-target-size`
  after building. `.cargo/config.toml` also turns off incremental builds and most debug information.
- Before each commit: tests of the crates that changed, `./script/clippy`, `cargo fmt --check`.
- `extensions_ui` test `test_suggestion_returns_after_failed_install` fails on this machine. The
  cause is probably local, but that is not confirmed.
- `~/.local/bin/gh` is a wrapper that runs `gh` as the account chosen for the current repository, the
  same setting that Kade's account menu writes. Shells that do not load `~/.zshrc` may miss it, so
  check with `gh api user --jq .login` first. Never use `gh auth switch`. Push only when asked.
- Never remove the two review lines at the top of `README.md` (see `AGENTS.md`).
