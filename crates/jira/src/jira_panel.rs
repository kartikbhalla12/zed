use crate::{
    client::{Filter, IssueList, IssueQuery, IssueSummary, StatusCategory},
    issue_view::{IssueView, person_avatar},
    store::{Connection, JiraStore, StoreEvent},
};
use anyhow::{Context as _, Result};
use collections::HashSet;
use db::kvp::KeyValueStore;
use editor::{Editor, EditorEvent};
use gpui::{
    Action, Anchor, AnyElement, App, AsyncWindowContext, ClipboardItem, Context, DismissEvent,
    Entity, EventEmitter, FocusHandle, Focusable, FontWeight, ListAlignment, ListState,
    MouseButton, MouseDownEvent, Pixels, Point, Render, SharedString, Subscription, Task,
    WeakEntity, Window, anchored, deferred, list, px,
};
use menu::{Cancel, Confirm, SelectFirst, SelectLast, SelectNext, SelectPrevious};
use project::project_settings::ProjectSettings;
use serde::{Deserialize, Serialize};
use settings::Settings as _;
use ui::{
    ButtonLink, CommonAnimationExt as _, ContextMenu, PopoverMenu, TintColor, Tooltip,
    WithScrollbar as _, prelude::*,
};
use ui_input::InputField;
use util::ResultExt as _;
use workspace::{
    Panel, Workspace,
    dock::{DockPosition, PanelEvent},
};
use zed_actions::jira::{OpenIssue, ToggleFocus};

const PANEL_KEY: &str = "JiraPanel";
const TOKENS_URL: &str = "https://id.atlassian.com/manage-profile/security/api-tokens";

const CATEGORIES: [StatusCategory; 3] = [
    StatusCategory::InProgress,
    StatusCategory::ToDo,
    StatusCategory::Done,
];

fn category_title(category: StatusCategory) -> &'static str {
    match category {
        StatusCategory::InProgress => "In Progress",
        StatusCategory::ToDo => "To Do",
        StatusCategory::Done => "Done",
    }
}

fn category_color(category: StatusCategory) -> Color {
    match category {
        StatusCategory::InProgress => Color::Accent,
        StatusCategory::ToDo => Color::Muted,
        StatusCategory::Done => Color::Success,
    }
}

/// Sites name their own kinds, so this goes by what the names contain.
fn kind_icon(kind: &str, is_subtask: bool) -> (IconName, Color) {
    let kind = kind.to_lowercase();
    if kind.contains("bug") || kind.contains("defect") {
        (IconName::Debug, Color::Error)
    } else if is_subtask {
        (IconName::ListTree, Color::Info)
    } else if kind.contains("story") {
        (IconName::Bookmark, Color::Success)
    } else if kind.contains("epic") {
        (IconName::BoltFilled, Color::Accent)
    } else {
        (IconName::ListTodo, Color::Info)
    }
}

/// `None` for names that a site made up itself, which are shown as text.
fn priority_icon(priority: &str) -> Option<(IconName, Color)> {
    match priority.to_lowercase().as_str() {
        "highest" | "blocker" | "critical" => Some((IconName::SignalHigh, Color::Error)),
        "high" | "major" => Some((IconName::SignalHigh, Color::Warning)),
        "medium" => Some((IconName::SignalMedium, Color::Muted)),
        "low" | "lowest" | "minor" | "trivial" => Some((IconName::SignalLow, Color::Muted)),
        _ => None,
    }
}

/// Whether every word of the text is in the summary, key, status or assignee.
fn matches_text(issue: &IssueSummary, text: &str) -> bool {
    let fields = [
        Some(&issue.summary),
        Some(&issue.key),
        Some(&issue.status.name),
        issue.assignee.as_ref().map(|assignee| &assignee.name),
    ]
    .map(|field| field.map(|field| field.to_lowercase()));
    text.to_lowercase()
        .split_whitespace()
        .all(|word| fields.iter().flatten().any(|field| field.contains(word)))
}

#[derive(Clone, Debug, PartialEq)]
enum Entry {
    Header {
        category: StatusCategory,
        count: usize,
    },
    Issue(IssueSummary),
    Filter(Filter),
    HasMore {
        loaded: usize,
    },
}

