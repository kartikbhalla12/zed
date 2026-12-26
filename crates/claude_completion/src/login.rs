use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use collections::HashMap;
use fs::Fs;
use gpui::{
    App, AppContext as _, ClickEvent, Context, DismissEvent, Entity, EventEmitter, FocusHandle,
    Focusable, Task, TaskExt as _, WeakEntity, Window,
};
use project::agent_server_store::{
    AllAgentServersSettings, CLAUDE_AGENT_ID, CLAUDE_CONFIG_DIR_VARIABLE,
};
use settings::{
    CustomAgentServerSettings, Settings as _, SettingsContent, update_settings_file_with_completion,
};
use task::{HideStrategy, SpawnInTerminal, TaskId};
use ui::{Button, ButtonStyle, TintColor, prelude::*};
use ui_input::InputField;
use workspace::{ModalView, Workspace};

use crate::{ClaudeAccount, ClaudeCompletionStore, choose_account, session};

const SETTINGS_RELOAD_TIMEOUT: Duration = Duration::from_secs(5);
const SETTINGS_RELOAD_POLL: Duration = Duration::from_millis(100);

pub fn is_claude_installed() -> bool {
    session::claude_program().is_ok()
}

/// Runs Claude Code's own login in a terminal, so that Kade never sees the credentials.
pub fn sign_in(
    account: ClaudeAccount,
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let login = run_login(&account, workspace, window, cx);
    cx.spawn(async move |workspace, cx| {
        let result = login.await;
        workspace.update(cx, |workspace, cx| match result {
            Ok(()) => {
                if let Some(store) = ClaudeCompletionStore::try_global(cx) {
                    store.update(cx, |store, cx| store.signed_in(&account, cx));
                }
            }
            Err(error) => workspace.show_error(error, cx),
        })
    })
    .detach_and_log_err(cx);
}

fn run_login(
    account: &ClaudeAccount,
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Task<Result<()>> {
    let program = match session::claude_program() {
        Ok(program) => program,
        Err(error) => return Task::ready(Err(error)),
    };
    let label = format!("Sign In to {}", account.label());
    let env = account
        .config_dir
        .iter()
        .map(|config_dir| (CLAUDE_CONFIG_DIR_VARIABLE.to_string(), config_dir.clone()))
        .collect::<HashMap<_, _>>();
    let terminal = workspace.spawn_in_terminal(
        SpawnInTerminal {
            id: TaskId(format!("claude-login-{}", account.name)),
            full_label: label.clone(),
            command_label: label.clone(),
            label,
            command: Some(program.to_string_lossy().into_owned()),
            args: ["auth", "login", "--claudeai"].map(String::from).to_vec(),
            cwd: Some(paths::home_dir().clone()),
            env,
            use_new_terminal: true,
            hide: HideStrategy::OnSuccess,
            show_summary: true,
            ..Default::default()
        },
        window,
        cx,
    );
    cx.background_spawn(async move {
        let status = terminal.await.context("The sign-in was closed")??;
        if !status.success() {
            bail!("Claude did not finish signing in");
        }
        Ok(())
    })
}

/// Agents of all kinds are listed together, so the name should tell that this one is Claude.
fn account_name(typed: &str) -> Option<String> {
    let typed = typed.split_whitespace().collect::<Vec<_>>().join(" ");
    if typed.is_empty() {
        None
    } else if typed.to_lowercase().starts_with("claude") {
        Some(typed)
    } else {
        Some(format!("Claude {typed}"))
    }
}

fn folder_name(account_name: &str) -> String {
    account_name
        .to_lowercase()
        .chars()
        .map(|character| {
            if character.is_alphanumeric() {
                character
            } else {
                '-'
            }
        })
        .collect()
}

fn add_account(settings: &mut SettingsContent, account: &ClaudeAccount, keeps_automatic: bool) {
    let agents = settings.agent_servers.get_or_insert_default();
    if keeps_automatic {
        // The automatic account is only there while no other one is configured.
        agents
            .entry(CLAUDE_AGENT_ID.to_string())
            .or_insert_with(|| CustomAgentServerSettings::Registry {
                env: Default::default(),
                default_mode: None,
                default_config_options: Default::default(),
                favorite_config_option_values: Default::default(),
            });
    }
    agents.insert(
        account.name.to_string(),
        CustomAgentServerSettings::Custom {
            path: "npx".into(),
            args: ["-y", "@agentclientprotocol/claude-agent-acp@latest"]
                .map(String::from)
                .to_vec(),
            env: account
                .config_dir
                .iter()
                .map(|config_dir| (CLAUDE_CONFIG_DIR_VARIABLE.to_string(), config_dir.clone()))
                .collect(),
            default_mode: None,
            default_config_options: Default::default(),
            favorite_config_option_values: Default::default(),
        },
    );
}

pub struct AddClaudeAccountModal {
    name: Entity<InputField>,
    workspace: WeakEntity<Workspace>,
}

impl AddClaudeAccountModal {
    pub fn toggle(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
        let handle = cx.weak_entity();
        workspace.toggle_modal(window, cx, |window, cx| Self {
            name: cx.new(|cx| InputField::new(window, cx, "Work").label("Name")),
            workspace: handle,
        });
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        match self.new_account(cx) {
            Ok(account) => {
                cx.emit(DismissEvent);
                let workspace = self.workspace.clone();
                // Signing in opens a terminal, which has to wait until this dialog is closed.
                window.defer(cx, move |window, cx| {
                    if let Some(workspace) = workspace.upgrade() {
                        workspace.update(cx, |workspace, cx| {
                            sign_in_and_add(account, workspace, window, cx);
                        });
                    }
                });
            }
            Err(error) => self.name.update(cx, |name, cx| {
                name.set_error(Some(error.to_string()), cx);
            }),
        }
    }

    fn new_account(&self, cx: &App) -> Result<ClaudeAccount> {
        let name = account_name(&self.name.read(cx).text(cx)).context("Enter a name")?;
        let folder_name = folder_name(&name);
        let is_taken = AllAgentServersSettings::get_global(cx)
            .keys()
            .any(|existing| self::folder_name(existing) == folder_name);
        if is_taken {
            bail!("There is already an account called {name}");
        }
        session::claude_program()?;
        let config_dir = paths::data_dir().join("claude_accounts").join(folder_name);
        Ok(ClaudeAccount {
            name: name.into(),
            config_dir: Some(config_dir.to_string_lossy().into_owned()),
        })
    }
}

/// The account is only added once the login works, so that cancelling leaves nothing behind.
fn sign_in_and_add(
    account: ClaudeAccount,
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let login = run_login(&account, workspace, window, cx);
    let project = workspace.project().clone();
    cx.spawn(async move |workspace, cx| {
        let result = async {
            login.await?;
            let saved = cx.update(|cx| {
                let keeps_automatic =
                    AllAgentServersSettings::get_global(cx).contains_key(CLAUDE_AGENT_ID);
                update_settings_file_with_completion(<dyn Fs>::global(cx), cx, {
                    let account = account.clone();
                    move |settings, _| add_account(settings, &account, keeps_automatic)
                })
            });
            saved.await??;

            // The new agent can only be chosen after the settings file was read again.
            let mut waited = Duration::ZERO;
            while !cx.update(|cx| ClaudeAccount::all(cx).contains(&account)) {
                if waited >= SETTINGS_RELOAD_TIMEOUT {
                    bail!("The account was saved, but the settings could not be read again");
                }
                cx.background_executor().timer(SETTINGS_RELOAD_POLL).await;
                waited += SETTINGS_RELOAD_POLL;
            }
            cx.update(|cx| choose_account(&project, account.name.clone(), cx));
            Ok(())
        }
        .await;
        if let Err(error) = result {
            workspace.update(cx, |workspace, cx| workspace.show_error(error, cx))?;
        }
        anyhow::Ok(())
    })
    .detach_and_log_err(cx);
}

impl EventEmitter<DismissEvent> for AddClaudeAccountModal {}
impl ModalView for AddClaudeAccountModal {}

impl Focusable for AddClaudeAccountModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.name.focus_handle(cx)
    }
}

