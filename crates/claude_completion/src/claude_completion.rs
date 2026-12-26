mod login;
mod session;
mod side_chat;

use std::{ops::Range, sync::Arc, time::Duration};

use anyhow::{Context as _, Result, anyhow};
use chrono::{DateTime, Local, TimeDelta, Utc};
use collections::{BTreeMap, HashMap};
use db::kvp::KeyValueStore;
use edit_prediction_types::{
    EditPrediction, EditPredictionDelegate, EditPredictionDiscardReason, EditPredictionIconSet,
    EditPredictionRequestTrigger, interpolate_edits,
};
use futures::channel::{mpsc, oneshot};
use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, Global, SharedString, Task, TaskExt as _,
    WeakEntity,
};
use icons::IconName;
use language::{
    Anchor, Buffer, BufferSnapshot, EditPreview, ToOffset as _,
    language_settings::{ClaudeCompletionTrigger, EditPredictionProvider, all_language_settings},
};
pub use login::{AddClaudeAccountModal, is_claude_installed, sign_in};
use project::{
    DisableAiSettings, Project,
    agent_server_store::{AllAgentServersSettings, CLAUDE_AGENT_ID},
};
use serde::{Deserialize, Serialize};
pub use session::{ActivityPeriod, PlanLimit, PlanUsage, WeeklyShare};
use session::{Purpose, Reply, Request};
use settings::{Settings as _, SettingsStore};
pub use side_chat::{SideChatEvent, SideChatOptions, SideChatSession};
use ui::{Button, ButtonStyle, prelude::*};
use util::ResultExt as _;
use workspace::{
    Workspace,
    notifications::{NotificationId, simple_message_notification::MessageNotification},
};

const PROJECT_ACCOUNTS_KEY: &str = "claude_project_accounts";
const USAGE_KEY: &str = "claude_completion_usage";
const PLANS_KEY: &str = "claude_plan_usage";
const CONTEXT_BEFORE_CURSOR: usize = 3000;
const CONTEXT_AFTER_CURSOR: usize = 1000;
/// Every request stays in the session's history, which makes later requests cost more.
const REQUESTS_PER_SESSION: usize = 10;
const PAUSE_AFTER_ERROR: TimeDelta = TimeDelta::minutes(1);
const PAUSE_AFTER_LIMIT: TimeDelta = TimeDelta::minutes(15);

pub fn init(cx: &mut App) {
    let store = cx.new(ClaudeCompletionStore::new);
    cx.set_global(GlobalClaudeCompletionStore(store.clone()));

    cx.observe_global::<SettingsStore>(move |cx| {
        if all_language_settings(None, cx).edit_predictions.provider
            != EditPredictionProvider::Claude
        {
            store.update(cx, |store, _| store.sessions.clear());
        }
    })
    .detach();

    cx.observe_new(|workspace: &mut Workspace, window, cx| {
        if window.is_none() {
            return;
        }
        let project = workspace.project().clone();
        ask_for_account_after_scan(&project, cx);
        if let Some(store) = ClaudeCompletionStore::try_global(cx) {
            // The same project can be open more than once, and one answer is enough.
            cx.subscribe(&store, |workspace, _, event: &AccountChosen, cx| {
                if event.applies_to(workspace.project(), cx) {
                    ask_for_account(workspace, cx);
                }
            })
            .detach();
        }
        cx.subscribe(&project, |_, project, event, cx| {
            if matches!(
                event,
                project::Event::WorktreeAdded(_) | project::Event::WorktreePathsChanged { .. }
            ) {
                ask_for_account_after_scan(&project, cx);
            }
        })
        .detach();
    })
    .detach();
}

/// A git worktree is only recognized as part of its main project once it has been scanned.
fn ask_for_account_after_scan(project: &Entity<Project>, cx: &mut Context<Workspace>) {
    let scan = project.read(cx).wait_for_initial_scan(cx);
    cx.spawn(async move |workspace, cx| {
        scan.await;
        workspace.update(cx, ask_for_account)
    })
    .detach_and_log_err(cx);
}