impl Entry {
    fn selection(&self) -> Option<Selection> {
        match self {
            Self::Header { category, .. } => Some(Selection::Category(*category)),
            Self::Issue(issue) => Some(Selection::Issue(issue.key.clone())),
            Self::Filter(filter) => Some(Selection::Filter(filter.id.clone())),
            Self::HasMore { .. } => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Selection {
    Category(StatusCategory),
    Issue(SharedString),
    Filter(SharedString),
}

fn issue_entries(list: &IssueList, text: &str, collapsed: &HashSet<StatusCategory>) -> Vec<Entry> {
    let is_filtering = !text.trim().is_empty();
    let mut entries = Vec::new();
    for category in CATEGORIES {
        let members = list
            .issues
            .iter()
            .filter(|issue| issue.status.category == category && matches_text(issue, text))
            .collect::<Vec<_>>();
        if members.is_empty() {
            continue;
        }
        entries.push(Entry::Header {
            category,
            count: members.len(),
        });
        if is_filtering || !collapsed.contains(&category) {
            entries.extend(members.into_iter().cloned().map(Entry::Issue));
        }
    }
    if list.has_more {
        entries.push(Entry::HasMore {
            loaded: list.issues.len(),
        });
    }
    entries
}

fn filter_entries(filters: &[Filter], text: &str) -> Vec<Entry> {
    let text = text.to_lowercase();
    filters
        .iter()
        .filter(|filter| {
            let name = filter.name.to_lowercase();
            text.split_whitespace().all(|word| name.contains(word))
        })
        .cloned()
        .map(Entry::Filter)
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Mine,
    Sprint,
    Filters,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Screen {
    /// Asks for the address, email and token.
    Form,
    /// Connecting with the saved token, or why that failed.
    Status,
    Issues,
}

#[derive(Default, Serialize, Deserialize)]
struct SerializedPanel {
    site: Option<String>,
    project: Option<String>,
}

pub struct JiraPanel {
    workspace: WeakEntity<Workspace>,
    store: Entity<JiraStore>,
    focus_handle: FocusHandle,
    search_editor: Entity<Editor>,
    address_field: Entity<InputField>,
    email_field: Entity<InputField>,
    token_field: Entity<InputField>,
    /// What the fields were filled with, to leave them alone once they are edited.
    filled_address: String,
    filled_email: String,
    form_error: Option<SharedString>,
    /// The user asked for the form, or sent it and did not get connected yet.
    is_entering_token: bool,
    screen: Screen,
    tab: Tab,
    /// The favourite filter that is open.
    filter: Option<Filter>,
    /// The text that Jira was last searched for, until it is cleared.
    search: Option<SharedString>,
    project: Option<SharedString>,
    /// The site that `project` belongs to.
    project_site: Option<SharedString>,
    entries: Vec<Entry>,
    list_state: ListState,
    collapsed: HashSet<StatusCategory>,
    selection: Option<Selection>,
    context_menu: Option<(Entity<ContextMenu>, Point<Pixels>, Subscription)>,
    /// Opened as soon as the connection is there.
    pending_issue: Option<SharedString>,
    pending_serialization: Task<()>,
    _subscriptions: [Subscription; 3],
}

pub fn register(workspace: &mut Workspace) {
    workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
        workspace.toggle_panel_focus::<JiraPanel>(window, cx);
    });
    workspace.register_action(|workspace, action: &OpenIssue, window, cx| {
        let Some(panel) = workspace.panel::<JiraPanel>(cx) else {
            return;
        };
        let key = action.key.clone();
        let store = panel.read(cx).store.clone();
        if store.read(cx).client().is_some() {
            IssueView::open(store, key, workspace, window, cx);
        } else {
            panel.update(cx, |panel, _| panel.pending_issue = Some(key));
            workspace.focus_panel::<JiraPanel>(window, cx);
        }
    });
}

impl JiraPanel {
    pub async fn load(
        workspace: WeakEntity<Workspace>,
        mut cx: AsyncWindowContext,
    ) -> Result<Entity<Self>> {
        let saved = workspace
            .read_with(&cx, |workspace, cx| {
                serialization_key(workspace).map(|key| (key, KeyValueStore::global(cx)))
            })
            .ok()
            .flatten();
        let saved = match saved {
            Some((key, database)) => cx
                .background_spawn(async move { database.read_kvp(&key) })
                .await
                .context("loading the Jira panel")
                .log_err()
                .flatten()
                .and_then(|panel| serde_json::from_str::<SerializedPanel>(&panel).log_err()),
            None => None,
        };
        workspace.update_in(&mut cx, |workspace, window, cx| {
            let workspace = workspace.weak_handle();
            cx.new(|cx| Self::new(workspace, saved.unwrap_or_default(), window, cx))
        })
    }

    fn new(
        workspace: WeakEntity<Workspace>,
        saved: SerializedPanel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let store = cx.new(|cx| JiraStore::new(window, cx));
        let search_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Search, or type a JQL query", window, cx);
            editor
        });
        let address_field =
            cx.new(|cx| InputField::new(window, cx, "example.atlassian.net").label("Jira address"));
        let email_field =
            cx.new(|cx| InputField::new(window, cx, "you@example.com").label("Email"));
        let token_field = cx.new(|cx| {
            InputField::new(window, cx, "Paste your token")
                .label("API token")
                .masked(true)
        });
        let subscriptions =
            [
                cx.observe_in(&store, window, |this, _, window, cx| {
                    this.store_changed(window, cx)
                }),
                cx.subscribe_in(&store, window, |this, _, event: &StoreEvent, window, cx| {
                    match event {
                        StoreEvent::Connected => this.connected(window, cx),
                        StoreEvent::Disconnected => {
                            this.filter = None;
                            this.pending_issue = None;
                            this.set_search_text("", window, cx);
                        }
                    }
                }),
                cx.subscribe(&search_editor, |this, _, event: &EditorEvent, cx| {
                    if matches!(event, EditorEvent::BufferEdited) {
                        this.search_text_changed(cx);
                    }
                }),
            ];
        let mut this = Self {
            workspace,
            store,
            focus_handle: cx.focus_handle(),
            search_editor,
            address_field,
            email_field,
            token_field,
            filled_address: String::new(),
            filled_email: String::new(),
            form_error: None,
            is_entering_token: false,
            screen: Screen::Status,
            tab: Tab::Mine,
            filter: None,
            search: None,
            project: saved.project.map(Into::into),
            project_site: saved.site.map(Into::into),
            entries: Vec::new(),
            list_state: ListState::new(0, ListAlignment::Top, px(1000.)),
            collapsed: HashSet::default(),
            selection: None,
            context_menu: None,
            pending_issue: None,
            pending_serialization: Task::ready(()),
            _subscriptions: subscriptions,
        };
        this.update_query(cx);
        this.store_changed(window, cx);
        this
    }