impl Render for AddClaudeAccountModal {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("AddClaudeAccountModal")
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .elevation_3(cx)
            .w_96()
            .p_3()
            .gap_3()
            .child(Headline::new("Add a Claude Account").size(HeadlineSize::Small))
            .child(self.name.clone())
            .child(
                Label::new("Claude opens its own sign-in page. Kade never sees your password.")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(
                h_flex()
                    .gap_1()
                    .justify_end()
                    .child(Button::new("cancel", "Cancel").on_click(cx.listener(
                        |this, _: &ClickEvent, window, cx| this.cancel(&menu::Cancel, window, cx),
                    )))
                    .child(
                        Button::new("sign-in", "Sign In")
                            .style(ButtonStyle::Tinted(TintColor::Accent))
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.confirm(&menu::Confirm, window, cx)
                            })),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_account_and_folder_names() {
        assert_eq!(account_name("  "), None);
        assert_eq!(
            account_name(" Side  project "),
            Some("Claude Side project".into())
        );
        assert_eq!(account_name("claude work"), Some("claude work".into()));
        assert_eq!(folder_name("Claude ../Work"), "claude----work");
    }

    #[test]
    fn test_adding_an_account_keeps_the_automatic_one() {
        let account = ClaudeAccount {
            name: "Claude Work".into(),
            config_dir: Some("/work".into()),
        };
        for keeps_automatic in [true, false] {
            let mut settings = SettingsContent::default();
            add_account(&mut settings, &account, keeps_automatic);
            let agents = settings.agent_servers.expect("agents");
            assert_eq!(agents.contains_key(CLAUDE_AGENT_ID), keeps_automatic);
            let Some(CustomAgentServerSettings::Custom { env, .. }) = agents.get("Claude Work")
            else {
                panic!("the new account is missing");
            };
            assert_eq!(
                env.get(CLAUDE_CONFIG_DIR_VARIABLE).map(String::as_str),
                Some("/work")
            );
        }
    }
}