fn ask_for_account(workspace: &mut Workspace, cx: &mut Context<Workspace>) {
    struct ChooseClaudeAccount;

    let Some(store) = ClaudeCompletionStore::try_global(cx) else {
        return;
    };
    let project = workspace.project().clone();
    let accounts = ClaudeAccount::all(cx);
    let notification_id = NotificationId::unique::<ChooseClaudeAccount>();
    if accounts.is_empty()
        || DisableAiSettings::get_global(cx).disable_ai
        || project_key(project.read(cx), cx).is_none()
        || store.read(cx).account_for_project(&project, cx).is_some()
    {
        workspace.dismiss_notification(&notification_id, cx);
        return;
    }

    workspace.show_notification(notification_id, cx, |cx| {
        cx.new(|cx| {
            MessageNotification::new_from_builder(cx, move |_, cx| {
                let notification = cx.entity();
                v_flex()
                    .gap_2()
                    .child(Label::new(
                        "Completions and new agent threads will use it. \
                        Completions stay off until you choose.",
                    ))
                    .child(
                        h_flex()
                            .gap_1()
                            .flex_wrap()
                            .children(accounts.iter().map(|account| {
                                let name = account.name.clone();
                                let label = account.label();
                                let project = project.clone();
                                let notification = notification.clone();
                                Button::new(name.clone(), label)
                                    .style(ButtonStyle::Filled)
                                    .on_click(move |_, _, cx| {
                                        choose_account(&project, name.clone(), cx);
                                        notification.update(cx, |notification, cx| {
                                            notification.dismiss(cx)
                                        });
                                    })
                            })),
                    )
                    .into_any_element()
            })
            .with_title("Which Claude account should this project use?")
            .show_suppress_button(false)
        })
    });
}

pub fn choose_account(project: &Entity<Project>, account_name: SharedString, cx: &mut App) {
    if let Some(store) = ClaudeCompletionStore::try_global(cx) {
        store.update(cx, |store, cx| {
            store.choose_account(project, account_name, cx)
        });
    }
}

/// A Claude login that one of the `agent_servers` uses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeAccount {
    /// Also the id of the agent server.
    pub name: SharedString,
    /// `None` for the login that the `claude` command uses on its own.
    config_dir: Option<String>,
}

impl ClaudeAccount {
    pub fn all(cx: &App) -> Vec<Self> {
        let mut accounts = AllAgentServersSettings::get_global(cx)
            .claude_logins()
            .map(|(name, config_dir)| Self {
                name: name.clone().into(),
                config_dir: config_dir.cloned(),
            })
            .collect::<Vec<_>>();
        accounts.sort_by(|left, right| left.name.cmp(&right.name));
        accounts
    }

    pub fn label(&self) -> SharedString {
        if self.name == CLAUDE_AGENT_ID {
            "Claude".into()
        } else {
            self.name.clone()
        }
    }
}

fn project_key(project: &Project, cx: &App) -> Option<String> {
    let key = project.project_group_key(cx);
    if key.path_list().is_empty() {
        return None;
    }
    let host = key.host().map(|host| host.display_name());
    serde_json::to_string(&(host, key.path_list().paths())).log_err()
}

struct GlobalClaudeCompletionStore(Entity<ClaudeCompletionStore>);

impl Global for GlobalClaudeCompletionStore {}

pub struct AccountChosen {
    project_key: String,
}

impl AccountChosen {
    pub fn applies_to(&self, project: &Entity<Project>, cx: &App) -> bool {
        project_key(project.read(cx), cx).as_ref() == Some(&self.project_key)
    }
}

pub struct ClaudeCompletionStore {
    project_accounts: BTreeMap<String, SharedString>,
    usage: HashMap<SharedString, AccountUsage>,
    sessions: HashMap<(Option<String>, String), Session>,
}

impl EventEmitter<AccountChosen> for ClaudeCompletionStore {}

#[derive(Clone, Default)]
struct AccountUsage {
    day: String,
    requests: u32,
    plan: Option<ReportedPlan>,
    plan_error: Option<SharedString>,
    is_signed_out: bool,
    plan_requested_at: Option<DateTime<Local>>,
    pause: Option<Pause>,
}

/// Saved, so that the last known usage can be shown until Claude reports it again.
#[derive(Clone, Serialize, Deserialize)]
struct ReportedPlan {
    usage: PlanUsage,
    reported_at: DateTime<Utc>,
}

#[derive(Clone)]
struct Pause {
    until: DateTime<Local>,
    message: SharedString,
    is_limit: bool,
}

struct Session {
    requests: mpsc::UnboundedSender<Request>,
    sent: usize,
    /// Started early, because a new session needs a few seconds before it can answer.
    replacement: Option<mpsc::UnboundedSender<Request>>,
}

pub struct UsageSummary {
    pub requests_today: u32,
    pub plan: Option<PlanUsage>,
    pub plan_reported_at: Option<DateTime<Utc>>,
    pub plan_error: Option<SharedString>,
    pub is_signed_out: bool,
    pub paused: Option<SharedString>,
}