    fn store_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.fill_form(window, cx);
        self.update_screen(window, cx);
        self.update_entries(cx);
    }

    fn connected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(site) = self
            .store
            .read(cx)
            .client()
            .map(|client| client.site().clone())
        else {
            return;
        };
        self.is_entering_token = false;
        self.form_error = None;
        self.token_field
            .update(cx, |field, cx| field.clear(window, cx));
        if self.project_site.as_ref() != Some(&site) {
            self.project = None;
            self.project_site = Some(site);
        }
        self.update_query(cx);
        self.update_screen(window, cx);
        if let Some(key) = self.pending_issue.take() {
            self.open_issue(key, window, cx);
        }
    }

    fn fill_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let address = ProjectSettings::get_global(cx)
            .git
            .jira_url
            .clone()
            .unwrap_or_default();
        let email = self
            .store
            .read(cx)
            .email()
            .map(|email| email.to_string())
            .unwrap_or_default();
        fill_field(
            &self.address_field,
            &mut self.filled_address,
            address,
            window,
            cx,
        );
        fill_field(&self.email_field, &mut self.filled_email, email, window, cx);
    }

    fn update_screen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.store.read(cx);
        let screen = match store.connection() {
            _ if self.is_entering_token => Screen::Form,
            Connection::Connected(_) => Screen::Issues,
            Connection::Starting | Connection::Connecting => Screen::Status,
            Connection::Disconnected { .. } if store.can_retry() => Screen::Status,
            Connection::Disconnected { .. } => Screen::Form,
        };
        if screen != self.screen {
            let had_focus = self.focus_handle.contains_focused(window, cx);
            self.screen = screen;
            if had_focus {
                window.focus(&self.activation_focus_handle(cx), cx);
            }
        }
        cx.notify();
    }

    fn form_fields(&self) -> [&Entity<InputField>; 3] {
        [&self.address_field, &self.email_field, &self.token_field]
    }

    fn move_in_form(&self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        let fields = self.form_fields();
        let count = fields.len() as isize;
        let index = fields
            .iter()
            .position(|field| field.focus_handle(cx).is_focused(window))
            .map_or(0, |index| (index as isize + step).rem_euclid(count));
        if let Some(field) = fields.get(index as usize) {
            window.focus(&field.focus_handle(cx), cx);
        }
    }

    fn enter_token(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.is_entering_token = true;
        self.update_screen(window, cx);
        window.focus(&self.activation_focus_handle(cx), cx);
    }

    fn submit_form(&mut self, cx: &mut Context<Self>) {
        if matches!(self.store.read(cx).connection(), Connection::Connecting) {
            return;
        }
        let [address, email, token] = self
            .form_fields()
            .map(|field| field.read(cx).text(cx).trim().to_string());
        if address.is_empty() || email.is_empty() || token.is_empty() {
            self.form_error = Some("Fill in the address, the email and the token.".into());
        } else {
            self.form_error = None;
            self.is_entering_token = true;
            self.store
                .update(cx, |store, cx| store.connect(address, email, token, cx));
        }
        cx.notify();
    }

    fn text(&self, cx: &App) -> String {
        self.search_editor.read(cx).text(cx).trim().to_string()
    }

    fn set_search_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.search = None;
        self.search_editor
            .update(cx, |editor, cx| editor.set_text(text, window, cx));
    }

    fn search_text_changed(&mut self, cx: &mut Context<Self>) {
        // Enter then searches Jira instead of opening what was selected before.
        self.selection = None;
        if self.search.is_some() && self.text(cx).is_empty() {
            self.search = None;
            self.update_query(cx);
        }
        self.update_entries(cx);
    }

    fn search_jira(&mut self, cx: &mut Context<Self>) {
        let text = SharedString::from(self.text(cx));
        if text.is_empty() || self.store.read(cx).client().is_none() {
            return;
        }
        if self.search.as_ref() == Some(&text) {
            self.refresh(cx);
        } else {
            self.search = Some(text);
            self.update_query(cx);
            self.update_entries(cx);
        }
    }

    fn update_query(&mut self, cx: &mut Context<Self>) {
        let project = self.project.clone();
        let query = match (&self.search, self.tab, &self.filter) {
            (Some(text), _, _) => IssueQuery::Search {
                text: text.clone(),
                project,
            },
            (None, Tab::Filters, Some(filter)) => IssueQuery::Filter(filter.id.clone()),
            (None, Tab::Sprint, _) => IssueQuery::Sprint { project },
            (None, Tab::Mine | Tab::Filters, _) => IssueQuery::Mine { project },
        };
        self.store
            .update(cx, |store, cx| store.set_query(query, cx));
    }

    fn is_choosing_filter(&self) -> bool {
        self.tab == Tab::Filters && self.filter.is_none() && self.search.is_none()
    }

    /// The text to narrow the list by. A search that Jira answered is not applied
    /// again, because it also looks at the descriptions and may be JQL.
    fn local_filter(&self, cx: &App) -> String {
        let text = self.text(cx);
        match &self.search {
            Some(search) if *search == text => String::new(),
            _ => text,
        }
    }

    fn update_entries(&mut self, cx: &mut Context<Self>) {
        let text = self.local_filter(cx);
        let store = self.store.read(cx);
        let entries = if self.is_choosing_filter() {
            filter_entries(store.filters(), &text)
        } else {
            store
                .issues()
                .map(|issues| issue_entries(issues, &text, &self.collapsed))
                .unwrap_or_default()
        };
        if entries != self.entries {
            let scroll_top = self.list_state.logical_scroll_top();
            self.list_state.reset(entries.len());
            self.list_state.scroll_to(scroll_top);
            self.entries = entries;
        }
        if self.selected_index().is_none() {
            self.selection = None;
        }
        cx.notify();
    }

    fn selected_index(&self) -> Option<usize> {
        let selection = self.selection.as_ref()?;
        self.entries
            .iter()
            .position(|entry| entry.selection().as_ref() == Some(selection))
    }

    fn select_index(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(selection) = self.entries.get(index).and_then(Entry::selection) {
            self.selection = Some(selection);
            self.list_state.scroll_to_reveal_item(index);
            cx.notify();
        }
    }

    fn select_next(&mut self, _: &SelectNext, window: &mut Window, cx: &mut Context<Self>) {
        if self.screen == Screen::Form {
            self.move_in_form(1, window, cx);
        } else {
            let index = self.selected_index().map_or(0, |index| index + 1);
            self.select_index(index, cx);
        }
    }

    fn select_previous(&mut self, _: &SelectPrevious, window: &mut Window, cx: &mut Context<Self>) {
        if self.screen == Screen::Form {
            self.move_in_form(-1, window, cx);
        } else if let Some(index) = self.selected_index() {
            self.select_index(index.saturating_sub(1), cx);
        } else {
            self.select_last(cx);
        }
    }

    fn select_first(&mut self, _: &SelectFirst, _: &mut Window, cx: &mut Context<Self>) {
        self.select_index(0, cx);
    }

    fn select_last(&mut self, cx: &mut Context<Self>) {
        if let Some(index) = self
            .entries
            .iter()
            .rposition(|entry| entry.selection().is_some())
        {
            self.select_index(index, cx);
        }
    }

    fn confirm(&mut self, _: &Confirm, window: &mut Window, cx: &mut Context<Self>) {
        match self.screen {
            Screen::Form => return self.submit_form(cx),
            Screen::Status => return self.refresh(cx),
            Screen::Issues => {}
        }
        let entry = self
            .selected_index()
            .and_then(|index| self.entries.get(index))
            .cloned();
        match entry {
            Some(Entry::Header { category, .. }) => self.toggle_category(category, cx),
            Some(Entry::Issue(issue)) => self.open_issue(issue.key, window, cx),
            Some(Entry::Filter(filter)) => self.open_filter(Some(filter), window, cx),
            Some(Entry::HasMore { .. }) | None => self.search_jira(cx),
        }
    }

    fn cancel(&mut self, _: &Cancel, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.store.read(cx);
        let has_other_screen = store.can_retry() || store.client().is_some();
        if self.screen == Screen::Form && self.is_entering_token && has_other_screen {
            self.is_entering_token = false;
            self.update_screen(window, cx);
        } else if self.screen == Screen::Issues && !self.search_editor.read(cx).is_empty(cx) {
            self.search_editor
                .update(cx, |editor, cx| editor.clear(window, cx));
        } else if self.screen == Screen::Issues && self.filter.is_some() {
            self.open_filter(None, window, cx);
        } else {
            cx.propagate();
        }
    }

    fn select_tab(&mut self, tab: Tab, window: &mut Window, cx: &mut Context<Self>) {
        self.tab = tab;
        // Clicking the tab again goes back to the list of filters.
        self.open_filter(None, window, cx);
    }

    fn open_filter(&mut self, filter: Option<Filter>, window: &mut Window, cx: &mut Context<Self>) {
        self.filter = filter;
        self.selection = None;
        self.set_search_text("", window, cx);
        self.update_query(cx);
        self.update_entries(cx);
    }

    fn select_project(&mut self, project: Option<SharedString>, cx: &mut Context<Self>) {
        self.project = project;
        self.update_query(cx);
        self.update_entries(cx);
        self.serialize(cx);
    }

    fn serialize(&mut self, cx: &mut Context<Self>) {
        let Some(key) = self
            .workspace
            .read_with(cx, |workspace, _| serialization_key(workspace))
            .ok()
            .flatten()
        else {
            return;
        };
        let panel = SerializedPanel {
            site: self.project_site.as_ref().map(ToString::to_string),
            project: self.project.as_ref().map(ToString::to_string),
        };
        let database = KeyValueStore::global(cx);
        self.pending_serialization = cx.background_spawn(async move {
            let Some(panel) = serde_json::to_string(&panel).log_err() else {
                return;
            };
            database.write_kvp(key, panel).await.log_err();
        });
    }

    fn toggle_category(&mut self, category: StatusCategory, cx: &mut Context<Self>) {
        if !self.collapsed.remove(&category) {
            self.collapsed.insert(category);
        }
        self.update_entries(cx);
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.store.update(cx, |store, cx| store.refresh(cx));
    }

    fn open_issue(&mut self, key: SharedString, window: &mut Window, cx: &mut Context<Self>) {
        let workspace = self.workspace.clone();
        let store = self.store.clone();
        // Opening a tab can read the panels, and this one is being updated.
        window.defer(cx, move |window, cx| {
            workspace
                .update(cx, |workspace, cx| {
                    IssueView::open(store, key, workspace, window, cx);
                })
                .log_err();
        });
    }

    fn deploy_context_menu(
        &mut self,
        key: SharedString,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(client) = self.store.read(cx).client() else {
            return;
        };
        let url = client.issue_url(&key);
        self.selection = Some(Selection::Issue(key.clone()));
        let this = cx.weak_entity();
        let menu = ContextMenu::build(window, cx, move |menu, _, _| {
            menu.entry("Open", None, {
                let key = key.clone();
                move |window, cx| {
                    this.update(cx, |this, cx| this.open_issue(key.clone(), window, cx))
                        .log_err();
                }
            })
            .separator()
            .entry("Copy Key", None, move |_, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(key.to_string()))
            })
            .entry("Copy Link", None, {
                let url = url.clone();
                move |_, cx| cx.write_to_clipboard(ClipboardItem::new_string(url.clone()))
            })
            .entry("Open in Jira", None, move |_, cx| cx.open_url(&url))
        });
        window.focus(&menu.focus_handle(cx), cx);
        let subscription =
            cx.subscribe_in(&menu, window, |this, _, _: &DismissEvent, window, cx| {
                if this
                    .context_menu
                    .take()
                    .is_some_and(|(menu, _, _)| menu.focus_handle(cx).contains_focused(window, cx))
                {
                    window.focus(&this.activation_focus_handle(cx), cx);
                }
                cx.notify();
            });
        self.context_menu = Some((menu, position, subscription));
        cx.notify();
    }

    fn render_entry(&mut self, index: usize, _: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(entry) = self.entries.get(index) else {
            return div().into_any_element();
        };
        let is_selected = self.selection.is_some() && entry.selection() == self.selection;
        match entry {
            Entry::Header { category, count } => {
                self.render_header(*category, *count, is_selected, cx)
            }
            Entry::Issue(issue) => self.render_issue(issue, is_selected, cx),
            Entry::Filter(filter) => self.render_filter(filter, is_selected, cx),
            Entry::HasMore { loaded } => div()
                .px_3()
                .py_2()
                .child(
                    Label::new(format!(
                        "Only the first {loaded} issues are listed. Search to find others."
                    ))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
                )
                .into_any_element(),
        }
    }

    fn render_header(
        &self,
        category: StatusCategory,
        count: usize,
        is_selected: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let is_filtering = !self.local_filter(cx).is_empty();
        let icon = if self.collapsed.contains(&category) && !is_filtering {
            IconName::ChevronRight
        } else {
            IconName::ChevronDown
        };
        let colors = cx.theme().colors();
        h_flex()
            .id(category_title(category))
            .w_full()
            .px_2()
            .py_1()
            .gap_1()
            .cursor_pointer()
            .hover(|style| style.bg(colors.ghost_element_hover))
            .when(is_selected, |this| this.bg(colors.ghost_element_selected))
            .child(Icon::new(icon).size(IconSize::XSmall).color(Color::Muted))
            .child(Label::new(category_title(category)).size(LabelSize::Small))
            .child(div().flex_1())
            .child(
                div()
                    .px_1p5()
                    .rounded_sm()
                    .bg(colors.element_selected)
                    .child(Label::new(count.to_string()).size(LabelSize::XSmall)),
            )
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_category(category, cx)))
            .into_any_element()
    }

    fn render_issue(
        &self,
        issue: &IssueSummary,
        is_selected: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let key = issue.key.clone();
        let (icon, icon_color) = kind_icon(&issue.kind, issue.is_subtask);
        let colors = cx.theme().colors();
        h_flex()
            .id(SharedString::from(format!("jira-issue-{key}")))
            .w_full()
            .items_start()
            .gap_2()
            .pl_3()
            .pr_2()
            .py_1()
            .border_l_2()
            .border_color(gpui::transparent_black())
            .cursor_pointer()
            .hover(|style| style.bg(colors.ghost_element_hover))
            .when(is_selected, |this| {
                this.bg(colors.ghost_element_selected)
                    .border_color(colors.text_accent)
            })
            .child(
                div()
                    .id(SharedString::from(format!("jira-kind-{key}")))
                    .pt_0p5()
                    .child(Icon::new(icon).size(IconSize::Small).color(icon_color))
                    .tooltip(Tooltip::text(issue.kind.clone())),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(Label::new(issue.summary.clone()).truncate())
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                div().flex_none().child(
                                    Label::new(key.clone())
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                ),
                            )
                            .child(
                                div().min_w_0().child(
                                    Label::new(issue.status.name.clone())
                                        .size(LabelSize::Small)
                                        .color(category_color(issue.status.category))
                                        .truncate(),
                                ),
                            )
                            .children(
                                issue
                                    .priority
                                    .as_ref()
                                    .map(|priority| render_priority(&key, priority)),
                            ),
                    ),
            )
            .children(issue.assignee.as_ref().map(|assignee| {
                div()
                    .id(SharedString::from(format!("jira-assignee-{key}")))
                    .flex_none()
                    .self_center()
                    .child(person_avatar(assignee, cx))
                    .tooltip(Tooltip::text(assignee.name.clone()))
            }))
            .on_click(cx.listener({
                let key = key.clone();
                move |this, _, window, cx| {
                    this.selection = Some(Selection::Issue(key.clone()));
                    cx.notify();
                    this.open_issue(key.clone(), window, cx);
                }
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.deploy_context_menu(key.clone(), event.position, window, cx);
                }),
            )
            .into_any_element()
    }

    fn render_filter(&self, filter: &Filter, is_selected: bool, cx: &Context<Self>) -> AnyElement {
        let colors = cx.theme().colors();
        h_flex()
            .id(SharedString::from(format!("jira-filter-{}", filter.id)))
            .w_full()
            .px_3()
            .py_1()
            .gap_2()
            .cursor_pointer()
            .hover(|style| style.bg(colors.ghost_element_hover))
            .when(is_selected, |this| this.bg(colors.ghost_element_selected))
            .child(
                Icon::new(IconName::StarFilled)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(Label::new(filter.name.clone()).truncate()),
            )
            .on_click(cx.listener({
                let filter = filter.clone();
                move |this, _, window, cx| this.open_filter(Some(filter.clone()), window, cx)
            }))
            .into_any_element()
    }

    fn render_message(
        &self,
        title: impl Into<SharedString>,
        details: Option<SharedString>,
        can_retry: bool,
        cx: &Context<Self>,
    ) -> gpui::Div {
        v_flex()
            .p_4()
            .gap_2()
            .items_center()
            .text_center()
            .child(Label::new(title).color(Color::Muted))
            .children(details.map(|details| {
                Label::new(details)
                    .size(LabelSize::Small)
                    .color(Color::Muted)
            }))
            .when(can_retry, |this| {
                this.child(
                    Button::new("retry", "Try Again")
                        .style(ButtonStyle::Outlined)
                        .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                )
            })
    }

    fn render_status(&self, cx: &Context<Self>) -> AnyElement {
        match self.store.read(cx).connection() {
            Connection::Disconnected { error } => self
                .render_message("Could not connect to Jira", error.clone(), true, cx)
                .child(
                    Button::new("use-another-token", "Use Another Token")
                        .label_size(LabelSize::Small)
                        .color(Color::Muted)
                        .on_click(cx.listener(|this, _, window, cx| this.enter_token(window, cx))),
                )
                .into_any_element(),
            _ => self
                .render_message("Connecting to Jira…", None, false, cx)
                .into_any_element(),
        }
    }

    fn render_form(&self, cx: &Context<Self>) -> AnyElement {
        let connection = self.store.read(cx).connection();
        let is_connecting = matches!(connection, Connection::Connecting);
        let error = self.form_error.clone().or_else(|| match connection {
            Connection::Disconnected { error } => error.clone(),
            _ => None,
        });
        v_flex()
            .id("jira-connect")
            .size_full()
            .overflow_y_scroll()
            .px_4()
            .py_8()
            .gap_4()
            .child(
                v_flex()
                    .gap_2()
                    .items_center()
                    .text_center()
                    .child(
                        Icon::new(IconName::Jira)
                            .size(IconSize::Medium)
                            .color(Color::Info),
                    )
                    .child(Headline::new("Connect to Jira").size(HeadlineSize::Small))
                    .child(
                        Label::new("See and update your issues without leaving Kade.")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
            )
            .child(self.address_field.clone())
            .child(self.email_field.clone())
            .child(
                v_flex()
                    .gap_1()
                    .items_start()
                    .child(self.token_field.clone())
                    .child(
                        ButtonLink::new("Create a token on Atlassian", TOKENS_URL)
                            .label_size(LabelSize::Small)
                            .label_color(Color::Accent),
                    ),
            )
            .children(error.map(|error| render_problem(error, Color::Error)))
            .child(
                Button::new(
                    "connect-to-jira",
                    if is_connecting {
                        "Connecting…"
                    } else {
                        "Connect"
                    },
                )
                .full_width()
                .size(ButtonSize::Large)
                .style(ButtonStyle::Tinted(TintColor::Accent))
                .disabled(is_connecting)
                .on_click(cx.listener(|this, _, _, cx| this.submit_form(cx))),
            )
            .child(
                Label::new(if cfg!(windows) {
                    "The token is kept in Windows Credential Manager. Kade tells you when it \
                     stops working, so you can paste a new one."
                } else {
                    "The token is kept in the macOS Keychain. Kade tells you when it stops \
                     working, so you can paste a new one."
                })
                .size(LabelSize::Small)
                .color(Color::Muted),
            )
            .into_any_element()
    }

    /// What to show instead of an empty list.
    fn render_empty(&self, cx: &Context<Self>) -> AnyElement {
        let store = self.store.read(cx);
        let typed = self.local_filter(cx);
        let (title, details, can_retry): (SharedString, Option<SharedString>, bool) =
            if self.is_choosing_filter() {
                if !store.filters().is_empty() {
                    (
                        "No filter matches".into(),
                        Some("Press Enter to search Jira".into()),
                        false,
                    )
                } else if store.is_loading_filters() {
                    ("Loading filters…".into(), None, false)
                } else if let Some(error) = store.filters_error() {
                    (
                        "Could not load the filters".into(),
                        Some(error.clone()),
                        true,
                    )
                } else {
                    (
                        "No favourite filters".into(),
                        Some("Star a filter in Jira to see it here.".into()),
                        false,
                    )
                }
            } else if let Some(list) = store.issues() {
                if !typed.is_empty() {
                    (
                        if list.issues.is_empty() {
                            "No issues"
                        } else {
                            "No listed issue matches"
                        }
                        .into(),
                        Some("Press Enter to search Jira".into()),
                        false,
                    )
                } else {
                    let title = match store.query() {
                        IssueQuery::Mine { .. } => "No issues are assigned to you",
                        IssueQuery::Sprint { .. } => "No issues in an open sprint",
                        IssueQuery::Filter(_) => "This filter finds no issues",
                        IssueQuery::Search { .. } => "Jira found no issues",
                    };
                    (title.into(), None, false)
                }
            } else if store.is_refreshing() {
                ("Loading issues…".into(), None, false)
            } else {
                (
                    "Could not load the issues".into(),
                    store.refresh_error().cloned(),
                    true,
                )
            };
        self.render_message(title, details, can_retry, cx)
            .into_any_element()
    }

    fn render_list(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let has_rows = self
            .entries
            .iter()
            .any(|entry| !matches!(entry, Entry::HasMore { .. }));
        if !has_rows {
            return self.render_empty(cx);
        }
        v_flex()
            .size_full()
            .child(list(self.list_state.clone(), cx.processor(Self::render_entry)).size_full())
            .vertical_scrollbar_beside(&self.list_state, window, cx)
            .into_any_element()
    }

    fn render_project_menu(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let this = cx.weak_entity();
        let label = self
            .project
            .clone()
            .unwrap_or_else(|| "All projects".into());
        PopoverMenu::new("jira-project-menu")
            .anchor(Anchor::TopLeft)
            .menu(move |window, cx| {
                let panel = this.upgrade()?;
                let panel = panel.read(cx);
                let selected = panel.project.clone();
                let store = panel.store.read(cx);
                let projects = store.projects().to_vec();
                let error = store.projects_error().cloned();
                let this = this.clone();
                Some(ContextMenu::build(window, cx, move |menu, _, _| {
                    let entry =
                        |menu: ContextMenu, label: SharedString, project: Option<SharedString>| {
                            let this = this.clone();
                            menu.toggleable_entry(
                                label,
                                project == selected,
                                IconPosition::Start,
                                None,
                                move |_, cx| {
                                    this.update(cx, |this, cx| {
                                        this.select_project(project.clone(), cx)
                                    })
                                    .log_err();
                                },
                            )
                        };
                    let menu = entry(menu, "All projects".into(), None);
                    let menu = projects.into_iter().fold(menu, |menu, project| {
                        let label = format!("{} ({})", project.name, project.key);
                        entry(menu, label.into(), Some(project.key))
                    });
                    menu.when_some(error, |menu, error| {
                        menu.separator()
                            .label(format!("Could not load the projects. {error}"))
                    })
                }))
            })
            .trigger(
                Button::new("jira-project", label)
                    .label_size(LabelSize::Small)
                    .style(ButtonStyle::Filled)
                    .end_icon(
                        Icon::new(IconName::ChevronDown)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    ),
            )
    }

    fn render_toolbar(
        &self,
        user: SharedString,
        site: SharedString,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let is_refreshing = self.store.read(cx).is_refreshing();
        let this = cx.weak_entity();
        // A saved filter chooses its own projects.
        let has_project = self.filter.is_none() || self.search.is_some();
        h_flex()
            .flex_1()
            .min_w_0()
            .gap_1()
            .when(has_project, |this| this.child(self.render_project_menu(cx)))
            .child(div().flex_1())
            .child(if is_refreshing {
                div()
                    .p_1()
                    .child(
                        Icon::new(IconName::LoadCircle)
                            .size(IconSize::Small)
                            .color(Color::Muted)
                            .with_rotate_animation(2),
                    )
                    .into_any_element()
            } else {
                IconButton::new("refresh-jira", IconName::RotateCw)
                    .icon_size(IconSize::Small)
                    .icon_color(Color::Muted)
                    .tooltip(Tooltip::text("Refresh"))
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx)))
                    .into_any_element()
            })
            .child(
                IconButton::new("create-jira-issue", IconName::Plus)
                    .icon_size(IconSize::Small)
                    .icon_color(Color::Muted)
                    .tooltip(Tooltip::text("Create Issue in Browser"))
                    .on_click(move |_, _, cx| {
                        cx.open_url(&format!("{site}/secure/CreateIssue.jspa"))
                    }),
            )
            .child(
                PopoverMenu::new("jira-menu")
                    .anchor(Anchor::TopRight)
                    .menu(move |window, cx| {
                        let user = user.clone();
                        let this = this.clone();
                        Some(ContextMenu::build(window, cx, move |menu, _, _| {
                            menu.header(user)
                                .entry("Use Another Token", None, {
                                    let this = this.clone();
                                    move |window, cx| {
                                        this.update(cx, |this, cx| this.enter_token(window, cx))
                                            .log_err();
                                    }
                                })
                                .entry("Disconnect", None, move |_, cx| {
                                    this.update(cx, |this, cx| {
                                        this.store.update(cx, |store, cx| store.disconnect(cx))
                                    })
                                    .log_err();
                                })
                        }))
                    })
                    .trigger(
                        IconButton::new("jira-more", IconName::Ellipsis)
                            .icon_size(IconSize::Small)
                            .icon_color(Color::Muted),
                    ),
            )
    }

    fn render_issues(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors().clone();
        let refresh_error = {
            let store = self.store.read(cx);
            // Without a list, the error is shown in its place.
            store
                .refresh_error()
                .filter(|_| store.issues().is_some())
                .cloned()
        };
        let tabs = [
            (Tab::Mine, "My Issues"),
            (Tab::Sprint, "Sprint"),
            (Tab::Filters, "Filters"),
        ];
        let open_filter = self
            .filter
            .as_ref()
            .filter(|_| self.search.is_none())
            .map(|filter| filter.name.clone());
        v_flex()
            .size_full()
            .child(
                h_flex()
                    .flex_none()
                    .px_2()
                    .pb_1p5()
                    .gap_1()
                    .children(tabs.map(|(tab, name)| {
                        Button::new(name, name)
                            .label_size(LabelSize::Small)
                            .toggle_state(self.tab == tab)
                            .selected_style(ButtonStyle::Filled)
                            .selected_label_color(Color::Default)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.select_tab(tab, window, cx)
                            }))
                    })),
            )
            .child(
                h_flex()
                    .flex_none()
                    .mx_2()
                    .mb_1()
                    .px_2()
                    .py_1()
                    .gap_1p5()
                    .rounded_sm()
                    .border_1()
                    .border_color(colors.border)
                    .bg(colors.editor_background)
                    .child(
                        Icon::new(IconName::MagnifyingGlass)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .child(div().flex_1().min_w_0().child(self.search_editor.clone())),
            )
            .children(refresh_error.map(|error| {
                render_problem(format!("Could not refresh: {error}"), Color::Warning)
                    .flex_none()
                    .px_3()
                    .py_1()
            }))
            .children(open_filter.map(|name| {
                h_flex()
                    .flex_none()
                    .px_2()
                    .gap_1()
                    .child(
                        IconButton::new("all-jira-filters", IconName::ArrowLeft)
                            .icon_size(IconSize::Small)
                            .icon_color(Color::Muted)
                            .tooltip(Tooltip::text("All Filters"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_filter(None, window, cx)
                            })),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Label::new(name).size(LabelSize::Small).truncate()),
                    )
            }))
            .child(div().flex_1().min_h_0().child(self.render_list(window, cx)))
            .into_any_element()
    }
}

