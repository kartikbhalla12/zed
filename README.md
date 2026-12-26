> [!IMPORTANT]
> Remove this line to confirm you've reviewed this PR before submitting.

<p align="center">
  <img src="./docs/kade/logo.svg" width="128" alt="Kade logo">
</p>

<h1 align="center">Kade</h1>

<p align="center">A fast, Claude-first code editor for macOS and Windows, built on <a href="https://github.com/zed-industries/zed">Zed</a>.</p>

![Kade with a file open next to a Claude chat](./docs/kade/screenshot-chat.png)

Kade is a personal fork of Zed. It keeps Zed's speed, makes Git work the way it does in VS Code, and puts Claude Code at the center. It uses your existing Claude login, so there is no API key and no Zed account.

## What's different

### Claude

- **Chats:** finished work folds into one line, edits show as cards, and any message can be copied, edited or forked into a new chat.
- **Sub-agents:** each one has its own row, and its work opens beside the chat.
- **Chat list:** each project shows its newest chats, including those started in the terminal.
- **Accounts:** works with one Claude login out of the box. With several, choose one for each project. The status bar shows how much of the limit is left.
- **Completions and commit messages** come from Claude too.

![A sub-agent's work next to the main chat](./docs/kade/screenshot-subagent.png)

### Git

- Staged and unstaged changes in separate groups, down to single lines.
- A commit graph, a commits view and file history inside the Git panel.
- The history of a file or of the selected lines, one revision at a time.
- Checkout, branch, cherry-pick, revert and reset from any commit.

![The Git panel with staged changes and the commit graph](./docs/kade/screenshot-git.png)

### Everything else

- PDFs, videos and phone photos open in a tab.
- The Kade Mocha Dark theme and a flat layout.
- Telemetry, collaboration, remote projects, Vim mode, the debugger UI and notebooks are removed.

## Shortcuts

Kade can use VS Code's shortcuts, plus a few of its own for chats, projects and Git. See [all shortcuts and how to set them up](./docs/kade/shortcuts.md), or print the [one-page PDF](./docs/kade/shortcuts.pdf).

[![Kade shortcuts cheat sheet](./docs/kade/shortcuts.png)](./docs/kade/shortcuts.pdf)

## Download

Kade is free. It needs a Claude account, and a Mac with Apple Silicon or a PC with 64-bit Windows 10 or 11. Install [Claude Code](https://code.claude.com/docs) too, for completions and the usage display.

### macOS

1. Download the DMG from the [latest release](https://github.com/kartikbhalla12/kade/releases/latest), open it and drag Kade to Applications.
2. Open Kade. macOS blocks it, because it isn't signed with a paid Apple developer account.
3. Go to **System Settings → Privacy & Security**, scroll down and click **Open Anyway**.

You only do this once for each version. If macOS says that Kade is damaged, run `xattr -dr com.apple.quarantine /Applications/Kade.app` and open it again.

### Windows

1. Download the installer, `Kade-x86_64.exe`, from the [latest release](https://github.com/kartikbhalla12/kade/releases/latest) and run it.
2. Windows can show "Windows protected your PC", because the installer isn't signed with a paid certificate. Click **More info**, then **Run anyway**.

To update, run the installer of the new version. Photos from iPhones and AVIF photos need extensions from the Microsoft Store, and Kade tells you which.

### First start

Kade uses the Claude login you already have. If you aren't signed in yet, the first chat offers it.

## Build it

You can also build Kade yourself, on macOS or Windows.

1. Install [Claude Code](https://code.claude.com/docs) and sign in.
2. Install the build requirements for [macOS](./docs/src/development/macos.md) or [Windows](./docs/src/development/windows.md).
3. Run `cargo run --release`.

Kade keeps its settings separate from Zed's: in `~/.config/zed-fork` on macOS, and in `%APPDATA%\Kade` on Windows.

## Using more than one Claude account

For example, one Claude for work and one for personal projects. With a single account you can skip this.

### Add an account

1. Click the Claude icon in the status bar and choose **Add Another Claude Account…**.
2. Type a name, such as Work. It shows as "Claude Work".
3. Sign in on Claude's own page. Kade never sees your password.

Repeat this for as many accounts as you like. The login you already had stays, and is called "Claude".

### Choose an account for each project

The first time you open a project, Kade asks which account it should use. To change it later, click the Claude icon. The menu also shows how much of each account's session limit is used.

- New chats, completions and commit messages in that project use the chosen account.
- Chats you already started stay on the account they began with.
- To use another account for just one chat, pick it from the **+** menu in the chat panel.

### Set up accounts by hand

Accounts are entries in `agent_servers`, in `~/.config/zed-fork/settings.json`. This is also how you use a Claude folder you already have, or rename or remove an account:

```json
{
  "agent_servers": {
    "Claude Personal": {
      "type": "custom",
      "command": "npx",
      "args": ["-y", "@agentclientprotocol/claude-agent-acp@latest"]
    },
    "Claude Work": {
      "type": "custom",
      "command": "npx",
      "args": ["-y", "@agentclientprotocol/claude-agent-acp@latest"],
      "env": { "CLAUDE_CONFIG_DIR": "/Users/you/.claude-work" }
    }
  }
}
```

- **The name** is whatever you want to see in the menus. After renaming an account, choose it again in each project.
- **`CLAUDE_CONFIG_DIR`** is the folder that holds the account's login, settings and chat history. Give each account its own.
- **Leave it out** for the login that the `claude` command normally uses. Don't set it to `~/.claude`: Claude Code treats that as a different login on macOS and asks you to sign in again.
- **To sign in to a folder** from the terminal, run `CLAUDE_CONFIG_DIR=/Users/you/.claude-work claude auth login`.
- **Removing an entry** only takes the account out of Kade. Its folder stays on your Mac. Accounts added from the menu are in `~/Library/Application Support/Zed/claude_accounts`.

## Credits and license

Kade is built on [Zed](https://zed.dev) by Zed Industries and its contributors. It is not affiliated with or endorsed by Zed Industries or Anthropic.

Like Zed, the source code is licensed primarily under GPL-3.0-or-later, with Apache-2.0 components where marked.