impl ClaudeCompletionStore {
    pub fn try_global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalClaudeCompletionStore>()
            .map(|global| global.0.clone())
    }

    fn new(cx: &mut Context<Self>) -> Self {
        let database = KeyValueStore::global(cx);
        let project_accounts = database
            .read_kvp(PROJECT_ACCOUNTS_KEY)
            .log_err()
            .flatten()
            .and_then(|json| serde_json::from_str(&json).log_err())
            .unwrap_or_default();
        let mut usage: HashMap<SharedString, AccountUsage> = database
            .read_kvp(USAGE_KEY)
            .log_err()
            .flatten()
            .and_then(|json| {
                serde_json::from_str::<BTreeMap<SharedString, (String, u32)>>(&json).log_err()
            })
            .unwrap_or_default()
            .into_iter()
            .map(|(account, (day, requests))| {
                (
                    account,
                    AccountUsage {
                        day,
                        requests,
                        ..Default::default()
                    },
                )
            })
            .collect();
        let plans = database
            .read_kvp(PLANS_KEY)
            .log_err()
            .flatten()
            .and_then(|json| {
                serde_json::from_str::<BTreeMap<SharedString, ReportedPlan>>(&json).log_err()
            })
            .unwrap_or_default();
        for (account, plan) in plans {
            usage.entry(account).or_default().plan = Some(plan);
        }
        Self {
            project_accounts,
            usage,
            sessions: HashMap::default(),
        }
    }

    pub fn account_for_project(
        &self,
        project: &Entity<Project>,
        cx: &App,
    ) -> Option<ClaudeAccount> {
        let key = project_key(project.read(cx), cx)?;
        let mut accounts = ClaudeAccount::all(cx);
        if accounts.len() == 1 {
            return accounts.pop();
        }
        let name = self.project_accounts.get(&key)?;
        accounts.into_iter().find(|account| account.name == *name)
    }

    fn choose_account(
        &mut self,
        project: &Entity<Project>,
        account_name: SharedString,
        cx: &mut Context<Self>,
    ) {
        let Some(key) = project_key(project.read(cx), cx) else {
            return;
        };
        self.project_accounts.insert(key.clone(), account_name);
        if let Some(json) = serde_json::to_string(&self.project_accounts).log_err() {
            let database = KeyValueStore::global(cx);
            cx.background_spawn(async move {
                database.write_kvp(PROJECT_ACCOUNTS_KEY.into(), json).await
            })
            .detach_and_log_err(cx);
        }
        cx.emit(AccountChosen { project_key: key });
        cx.notify();
    }

    pub fn usage_summary(&self, account: &ClaudeAccount) -> UsageSummary {
        let usage = self.usage.get(&account.name).cloned().unwrap_or_default();
        let (plan, plan_reported_at) = usage
            .plan
            .map(|plan| (plan.usage, plan.reported_at))
            .unzip();
        UsageSummary {
            requests_today: if usage.day == today() {
                usage.requests
            } else {
                0
            },
            plan,
            plan_reported_at,
            plan_error: usage.plan_error,
            is_signed_out: usage.is_signed_out,
            paused: self.active_pause(&account.name).map(|pause| {
                format!(
                    "Paused until {}: {}",
                    pause.until.format("%H:%M"),
                    pause.message
                )
                .into()
            }),
        }
    }

    /// Asks Claude for the account's usage, unless that was already done within `max_age`.
    pub fn refresh_usage(
        &mut self,
        account: &ClaudeAccount,
        max_age: TimeDelta,
        cx: &mut Context<Self>,
    ) {
        let now = Local::now();
        let usage = self.usage.entry(account.name.clone()).or_default();
        if usage
            .plan_requested_at
            .is_some_and(|requested_at| now - requested_at < max_age)
        {
            return;
        }
        usage.plan_requested_at = Some(now);

        let model = all_language_settings(None, cx)
            .edit_predictions
            .claude
            .model
            .clone();
        let request = cx.background_spawn(session::fetch_usage(
            account.config_dir.clone(),
            model,
            cx.background_executor().clone(),
        ));
        let account_name = account.name.clone();
        cx.spawn(async move |this, cx| {
            let result = request.await;
            this.update(cx, |this, cx| {
                this.record_plan(account_name, result, cx);
            })
        })
        .detach_and_log_err(cx);
    }

    fn record_plan(
        &mut self,
        account_name: SharedString,
        result: Result<PlanUsage>,
        cx: &mut Context<Self>,
    ) {
        let usage = self.usage.entry(account_name).or_default();
        let had_limits = usage
            .plan
            .as_ref()
            .is_some_and(|plan| !plan.usage.limits().is_empty());
        // Claude can answer without any limits when it fails to load them itself.
        let result = result.and_then(|plan| {
            anyhow::ensure!(
                !had_limits || !plan.limits().is_empty(),
                "Claude did not report any limits"
            );
            Ok(plan)
        });
        usage.is_signed_out = result
            .as_ref()
            .is_err_and(|error| error.is::<session::SignedOut>());
        match result {
            Ok(plan) => {
                usage.plan = Some(ReportedPlan {
                    usage: plan,
                    reported_at: Utc::now(),
                });
                usage.plan_error = None;
                self.save_plans(cx);
            }
            Err(error) => {
                log::warn!("failed to load Claude usage: {error:#}");
                usage.plan_error = Some(format!("{error:#}").into());
            }
        }
        cx.notify();
    }

    fn save_plans(&self, cx: &App) {
        let plans = self
            .usage
            .iter()
            .filter_map(|(account, usage)| Some((account, usage.plan.as_ref()?)))
            .collect::<BTreeMap<_, _>>();
        if let Some(json) = serde_json::to_string(&plans).log_err() {
            let database = KeyValueStore::global(cx);
            cx.background_spawn(async move { database.write_kvp(PLANS_KEY.into(), json).await })
                .detach_and_log_err(cx);
        }
    }

    /// Asks for the usage again, because it was missing without a login.
    fn signed_in(&mut self, account: &ClaudeAccount, cx: &mut Context<Self>) {
        if let Some(usage) = self.usage.get_mut(&account.name) {
            usage.pause = None;
        }
        self.sessions
            .retain(|(config_dir, _), _| *config_dir != account.config_dir);
        self.refresh_usage(account, TimeDelta::zero(), cx);
        cx.notify();
    }

    fn active_pause(&self, account_name: &SharedString) -> Option<&Pause> {
        self.usage
            .get(account_name)?
            .pause
            .as_ref()
            .filter(|pause| pause.until > Local::now())
    }

    fn session(&mut self, account: &ClaudeAccount, model: &str, cx: &App) -> &mut Session {
        let start = || {
            let (sender, receiver) = mpsc::unbounded();
            cx.background_spawn(session::run(
                account.config_dir.clone(),
                model.to_string(),
                Purpose::Completion,
                receiver,
                cx.background_executor().clone(),
            ))
            .detach();
            sender
        };
        let session = self
            .sessions
            .entry((account.config_dir.clone(), model.to_string()))
            .or_insert_with(|| Session {
                requests: start(),
                sent: 0,
                replacement: None,
            });
        if session.requests.is_closed() || session.sent >= REQUESTS_PER_SESSION {
            session.requests = session
                .replacement
                .take()
                .filter(|replacement| !replacement.is_closed())
                .unwrap_or_else(start);
            session.sent = 0;
        } else if session.sent + 2 == REQUESTS_PER_SESSION && session.replacement.is_none() {
            session.replacement = Some(start());
        }
        session
    }

    /// Dropping the returned task cancels the request.
    fn complete(
        &mut self,
        account: ClaudeAccount,
        model: &str,
        prompt: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<String>> {
        let (reply, receiver) = oneshot::channel();
        let session = self.session(&account, model, cx);
        if session
            .requests
            .unbounded_send(Request { prompt, reply })
            .is_err()
        {
            return Task::ready(Err(anyhow!("Claude stopped unexpectedly")));
        }
        session.sent += 1;
        self.receive_reply(account, receiver, cx)
    }

    /// Dropping the returned task cancels the request.
    pub fn generate_commit_message(
        &mut self,
        project: &Entity<Project>,
        prompt: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<String>> {
        let Some(account) = self.account_for_project(project, cx) else {
            return Task::ready(Err(anyhow!("No Claude account is chosen for this project")));
        };
        if let Some(pause) = self.active_pause(&account.name)
            && pause.is_limit
        {
            return Task::ready(Err(anyhow!("{}", pause.message)));
        }
        let model = all_language_settings(None, cx)
            .edit_predictions
            .claude
            .model
            .clone();
        let (reply, receiver) = oneshot::channel();
        let (sender, requests) = mpsc::unbounded();
        if sender.unbounded_send(Request { prompt, reply }).is_err() {
            return Task::ready(Err(anyhow!("Claude stopped unexpectedly")));
        }
        // The process exits after this request, because its only sender is dropped here.
        cx.background_spawn(session::run(
            account.config_dir.clone(),
            model,
            Purpose::CommitMessage,
            requests,
            cx.background_executor().clone(),
        ))
        .detach();
        self.receive_reply(account, receiver, cx)
    }

    fn receive_reply(
        &mut self,
        account: ClaudeAccount,
        receiver: oneshot::Receiver<Reply>,
        cx: &mut Context<Self>,
    ) -> Task<Result<String>> {
        self.count_request(&account.name, cx);
        cx.spawn(async move |this, cx| {
            let reply = receiver.await.unwrap_or_else(|_| Reply {
                text: Err(anyhow!("Claude stopped unexpectedly")),
                limits: None,
            });
            this.update(cx, |this, cx| this.record_reply(&account, &reply, cx))?;
            reply.text
        })
    }

    fn count_request(&mut self, account_name: &SharedString, cx: &mut Context<Self>) {
        let usage = self.usage.entry(account_name.clone()).or_default();
        let today = today();
        if usage.day != today {
            usage.day = today;
            usage.requests = 0;
        }
        usage.requests += 1;

        let counts = self
            .usage
            .iter()
            .map(|(account, usage)| (account, (&usage.day, usage.requests)))
            .collect::<BTreeMap<_, _>>();
        if let Some(json) = serde_json::to_string(&counts).log_err() {
            let database = KeyValueStore::global(cx);
            cx.background_spawn(async move { database.write_kvp(USAGE_KEY.into(), json).await })
                .detach_and_log_err(cx);
        }
        cx.notify();
    }

    fn record_reply(&mut self, account: &ClaudeAccount, reply: &Reply, cx: &mut Context<Self>) {
        let usage = self.usage.entry(account.name.clone()).or_default();
        usage.pause = None;
        if let Err(error) = &reply.text {
            usage.pause = Some(Pause {
                until: Local::now() + PAUSE_AFTER_ERROR,
                message: format!("{error:#}").into(),
                is_limit: false,
            });
        }
        if let Some(limits) = &reply.limits {
            let message = if limits.status == "rejected" {
                Some("this account's Claude limit is reached")
            } else if limits.is_using_overage {
                Some("the included limit is used up and extra usage would be billed")
            } else {
                None
            };
            if let Some(message) = message {
                let until = limits
                    .resets_at
                    .and_then(|timestamp| DateTime::from_timestamp(timestamp, 0))
                    .map(|until| until.with_timezone(&Local))
                    .filter(|until| *until > Local::now())
                    .unwrap_or_else(|| Local::now() + PAUSE_AFTER_LIMIT);
                usage.pause = Some(Pause {
                    until,
                    message: message.into(),
                    is_limit: true,
                });
                // A session only reports limits when they change, so a new one is needed to
                // find out whether they still apply after the pause.
                self.sessions
                    .retain(|(config_dir, _), _| *config_dir != account.config_dir);
            }
        }
        cx.notify();
    }
}

fn today() -> String {
    Local::now().date_naive().to_string()
}

struct CurrentCompletion {
    snapshot: BufferSnapshot,
    edits: Arc<[(Range<Anchor>, Arc<str>)]>,
    edit_preview: EditPreview,
}

pub struct ClaudeEditPredictionDelegate {
    store: Entity<ClaudeCompletionStore>,
    project: WeakEntity<Project>,
    pending_request: Option<Task<()>>,
    current_completion: Option<CurrentCompletion>,
}

impl ClaudeEditPredictionDelegate {
    pub fn new(store: Entity<ClaudeCompletionStore>, project: &Entity<Project>) -> Self {
        Self {
            store,
            project: project.downgrade(),
            pending_request: None,
            current_completion: None,
        }
    }

    fn account(&self, cx: &App) -> Option<ClaudeAccount> {
        self.store
            .read(cx)
            .account_for_project(&self.project.upgrade()?, cx)
    }

    /// The part of the current completion that is still to be typed at the cursor.
    fn remaining_edits(
        &self,
        snapshot: &BufferSnapshot,
        cursor_position: Anchor,
    ) -> Option<Vec<(Range<Anchor>, Arc<str>)>> {
        let completion = self.current_completion.as_ref()?;
        if completion.snapshot.remote_id() != snapshot.remote_id() {
            return None;
        }
        let edits = interpolate_edits(&completion.snapshot, snapshot, &completion.edits)?;
        let (range, _) = edits.first()?;
        (range.start.to_offset(snapshot) == cursor_position.to_offset(snapshot)).then_some(edits)
    }
}

impl EditPredictionDelegate for ClaudeEditPredictionDelegate {
    fn name() -> &'static str {
        "claude"
    }

    fn display_name() -> &'static str {
        "Claude"
    }

    fn show_predictions_in_menu() -> bool {
        true
    }

    fn icons(&self, _cx: &App) -> EditPredictionIconSet {
        EditPredictionIconSet::new(IconName::AiClaude)
    }

    fn is_enabled(&self, _buffer: &Entity<Buffer>, _cursor_position: Anchor, cx: &App) -> bool {
        self.account(cx).is_some()
    }

    fn is_refreshing(&self, _cx: &App) -> bool {
        self.pending_request.is_some()
    }

    fn refresh(
        &mut self,
        buffer: Entity<Buffer>,
        cursor_position: Anchor,
        debounce_duration: Duration,
        trigger: EditPredictionRequestTrigger,
        cx: &mut Context<Self>,
    ) {
        let Some(account) = self.account(cx) else {
            return;
        };
        let settings = &all_language_settings(None, cx).edit_predictions.claude;
        let model = settings.model.clone();
        let automatic = settings.trigger == ClaudeCompletionTrigger::Automatic;

        let explicit = match trigger {
            EditPredictionRequestTrigger::Explicit => true,
            EditPredictionRequestTrigger::BufferEdit
            | EditPredictionRequestTrigger::LSPCompletionAccepted
            | EditPredictionRequestTrigger::PredictionAccepted
            | EditPredictionRequestTrigger::PredictionPartiallyAccepted => false,
            _ => {
                self.store.update(cx, |store, cx| {
                    store.session(&account, &model, cx);
                });
                return;
            }
        };

        let snapshot = buffer.read(cx).snapshot();
        if self.remaining_edits(&snapshot, cursor_position).is_some() {
            return;
        }
        self.pending_request = None;
        self.current_completion = None;
        if !explicit && !automatic {
            return;
        }
        if let Some(pause) = self.store.read(cx).active_pause(&account.name)
            && (pause.is_limit || !explicit)
        {
            return;
        }

        self.pending_request = Some(cx.spawn(async move |this, cx| {
            if !debounce_duration.is_zero() {
                cx.background_executor().timer(debounce_duration).await;
            }
            let completion =
                request_completion(&this, buffer, snapshot, cursor_position, account, model, cx)
                    .await
                    .context("Claude completion failed")
                    .log_err()
                    .flatten();
            this.update(cx, |this, cx| {
                this.current_completion = completion;
                this.pending_request = None;
                cx.notify();
            })
            .log_err();
        }));
    }

    fn accept(&mut self, _cx: &mut Context<Self>) {
        self.pending_request = None;
        self.current_completion = None;
    }

    fn discard(&mut self, _reason: EditPredictionDiscardReason, _cx: &mut Context<Self>) {
        self.pending_request = None;
        self.current_completion = None;
    }

    fn suggest(
        &mut self,
        buffer: &Entity<Buffer>,
        cursor_position: Anchor,
        cx: &mut Context<Self>,
    ) -> Option<EditPrediction> {
        let edits = self.remaining_edits(&buffer.read(cx).snapshot(), cursor_position)?;
        Some(EditPrediction::Local {
            id: None,
            edits,
            cursor_position: None,
            edit_preview: Some(self.current_completion.as_ref()?.edit_preview.clone()),
        })
    }
}