fn serialization_key(workspace: &Workspace) -> Option<String> {
    workspace
        .database_id()
        .map(|id| i64::from(id).to_string())
        .or(workspace.session_id())
        .map(|id| format!("{PANEL_KEY}-{id}"))
}

fn fill_field(
    field: &Entity<InputField>,
    filled: &mut String,
    text: String,
    window: &mut Window,
    cx: &mut App,
) {
    if text != *filled && field.read(cx).text(cx) == *filled {
        field.update(cx, |field, cx| field.set_text(&text, window, cx));
        *filled = text;
    }
}

fn render_problem(message: impl Into<SharedString>, color: Color) -> gpui::Div {
    h_flex()
        .items_start()
        .gap_1p5()
        .child(
            div().pt_0p5().child(
                Icon::new(IconName::Warning)
                    .size(IconSize::XSmall)
                    .color(color),
            ),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(Label::new(message).size(LabelSize::Small).color(color)),
        )
}

fn render_priority(key: &str, priority: &SharedString) -> AnyElement {
    match priority_icon(priority) {
        Some((icon, color)) => div()
            .id(SharedString::from(format!("jira-priority-{key}")))
            .flex_none()
            .child(Icon::new(icon).size(IconSize::XSmall).color(color))
            .tooltip(Tooltip::text(format!("{priority} priority")))
            .into_any_element(),
        None => div()
            .flex_none()
            .child(
                Label::new(priority.clone())
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .into_any_element(),
    }
}

impl Render for JiraPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let account = self
            .store
            .read(cx)
            .client()
            .map(|client| (client.user().name.clone(), client.site().clone()));
        v_flex()
            .id("jira-panel")
            .key_context(PANEL_KEY)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::select_first))
            .on_action(cx.listener(|this, _: &SelectLast, _, cx| this.select_last(cx)))
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::cancel))
            .size_full()
            .overflow_hidden()
            .bg(cx.theme().colors().panel_background)
            .child(
                h_flex()
                    .flex_none()
                    .px_3()
                    .py_1p5()
                    .gap_2()
                    .child(Label::new("Jira").weight(FontWeight::SEMIBOLD))
                    .children(account.map(|(user, site)| self.render_toolbar(user, site, cx))),
            )
            .child(div().flex_1().min_h_0().child(match self.screen {
                Screen::Form => self.render_form(cx),
                Screen::Status => self.render_status(cx),
                Screen::Issues => self.render_issues(window, cx),
            }))
            .children(self.context_menu.as_ref().map(|(menu, position, _)| {
                deferred(
                    anchored()
                        .position(*position)
                        .anchor(Anchor::TopLeft)
                        .child(menu.clone()),
                )
                .with_priority(1)
            }))
    }
}