async fn request_completion(
    this: &WeakEntity<ClaudeEditPredictionDelegate>,
    buffer: Entity<Buffer>,
    snapshot: BufferSnapshot,
    cursor_position: Anchor,
    account: ClaudeAccount,
    model: String,
    cx: &mut gpui::AsyncApp,
) -> Result<Option<CurrentCompletion>> {
    let offset = cursor_position.to_offset(&snapshot);
    let mut before = snapshot
        .reversed_chars_at(offset)
        .take(CONTEXT_BEFORE_CURSOR)
        .collect::<Vec<_>>();
    before.reverse();
    let before = before.into_iter().collect::<String>();
    let after = snapshot
        .chars_at(offset)
        .take(CONTEXT_AFTER_CURSOR)
        .collect::<String>();
    let path = snapshot
        .file()
        .map(|file| file.path().as_unix_str().to_string())
        .unwrap_or_else(|| "untitled".into());
    let prompt = format!("File: {path}\n{before}<CURSOR/>{after}");

    let store = this.read_with(cx, |this, _| this.store.clone())?;
    let text = store
        .update(cx, |store, cx| store.complete(account, &model, prompt, cx))
        .await?;
    let text = clean_completion(&text, &before, &after);
    if text.trim().is_empty() {
        return Ok(None);
    }

    let edits: Arc<[(Range<Anchor>, Arc<str>)]> =
        vec![(cursor_position..cursor_position, text.into())].into();
    let edit_preview = buffer
        .read_with(cx, |buffer, cx| buffer.preview_edits(edits.clone(), cx))
        .await;
    Ok(Some(CurrentCompletion {
        snapshot,
        edits,
        edit_preview,
    }))
}