impl EventEmitter<PanelEvent> for JiraPanel {}

impl Focusable for JiraPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Panel for JiraPanel {
    fn persistent_name() -> &'static str {
        PANEL_KEY
    }

    fn panel_key() -> &'static str {
        PANEL_KEY
    }

    fn activation_focus_handle(&self, cx: &App) -> FocusHandle {
        match self.screen {
            Screen::Form => self
                .form_fields()
                .into_iter()
                .find(|field| field.read(cx).is_empty(cx))
                .unwrap_or(&self.token_field)
                .focus_handle(cx),
            Screen::Status => self.focus_handle.clone(),
            Screen::Issues => self.search_editor.focus_handle(cx),
        }
    }

    fn position(&self, _: &Window, _: &App) -> DockPosition {
        DockPosition::Left
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        position == DockPosition::Left
    }

    fn set_position(&mut self, _: DockPosition, _: &mut Window, _: &mut Context<Self>) {}

    fn default_size(&self, _: &Window, _: &App) -> Pixels {
        px(350.)
    }

    fn icon(&self, _: &Window, _: &App) -> Option<IconName> {
        Some(IconName::Jira)
    }

    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some("Jira Panel")
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }

    fn set_active(&mut self, active: bool, _: &mut Window, cx: &mut Context<Self>) {
        self.store
            .update(cx, |store, cx| store.set_panel_visible(active, cx));
    }

    fn activation_priority(&self) -> u32 {
        5
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{Status, User};
    use time::OffsetDateTime;

    fn issue(key: &str, summary: &str, category: StatusCategory) -> IssueSummary {
        IssueSummary {
            key: key.to_string().into(),
            summary: summary.to_string().into(),
            status: Status {
                name: category_title(category).into(),
                category,
            },
            kind: "Task".into(),
            is_subtask: false,
            priority: None,
            assignee: Some(User {
                account_id: "1".into(),
                name: "Sam Demo".into(),
                avatar_url: None,
            }),
            updated_at: OffsetDateTime::UNIX_EPOCH,
        }
    }

    fn describe(entries: &[Entry]) -> Vec<String> {
        entries
            .iter()
            .map(|entry| match entry {
                Entry::Header { category, count } => {
                    format!("{} ({count})", category_title(*category))
                }
                Entry::Issue(issue) => issue.key.to_string(),
                Entry::Filter(filter) => filter.name.to_string(),
                Entry::HasMore { loaded } => format!("more than {loaded}"),
            })
            .collect()
    }

    #[test]
    fn test_issues_are_grouped_by_category() {
        let list = IssueList {
            issues: vec![
                issue("SHOP-1", "Show the total", StatusCategory::Done),
                issue("SHOP-2", "Gift cards", StatusCategory::ToDo),
                issue("SHOP-3", "Free shipping", StatusCategory::InProgress),
                issue("SHOP-4", "Delivery dates", StatusCategory::ToDo),
            ],
            has_more: true,
        };
        assert_eq!(
            describe(&issue_entries(&list, "", &HashSet::default())),
            [
                "In Progress (1)",
                "SHOP-3",
                "To Do (2)",
                "SHOP-2",
                "SHOP-4",
                "Done (1)",
                "SHOP-1",
                "more than 4"
            ]
        );

        let collapsed = HashSet::from_iter([StatusCategory::ToDo]);
        assert_eq!(
            describe(&issue_entries(&list, "", &collapsed)),
            [
                "In Progress (1)",
                "SHOP-3",
                "To Do (2)",
                "Done (1)",
                "SHOP-1",
                "more than 4"
            ]
        );
        assert_eq!(
            describe(&issue_entries(&list, "gift", &collapsed)),
            ["To Do (1)", "SHOP-2", "more than 4"],
            "matches in a collapsed group are shown"
        );
    }

    #[test]
    fn test_filter_matches_every_word() {
        let issue = issue("SHOP-142", "Free shipping from 30", StatusCategory::ToDo);
        for text in ["", "FREE", "shop-142", "sam ship", "to do 30"] {
            assert!(matches_text(&issue, text), "{text:?}");
        }
        for text in ["SHOP-143", "free alex", "project = SHOP"] {
            assert!(!matches_text(&issue, text), "{text:?}");
        }
    }

    #[test]
    fn test_filters_are_found_by_name() {
        let filters = ["Open bugs", "Bugs of the team"].map(|name| Filter {
            id: name.into(),
            name: name.into(),
        });
        assert_eq!(
            describe(&filter_entries(&filters, "BUGS team")),
            ["Bugs of the team"]
        );
        assert_eq!(filter_entries(&filters, "").len(), 2);
    }
}