/// Removes what models add despite the instructions: code fences, and code already around the cursor.
fn clean_completion<'a>(text: &'a str, before: &str, after: &str) -> &'a str {
    let mut text = text.trim_end();
    if let Some(fenced) = text
        .trim_start()
        .strip_prefix("```")
        .and_then(|fenced| fenced.strip_suffix("```"))
    {
        text = fenced
            .split_once('\n')
            .map_or("", |(_language, code)| code)
            .trim_end();
    }

    let line_before = before.rsplit('\n').next().unwrap_or_default().trim_start();
    if line_before.trim_end().len() > 2
        && let Some(rest) = text.trim_start().strip_prefix(line_before)
    {
        text = rest;
    }

    let line_after = after.split('\n').next().unwrap_or_default().trim_end();
    let repeats_code = line_after.chars().any(char::is_alphanumeric) || !is_balanced(text);
    if !line_after.is_empty()
        && repeats_code
        && let Some(rest) = text.strip_suffix(line_after)
    {
        text = rest;
    }
    text
}

fn is_balanced(text: &str) -> bool {
    let count = |character| text.matches(character).count();
    count('(') == count(')')
        && count('[') == count(']')
        && count('{') == count('}')
        && count('"') % 2 == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt as _;
    use gpui::{TestAppContext, UpdateGlobal as _};
    use project::FakeFs;
    use serde_json::json;
    use util::path;

    #[test]
    fn test_clean_completion() {
        for (text, before, after, expected) in [
            ("a + b", "    return ", "\n", "a + b"),
            ("```rust\na + b\n```", "    return ", "\n", "a + b"),
            ("return a + b", "    return ", "\n", "a + b"),
            ("value)", "print(", ")\n", "value"),
            ("format(value)", "print(", ")\n", "format(value)"),
            ("name\"", "let x = \"", "\";", "name\""),
            ("b, c) {", "fn a(", ") {\n", "b, c"),
            ("\n    next();\n", "first();", "\n}", "\n    next();"),
        ] {
            assert_eq!(clean_completion(text, before, after), expected, "{text:?}");
        }
    }

    #[gpui::test]
    async fn test_a_single_account_needs_no_choice(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(r#"{ "default_claude_account": true }"#, cx)
                    .unwrap();
            });
        });
        let file_system = FakeFs::new(cx.executor());
        file_system
            .insert_tree(path!("/project"), json!({ "main.rs": "" }))
            .await;
        let project = Project::test(file_system, [path!("/project").as_ref()], cx).await;
        let store = cx.new(ClaudeCompletionStore::new);
        let account_for_project = |cx: &mut TestAppContext| {
            store.read_with(cx, |store, cx| store.account_for_project(&project, cx))
        };

        let account = account_for_project(cx).expect("the automatic account");
        assert_eq!(account.label(), "Claude");
        assert_eq!(account.config_dir, None);

        cx.update(|cx| set_settings("automatic", cx));
        assert_eq!(account_for_project(cx), None, "two accounts need a choice");
    }

    #[gpui::test]
    async fn test_last_reported_plan_is_kept(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            set_settings("automatic", cx);
        });
        let account = cx.update(|cx| ClaudeAccount::all(cx).remove(0));
        let plan: PlanUsage = serde_json::from_value(json!({
            "rate_limits": { "limits": [
                { "kind": "session", "percent": 5, "resets_at": "2026-12-23T20:10:00Z" },
                { "kind": "weekly_scoped", "percent": 38, "resets_at": null,
                  "scope": { "model": { "display_name": "Opus" } } }
            ]}
        }))
        .unwrap();
        let store = cx.new(ClaudeCompletionStore::new);
        store.update(cx, |store, cx| {
            store.record_plan(account.name.clone(), Ok(plan), cx)
        });
        cx.run_until_parked();

        for result in [Ok(PlanUsage::default()), Err(anyhow!("timed out"))] {
            store.update(cx, |store, cx| {
                store.record_plan(account.name.clone(), result, cx)
            });
            let summary = store.read_with(cx, |store, _| store.usage_summary(&account));
            assert_eq!(summary.plan.unwrap().session_limit().unwrap().percent, 5.);
            assert!(summary.plan_error.is_some());
            assert!(!summary.is_signed_out);
        }
        store.update(cx, |store, cx| {
            store.record_plan(account.name.clone(), Err(session::SignedOut.into()), cx)
        });
        assert!(store.read_with(cx, |store, _| store.usage_summary(&account).is_signed_out));

        let reloaded = cx.new(ClaudeCompletionStore::new);
        let summary = reloaded.read_with(cx, |store, _| store.usage_summary(&account));
        assert!(summary.plan_reported_at.is_some());
        let plan = summary.plan.unwrap();
        assert_eq!(plan.limits()[1].title(), "Current week (Opus)");
        let session = plan.session_limit().unwrap();
        let resets_at = session.resets_at.unwrap();
        assert!(!session.has_reset(resets_at - TimeDelta::minutes(1)));
        assert!(session.has_reset(resets_at));
    }

    #[gpui::test]
    async fn test_account_trigger_and_limit(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            set_settings("automatic", cx);
        });
        let file_system = FakeFs::new(cx.executor());
        file_system
            .insert_tree(path!("/project"), json!({ "main.rs": "let x = ;" }))
            .await;
        let project = Project::test(file_system, [path!("/project").as_ref()], cx).await;
        let buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer(path!("/project/main.rs"), cx)
            })
            .await
            .unwrap();
        let cursor = buffer.read_with(cx, |buffer, _| buffer.anchor_after(8));

        let store = cx.new(ClaudeCompletionStore::new);
        let (session, mut requests) = mpsc::unbounded();
        store.update(cx, |store, _| {
            store.sessions.insert(
                (Some("/work".into()), "test-model".into()),
                Session {
                    requests: session,
                    sent: 0,
                    replacement: None,
                },
            );
        });
        let delegate = cx.new(|_| ClaudeEditPredictionDelegate::new(store.clone(), &project));
        let refresh = |trigger, cx: &mut TestAppContext| {
            delegate.update(cx, |delegate, cx| {
                delegate.refresh(buffer.clone(), cursor, Duration::ZERO, trigger, cx)
            });
            cx.run_until_parked();
        };

        refresh(EditPredictionRequestTrigger::Explicit, cx);
        assert!(requests.try_recv().is_err(), "sent without an account");

        store.update(cx, |store, cx| {
            store.choose_account(&project, "Claude Work".into(), cx)
        });
        cx.run_until_parked();
        let reloaded = cx.new(ClaudeCompletionStore::new);
        let account = reloaded
            .read_with(cx, |store, cx| store.account_for_project(&project, cx))
            .unwrap();
        assert_eq!(account.config_dir.as_deref(), Some("/work"));

        refresh(EditPredictionRequestTrigger::BufferEdit, cx);
        let request = requests.next().await.unwrap();
        assert_eq!(request.prompt, "File: main.rs\nlet x = <CURSOR/>;");
        let sent = request.reply.send(Reply {
            text: Ok("1".into()),
            limits: None,
        });
        assert!(sent.is_ok());
        cx.run_until_parked();
        let suggestion = delegate.update(cx, |delegate, cx| delegate.suggest(&buffer, cursor, cx));
        assert!(matches!(
            suggestion,
            Some(EditPrediction::Local { edits, .. }) if edits[0].1.as_ref() == "1"
        ));
        delegate.update(cx, |delegate, cx| delegate.accept(cx));

        cx.update(|cx| set_settings("manual", cx));
        refresh(EditPredictionRequestTrigger::BufferEdit, cx);
        assert!(requests.try_recv().is_err(), "sent while typing in manual");
        refresh(EditPredictionRequestTrigger::Explicit, cx);
        let request = requests.next().await.unwrap();
        let sent = request.reply.send(Reply {
            text: Err(anyhow!("limit")),
            limits: Some(session::RateLimits {
                status: "rejected".into(),
                ..Default::default()
            }),
        });
        assert!(sent.is_ok());
        cx.run_until_parked();

        refresh(EditPredictionRequestTrigger::Explicit, cx);
        assert!(requests.try_recv().is_err(), "sent while over the limit");
        let summary = store.read_with(cx, |store, _| store.usage_summary(&account));
        assert_eq!(summary.requests_today, 2);
        assert!(summary.paused.unwrap().contains("limit is reached"));
    }

    #[gpui::test]
    async fn test_typing_in_an_editor_shows_and_accepts_a_completion(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            set_settings("automatic", cx);
        });
        let file_system = FakeFs::new(cx.executor());
        file_system
            .insert_tree(path!("/project"), json!({ "main.rs": "" }))
            .await;
        let project = Project::test(file_system, [path!("/project").as_ref()], cx).await;
        let buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer(path!("/project/main.rs"), cx)
            })
            .await
            .unwrap();

        let store = cx.new(ClaudeCompletionStore::new);
        let (session, mut requests) = mpsc::unbounded();
        store.update(cx, |store, cx| {
            store.choose_account(&project, "Claude Work".into(), cx);
            store.sessions.insert(
                (Some("/work".into()), "test-model".into()),
                Session {
                    requests: session,
                    sent: 0,
                    replacement: None,
                },
            );
        });

        let (editor, cx) = cx.add_window_view(|window, cx| {
            let mut editor =
                editor::Editor::for_buffer(buffer.clone(), Some(project.clone()), window, cx);
            let delegate = cx.new(|_| ClaudeEditPredictionDelegate::new(store, &project));
            editor.set_edit_prediction_provider(
                Some(delegate),
                EditPredictionRequestTrigger::EditorCreated,
                window,
                cx,
            );
            window.focus(&gpui::Focusable::focus_handle(&editor, cx), cx);
            editor
        });
        cx.run_until_parked();
        cx.simulate_input("let x = ");
        cx.executor().advance_clock(Duration::from_millis(300));
        cx.run_until_parked();

        let request = requests.next().await.unwrap();
        assert_eq!(request.prompt, "File: main.rs\nlet x = <CURSOR/>");
        assert!(requests.try_recv().is_err(), "typing sent several requests");
        let sent = request.reply.send(Reply {
            text: Ok("1;".into()),
            limits: None,
        });
        assert!(sent.is_ok());
        cx.run_until_parked();

        editor.update_in(cx, |editor, window, cx| {
            assert!(editor.has_active_edit_prediction());
            editor.accept_edit_prediction(&editor::actions::AcceptEditPrediction, window, cx);
            assert_eq!(editor.text(cx), "let x = 1;");
        });
    }

    fn set_settings(trigger: &str, cx: &mut App) {
        let settings = json!({
            "agent_servers": {
                "Claude Work": {
                    "type": "custom",
                    "command": "npx",
                    "env": { "CLAUDE_CONFIG_DIR": "/work" }
                },
                "Claude Personal": {
                    "type": "custom",
                    "command": "npx",
                    "env": { "CLAUDE_CONFIG_DIR": "/personal" }
                },
                "Other Agent": { "type": "custom", "command": "other" }
            },
            "edit_predictions": {
                "provider": "claude",
                "claude": { "model": "test-model", "trigger": trigger }
            }
        });
        SettingsStore::update_global(cx, |store, cx| {
            store.set_user_settings(&settings.to_string(), cx).unwrap();
        });
    }
}
