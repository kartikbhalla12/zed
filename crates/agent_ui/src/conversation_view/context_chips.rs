use super::*;
use crate::completion_provider::{AgentContextSelection, AgentContextSource};
use crate::mention_set::selection_uri;
use gpui::{EntityId, deferred};
use markdown::FinishedSelection;
use text::OffsetRangeExt as _;
use ui::IconButtonShape;
use zed_actions::agent::AddSelectionToThread;

/// Selections change on every cursor move, so they are read at most this often.
pub(super) const REFRESH_INTERVAL: Duration = Duration::from_millis(100);
const CHIP_MAX_WIDTH: Pixels = px(260.);
const CHIPS_MAX_HEIGHT: Pixels = px(120.);
const ITEMS_TO_CLEAR_AT_ONCE: usize = 4;
const SELECTION_BAR_WIDTH: Pixels = px(220.);
const SELECTION_BAR_WIDTH_WITH_SIDE_CHAT: Pixels = px(350.);

type MessageContents = (Vec<acp_v2::ContentBlock>, Vec<Entity<Buffer>>);

/// Decides whether the current selection should still be offered. "Handled"
/// selections were sent or dismissed, and stay so until they change.
struct SelectionTracker<Source, Selection> {
    current: Option<(Source, Selection)>,
    handled: Vec<(Source, Selection)>,
}

impl<Source, Selection> Default for SelectionTracker<Source, Selection> {
    fn default() -> Self {
        Self {
            current: None,
            handled: Vec::new(),
        }
    }
}

impl<Source: PartialEq, Selection> SelectionTracker<Source, Selection> {
    /// Returns whether the current selection changed.
    fn set_current(
        &mut self,
        next: Option<(Source, Selection)>,
        is_same: impl Fn(&Selection, &Selection) -> bool,
    ) -> bool {
        if let Some((source, selection)) = &next {
            self.handled.retain(|(handled_source, handled)| {
                handled_source != source || is_same(handled, selection)
            });
        }
        let changed = match (&self.current, &next) {
            (Some((old_source, old)), Some((new_source, new))) => {
                old_source != new_source || !is_same(old, new)
            }
            (None, None) => false,
            _ => true,
        };
        self.current = next;
        changed
    }

    fn pending(
        &self,
        is_same: impl Fn(&Selection, &Selection) -> bool,
    ) -> Option<&(Source, Selection)> {
        self.current.as_ref().filter(|(source, selection)| {
            !self.handled.iter().any(|(handled_source, handled)| {
                handled_source == source && is_same(handled, selection)
            })
        })
    }

    fn mark_handled(&mut self, source: Source, selection: Selection) {
        self.forget_handled(&source);
        self.handled.push((source, selection));
    }

    fn forget_handled(&mut self, source: &Source) {
        self.handled
            .retain(|(handled_source, _)| handled_source != source);
    }
}

fn is_same_selection(
    left: &AgentContextSelection,
    right: &AgentContextSelection,
    cx: &App,
) -> bool {
    match (left, right) {
        (AgentContextSelection::Editor(left), AgentContextSelection::Editor(right)) => {
            left.len() == right.len()
                && left.iter().zip(right).all(
                    |((left_buffer, left_range), (right_buffer, right_range))| {
                        if left_buffer != right_buffer {
                            return false;
                        }
                        // Anchors to the same place can differ after an edit, for
                        // example when the agent changes the selected code.
                        let snapshot = left_buffer.read(cx).text_snapshot();
                        left_range.to_offset(&snapshot) == right_range.to_offset(&snapshot)
                    },
                )
        }
        (AgentContextSelection::Terminal(left), AgentContextSelection::Terminal(right)) => {
            left == right
        }
        _ => false,
    }
}

fn source_is_open(source: &AgentContextSource) -> bool {
    match source {
        AgentContextSource::Editor(editor) => editor.upgrade().is_some(),
        AgentContextSource::TerminalView(terminal_view) => terminal_view.upgrade().is_some(),
        AgentContextSource::TerminalPanel => false,
    }
}

/// Something that the user added to the next message.
#[derive(Clone)]
pub(super) enum AddedContext {
    Lines {
        buffer: Entity<Buffer>,
        range: std::ops::Range<Anchor>,
    },
    TerminalText(String),
    Path {
        path: ProjectPath,
        /// Files from outside the project are only known while their worktrees exist.
        _worktrees: Vec<Entity<project::Worktree>>,
    },
}

impl AddedContext {
    fn from_selection(selection: AgentContextSelection) -> Vec<Self> {
        match selection {
            AgentContextSelection::Editor(ranges) => ranges
                .into_iter()
                .map(|(buffer, range)| Self::Lines { buffer, range })
                .collect(),
            AgentContextSelection::Terminal(texts) => {
                texts.into_iter().map(Self::TerminalText).collect()
            }
        }
    }

    fn is_same(&self, other: &Self, cx: &App) -> bool {
        match (self, other) {
            (
                Self::Lines { buffer, range },
                Self::Lines {
                    buffer: other_buffer,
                    range: other_range,
                },
            ) => {
                let snapshot = buffer.read(cx).text_snapshot();
                buffer == other_buffer
                    && range.to_offset(&snapshot) == other_range.to_offset(&snapshot)
            }
            (Self::TerminalText(text), Self::TerminalText(other)) => text == other,
            (Self::Path { path, .. }, Self::Path { path: other, .. }) => path == other,
            _ => false,
        }
    }
}

struct AddedItem {
    id: usize,
    context: AddedContext,
}

/// A stray character or empty lines are rarely selected on purpose.
fn is_worth_suggesting(text: impl Iterator<Item = char>) -> bool {
    text.filter(|character| !character.is_whitespace())
        .nth(1)
        .is_some()
}

/// Follows the selection and the open file of a workspace, and keeps what was added to the next
/// message.
pub(crate) struct ContextChips {
    added: Vec<AddedItem>,
    next_added_id: usize,
    workspace: WeakEntity<Workspace>,
    selections: SelectionTracker<AgentContextSource, AgentContextSelection>,
    open_file: Option<ProjectPath>,
    observed_source: Option<(AgentContextSource, Subscription)>,
    refresh_task: Option<Task<()>>,
    _workspace_subscription: Option<Subscription>,
}

impl ContextChips {
    pub(super) fn new(workspace: WeakEntity<Workspace>, cx: &mut Context<Self>) -> Self {
        let workspace_subscription = workspace.upgrade().map(|workspace| {
            cx.subscribe(
                &workspace,
                |this: &mut Self, _, event: &workspace::Event, cx| {
                    if matches!(event, workspace::Event::ActiveItemChanged) {
                        this.schedule_refresh(cx);
                    }
                },
            )
        });
        let mut this = Self {
            added: Vec::new(),
            next_added_id: 0,
            workspace,
            selections: SelectionTracker::default(),
            open_file: None,
            observed_source: None,
            refresh_task: None,
            _workspace_subscription: workspace_subscription,
        };
        this.schedule_refresh(cx);
        this
    }

    fn schedule_refresh(&mut self, cx: &mut Context<Self>) {
        if self.refresh_task.is_some() {
            return;
        }
        self.refresh_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(REFRESH_INTERVAL).await;
            this.update(cx, |this, cx| {
                this.refresh_task = None;
                this.refresh(cx);
            })
            .ok();
        }));
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let active_source = AgentContextSource::from_active(workspace.read(cx), cx)
            .filter(|source| !matches!(source, AgentContextSource::TerminalPanel));
        self.observe_source(active_source.as_ref(), cx);

        // The last selection stays while the user looks at another tab without
        // selecting anything there, as long as its own tab is open.
        let previous_source = self
            .selections
            .current
            .as_ref()
            .map(|(source, _)| source.clone())
            .filter(|source| Some(source) != active_source.as_ref() && source_is_open(source));
        let mut current = None;
        for source in active_source.into_iter().chain(previous_source) {
            let selection = workspace.update(cx, |workspace, cx| {
                source
                    .read_selection(workspace, false, cx)
                    .and_then(|selection| source.selection_to_suggest(selection, cx))
            });
            if let Some(selection) = selection {
                current = Some((source, selection));
                break;
            }
            self.selections.forget_handled(&source);
        }
        self.selections
            .handled
            .retain(|(source, _)| source_is_open(source));

        let open_file = {
            let workspace = workspace.read(cx);
            workspace
                .active_item(cx)
                .and_then(|item| item.single_file_project_path(cx))
                .filter(|path| {
                    workspace
                        .project()
                        .read(cx)
                        .entry_for_path(path, cx)
                        .is_some_and(|entry| entry.is_file())
                })
        };

        let selection_changed = {
            let cx: &App = cx;
            self.selections
                .set_current(current, |left, right| is_same_selection(left, right, cx))
        };
        if selection_changed || self.open_file != open_file {
            self.open_file = open_file;
            cx.notify();
        }
    }

    fn observe_source(&mut self, source: Option<&AgentContextSource>, cx: &mut Context<Self>) {
        if self.observed_source.as_ref().map(|(source, _)| source) == source {
            return;
        }
        self.observed_source = source.and_then(|source| {
            let subscription = match source {
                AgentContextSource::Editor(editor) => cx.subscribe(
                    &editor.upgrade()?,
                    |this: &mut Self, _, event: &EditorEvent, cx| {
                        if matches!(event, EditorEvent::SelectionsChanged { .. }) {
                            this.schedule_refresh(cx);
                        }
                    },
                ),
                AgentContextSource::TerminalView(terminal_view) => {
                    let terminal = terminal_view.upgrade()?.read(cx).terminal().clone();
                    cx.subscribe(
                        &terminal,
                        |this: &mut Self, _, event: &terminal::Event, cx| {
                            if matches!(event, terminal::Event::SelectionsChanged) {
                                this.schedule_refresh(cx);
                            }
                        },
                    )
                }
                AgentContextSource::TerminalPanel => return None,
            };
            Some((source.clone(), subscription))
        });
    }

    fn pending_selection(&self, cx: &App) -> Option<&(AgentContextSource, AgentContextSelection)> {
        self.selections
            .pending(|left, right| is_same_selection(left, right, cx))
    }

    pub(super) fn add(
        &mut self,
        contexts: impl IntoIterator<Item = AddedContext>,
        cx: &mut Context<Self>,
    ) {
        for context in contexts {
            if self
                .added
                .iter()
                .any(|item| item.context.is_same(&context, cx))
            {
                continue;
            }
            self.added.push(AddedItem {
                id: self.next_added_id,
                context,
            });
            self.next_added_id += 1;
        }
        // Once sent, a selection isn't offered again until it changes.
        if let Some((source, selection)) = self.selections.current.clone()
            && AddedContext::from_selection(selection.clone())
                .iter()
                .all(|context| self.is_added(context, cx))
        {
            self.selections.mark_handled(source, selection);
        }
        cx.notify();
    }

    pub(super) fn add_selection(
        &mut self,
        selection: AgentContextSelection,
        cx: &mut Context<Self>,
    ) {
        self.add(AddedContext::from_selection(selection), cx);
    }

    pub(super) fn add_paths(
        &mut self,
        paths: Vec<ProjectPath>,
        worktrees: Vec<Entity<project::Worktree>>,
        cx: &mut Context<Self>,
    ) {
        self.add(
            paths.into_iter().map(|path| AddedContext::Path {
                path,
                _worktrees: worktrees.clone(),
            }),
            cx,
        );
    }

    fn is_added(&self, context: &AddedContext, cx: &App) -> bool {
        self.added
            .iter()
            .any(|item| item.context.is_same(context, cx))
    }

    pub(super) fn has_added(&self) -> bool {
        !self.added.is_empty()
    }

    fn remove(&mut self, ids: &[usize], cx: &mut Context<Self>) {
        self.added.retain(|item| !ids.contains(&item.id));
        cx.notify();
    }

    #[cfg(test)]
    pub(super) fn added_count(&self) -> usize {
        self.added.len()
    }

    #[cfg(test)]
    pub(super) fn suggests_selection(&self, cx: &App) -> bool {
        self.pending_selection(cx).is_some()
    }
}

impl AgentContextSource {
    /// `None` for selections that weren't made to be sent, such as a match of the find bar.
    fn selection_to_suggest(
        &self,
        selection: AgentContextSelection,
        cx: &mut App,
    ) -> Option<AgentContextSelection> {
        match (self, selection) {
            (Self::Editor(editor), AgentContextSelection::Editor(ranges)) => {
                let is_search_match = editor.upgrade()?.update(cx, |editor, cx| {
                    let snapshot = editor.buffer().read(cx).snapshot(cx);
                    let selection = editor.selections.newest_anchor();
                    editor.selections.count() == 1
                        && editor.is_search_match(&(selection.start..selection.end), &snapshot)
                });
                if is_search_match {
                    return None;
                }
                let ranges = ranges
                    .into_iter()
                    .filter(|(buffer, range)| {
                        let snapshot = buffer.read(cx).text_snapshot();
                        is_worth_suggesting(
                            snapshot.text_for_range(range.clone()).flat_map(str::chars),
                        )
                    })
                    .collect::<Vec<_>>();
                (!ranges.is_empty()).then_some(AgentContextSelection::Editor(ranges))
            }
            (_, AgentContextSelection::Terminal(mut texts)) => {
                texts.retain(|text| is_worth_suggesting(text.chars()));
                (!texts.is_empty()).then_some(AgentContextSelection::Terminal(texts))
            }
            (_, selection) => Some(selection),
        }
    }
}

struct ContextDescription {
    icon: IconName,
    name: SharedString,
    details: String,
    tooltip: SharedString,
}

fn describe_context(
    context: &AddedContext,
    project: &Project,
    cx: &App,
) -> Option<ContextDescription> {
    match context {
        AddedContext::Lines { buffer, range } => {
            let uri = selection_uri(project, buffer, range, cx);
            let (name, details) = lines_label(&uri);
            Some(ContextDescription {
                icon: IconName::Code,
                name: name.into(),
                details,
                tooltip: uri.tooltip_text().unwrap_or_else(|| "Selected text".into()),
            })
        }
        AddedContext::TerminalText(text) => Some(ContextDescription {
            icon: IconName::Terminal,
            name: "Terminal".into(),
            details: match text.lines().count() {
                1 => "1 line".into(),
                count => format!("{count} lines"),
            },
            tooltip: "Text from a terminal".into(),
        }),
        AddedContext::Path { path, .. } => {
            let abs_path = project.absolute_path(path, cx)?;
            let is_folder = project
                .entry_for_path(path, cx)
                .is_some_and(|entry| entry.is_dir());
            Some(ContextDescription {
                icon: if is_folder {
                    IconName::Folder
                } else {
                    IconName::File
                },
                name: abs_path.file_name()?.to_string_lossy().into_owned().into(),
                details: String::new(),
                tooltip: abs_path.to_string_lossy().into_owned().into(),
            })
        }
    }
}

/// The name of the file and the lines, counted from 1.
fn lines_label(uri: &MentionUri) -> (String, String) {
    let MentionUri::Selection {
        abs_path,
        line_range,
        ..
    } = uri
    else {
        return (uri.name(), String::new());
    };
    let name = abs_path
        .as_deref()
        .and_then(|path| path.file_name())
        .map_or("Untitled".into(), |name| name.to_string_lossy());
    let start = line_range.start() + 1;
    let end = line_range.end() + 1;
    let lines = if start == end {
        start.to_string()
    } else {
        format!("{start}–{end}")
    };
    (name.into_owned(), lines)
}

/// Separates the blocks, because the transcript and the queue show them inline.
fn append_context(content: &mut Vec<acp_v2::ContentBlock>, context: Vec<acp_v2::ContentBlock>) {
    for (index, block) in context.into_iter().enumerate() {
        let separator = if index == 0 { "\n" } else { " " };
        if content.is_empty() {
            content.push(block);
            continue;
        }
        if let Some(acp_v2::ContentBlock::Text(text)) = content.last_mut() {
            text.text.push_str(separator);
        } else {
            content.push(separator.into());
        }
        content.push(block);
    }
}

fn quote_for_message(existing_text: &str, quoted_text: &str) -> String {
    let separator = if existing_text.is_empty() || existing_text.ends_with("\n\n") {
        ""
    } else if existing_text.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    let mut quote = separator.to_string();
    for line in quoted_text.trim_matches('\n').trim_end().lines() {
        quote.push('>');
        if !line.is_empty() {
            quote.push(' ');
            quote.push_str(line);
        }
        quote.push('\n');
    }
    quote.push('\n');
    quote
}

pub(super) struct SelectionBar {
    markdown_id: EntityId,
    selection: FinishedSelection,
}

impl ThreadView {
    pub(super) fn set_context_chips(
        &mut self,
        context_chips: Entity<ContextChips>,
        cx: &mut Context<Self>,
    ) {
        self._subscriptions
            .push(cx.observe(&context_chips, |_, _, cx| cx.notify()));
        self.context_chips = Some(context_chips);
    }

    /// Whether there is nothing to send, neither text nor added context.
    pub(super) fn is_message_empty(&self, cx: &App) -> bool {
        self.message_editor.read(cx).is_empty(cx)
            && !self
                .context_chips
                .as_ref()
                .is_some_and(|context_chips| context_chips.read(cx).has_added())
    }

    /// Adds files to the next message, or to the text of an older message that is being edited.
    pub(crate) fn add_paths(
        &mut self,
        paths: Vec<ProjectPath>,
        worktrees: Vec<Entity<project::Worktree>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor = self.active_editor(cx);
        match &self.context_chips {
            Some(context_chips) if editor == self.message_editor => {
                context_chips.update(cx, |context_chips, cx| {
                    context_chips.add_paths(paths, worktrees, cx);
                });
            }
            _ => editor.update(cx, |editor, cx| {
                editor.insert_dragged_files(paths, worktrees, window, cx);
            }),
        }
        editor.focus_handle(cx).focus(window, cx);
    }

    pub(crate) fn add_selection(
        &mut self,
        selection: AgentContextSelection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor = self.active_editor(cx);
        match &self.context_chips {
            Some(context_chips) if editor == self.message_editor => {
                context_chips.update(cx, |context_chips, cx| {
                    context_chips.add_selection(selection, cx);
                });
            }
            _ => editor.update(cx, |editor, cx| {
                editor.insert_selections(selection, window, cx);
            }),
        }
    }

    /// Adds what the user added to what is sent from the main message box.
    pub(super) fn with_added_context(
        &self,
        message_editor: &Entity<MessageEditor>,
        contents: Task<Result<MessageContents>>,
        cx: &mut App,
    ) -> Task<Result<MessageContents>> {
        if message_editor != &self.message_editor {
            return contents;
        }
        let Some(context_chips) = self
            .context_chips
            .clone()
            .filter(|context_chips| context_chips.read(cx).has_added())
        else {
            return contents;
        };
        let (ids, contexts) = context_chips
            .read(cx)
            .added
            .iter()
            .map(|item| (item.id, item.context.clone()))
            .unzip::<_, _, Vec<_>, Vec<_>>();
        let added_contents = message_editor.update(cx, |message_editor, cx| {
            contexts
                .into_iter()
                .map(|context| match context {
                    AddedContext::Lines { buffer, range } => Task::ready(Ok(message_editor
                        .content_for_selection(
                            &AgentContextSelection::Editor(vec![(buffer, range)]),
                            cx,
                        ))),
                    AddedContext::TerminalText(text) => Task::ready(Ok(message_editor
                        .content_for_selection(&AgentContextSelection::Terminal(vec![text]), cx))),
                    AddedContext::Path { path, .. } => message_editor.content_for_path(&path, cx),
                })
                .collect::<Vec<_>>()
        });

        cx.spawn(async move |cx| {
            let (mut content, mut tracked_buffers) = contents.await?;
            let mut context = Vec::new();
            for added in added_contents {
                let (blocks, buffers) = added.await?;
                context.extend(blocks);
                tracked_buffers.extend(buffers);
            }
            append_context(&mut content, context);
            context_chips.update(cx, |context_chips, cx| context_chips.remove(&ids, cx));
            Ok((content, tracked_buffers))
        })
    }

    pub(super) fn render_context_chips(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let context_chips = self.context_chips.clone()?;
        if self.message_editor.read(cx).editor().read(cx).read_only(cx) {
            return None;
        }
        let project = self.project.upgrade()?;
        let added = context_chips
            .read(cx)
            .added
            .iter()
            .filter_map(|item| {
                let description = describe_context(&item.context, project.read(cx), cx)?;
                Some((item.id, description))
            })
            .collect::<Vec<_>>();
        let ids = added.iter().map(|(id, _)| *id).collect::<Vec<_>>();
        let selection = context_chips
            .read(cx)
            .pending_selection(cx)
            .map(|(_, selection)| selection.clone());
        let open_file = self.open_file_to_suggest(cx);
        if added.is_empty() && selection.is_none() && open_file.is_none() {
            return None;
        }

        let selection_chip = selection.and_then(|selection| {
            let mut contexts = AddedContext::from_selection(selection.clone()).into_iter();
            let mut description = describe_context(&contexts.next()?, project.read(cx), cx)?;
            let additional_count = contexts.count();
            if additional_count > 0 {
                description.details = format!("{} +{additional_count}", description.details);
            }
            Some(Self::render_suggestion_chip(
                "selection-context-chip",
                description.name,
                description.details.into(),
                "Add the selection to your message",
                true,
                move |context_chips, cx| context_chips.add_selection(selection.clone(), cx),
                cx,
            ))
        });
        let open_file_chip = open_file.map(|(path, name)| {
            Self::render_suggestion_chip(
                "open-file-context-chip",
                name,
                "open file".into(),
                "Add this file to your message",
                false,
                move |context_chips, cx| {
                    context_chips.add_paths(vec![path.clone()], Vec::new(), cx);
                },
                cx,
            )
        });
        Some(
            h_flex()
                .id("context-chips")
                .w_full()
                .flex_none()
                .flex_wrap()
                .gap_1p5()
                .max_h(CHIPS_MAX_HEIGHT)
                .overflow_y_scroll()
                .children(
                    added
                        .into_iter()
                        .map(|(id, description)| Self::render_added_chip(id, description, cx)),
                )
                .when(ids.len() >= ITEMS_TO_CLEAR_AT_ONCE, |this| {
                    this.child(
                        Button::new("clear-context", "Clear all")
                            .label_size(LabelSize::Small)
                            .color(Color::Muted)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.remove_context(&ids, cx);
                            })),
                    )
                })
                .children(selection_chip)
                .children(open_file_chip)
                .into_any_element(),
        )
    }

    fn remove_context(&mut self, ids: &[usize], cx: &mut Context<Self>) {
        if let Some(context_chips) = &self.context_chips {
            context_chips.update(cx, |context_chips, cx| context_chips.remove(ids, cx));
        }
    }

    fn render_added_chip(
        id: usize,
        description: ContextDescription,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let ContextDescription {
            icon,
            name,
            details,
            tooltip,
        } = description;
        h_flex()
            .id(("added-context", id))
            .debug_selector(|| "added-context-chip".into())
            .h_6()
            .min_w_0()
            .max_w(CHIP_MAX_WIDTH)
            .pl_1p5()
            .pr_0p5()
            .gap_1()
            .rounded_md()
            // From the text, because an element's background can be the same as the panel's.
            .bg(cx.theme().colors().text.opacity(0.09))
            .child(Icon::new(icon).size(IconSize::XSmall).color(Color::Accent))
            .child(
                div()
                    .min_w_0()
                    .child(Label::new(name).size(LabelSize::Small).truncate()),
            )
            .when(!details.is_empty(), |this| {
                this.child(
                    div().flex_none().child(
                        Label::new(details)
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
                )
            })
            .child(
                IconButton::new(("remove-context", id), IconName::Close)
                    .shape(IconButtonShape::Square)
                    .icon_size(IconSize::XSmall)
                    .icon_color(Color::Muted)
                    .aria_label("Remove from your message")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.remove_context(&[id], cx);
                    })),
            )
            .tooltip(Tooltip::text(tooltip))
            .into_any_element()
    }

    fn open_file_to_suggest(&self, cx: &App) -> Option<(ProjectPath, SharedString)> {
        let context_chips = self.context_chips.as_ref()?.read(cx);
        let path = context_chips.open_file.clone()?;
        let is_added = context_chips.is_added(
            &AddedContext::Path {
                path: path.clone(),
                _worktrees: Vec::new(),
            },
            cx,
        );
        let abs_path = self.project.upgrade()?.read(cx).absolute_path(&path, cx)?;
        let name = SharedString::from(abs_path.file_name()?.to_string_lossy().into_owned());
        let is_mentioned = self
            .message_editor
            .read(cx)
            .mention_set()
            .read(cx)
            .mentions()
            .contains(&MentionUri::File { abs_path });
        (!is_added && !is_mentioned).then_some((path, name))
    }

    fn render_suggestion_chip(
        id: &'static str,
        name: SharedString,
        description: SharedString,
        tooltip: &'static str,
        has_shortcut: bool,
        add: impl Fn(&mut ContextChips, &mut Context<ContextChips>) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        h_flex()
            .id(id)
            .debug_selector(move || id.into())
            .h_6()
            .min_w_0()
            .max_w(CHIP_MAX_WIDTH)
            .px_1p5()
            .gap_1()
            .rounded_md()
            .border_1()
            .border_dashed()
            .border_color(cx.theme().colors().text.opacity(0.2))
            .cursor_pointer()
            .hover(|style| style.bg(cx.theme().colors().element_hover))
            .child(
                Icon::new(IconName::Plus)
                    .size(IconSize::XSmall)
                    .color(Color::Muted),
            )
            .child(
                div().min_w_0().child(
                    Label::new(name)
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .truncate(),
                ),
            )
            .child(
                div().flex_none().child(
                    Label::new(description)
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .alpha(0.7),
                ),
            )
            .when(has_shortcut, |this| {
                this.child(
                    div().flex_none().opacity(0.6).child(
                        ui::KeyBinding::for_action(&AddSelectionToThread, cx)
                            .size(rems_from_px(11_f32)),
                    ),
                )
            })
            .tooltip(move |_, cx| {
                if has_shortcut {
                    Tooltip::for_action(tooltip, &AddSelectionToThread, cx)
                } else {
                    Tooltip::simple(tooltip, cx)
                }
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                if let Some(context_chips) = &this.context_chips {
                    context_chips.update(cx, |context_chips, cx| add(context_chips, cx));
                }
                this.message_editor.focus_handle(cx).focus(window, cx);
            }))
            .into_any_element()
    }

    pub(super) fn with_selection_bar(
        &self,
        markdown: &Entity<Markdown>,
        element: MarkdownElement,
        cx: &Context<Self>,
    ) -> AnyElement {
        if self.context_chips.is_none() {
            return element.into_any();
        }
        let markdown_id = markdown.entity_id();
        let this = cx.weak_entity();
        let element = element.on_selection_end(move |selection, _, cx| {
            this.update(cx, |this, cx| {
                this.selection_bar = Some(SelectionBar {
                    markdown_id,
                    selection,
                });
                cx.notify();
            })
            .ok();
        });
        div()
            .relative()
            .w_full()
            .child(element)
            .children(
                self.selection_bar
                    .as_ref()
                    .filter(|selection_bar| selection_bar.markdown_id == markdown_id)
                    .map(|selection_bar| {
                        self.render_selection_bar(selection_bar.selection.clone(), cx)
                    }),
            )
            .into_any_element()
    }

    fn render_selection_bar(&self, selection: FinishedSelection, cx: &Context<Self>) -> AnyElement {
        let FinishedSelection {
            text,
            markdown,
            position,
            element_width,
        } = selection;
        let can_ask_in_side_chat = self.can_ask_in_side_chat(cx);
        let bar_width = if can_ask_in_side_chat {
            SELECTION_BAR_WIDTH_WITH_SIDE_CHAT
        } else {
            SELECTION_BAR_WIDTH
        };
        let quote = text.to_string();
        let left = position.x.min(element_width - bar_width).max(px(0.));

        div()
            .absolute()
            .top(position.y + px(4.))
            .left(left)
            .child(deferred(
                h_flex()
                    .id("message-selection-bar")
                    .debug_selector(|| "message-selection-bar".into())
                    .occlude()
                    .p_1()
                    .gap_1()
                    .elevation_2(cx)
                    // The markdown drops its selection on the mouse press that starts a
                    // click on this bar, so the bar can't depend on that selection.
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                        this.dismiss_selection_bar(cx);
                    }))
                    .child(
                        Button::new("ask-about-selection", "Ask about this")
                            .label_size(LabelSize::Small)
                            .start_icon(
                                Icon::new(IconName::Quote)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.ask_about(&markdown, window, cx);
                            })),
                    )
                    .when(can_ask_in_side_chat, |this| {
                        this.child(
                            Button::new("ask-in-side-chat", "Ask in side chat")
                                .label_size(LabelSize::Small)
                                .start_icon(
                                    Icon::new(IconName::Chat)
                                        .size(IconSize::XSmall)
                                        .color(Color::Muted),
                                )
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.ask_in_side_chat(quote.clone().into(), window, cx);
                                })),
                        )
                    })
                    .child(
                        Button::new("copy-message-selection", "Copy")
                            .label_size(LabelSize::Small)
                            .start_icon(
                                Icon::new(IconName::Copy)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()));
                                this.dismiss_selection_bar(cx);
                            })),
                    ),
            ))
            .into_any_element()
    }

    pub(super) fn dismiss_selection_bar(&mut self, cx: &mut Context<Self>) {
        if self.selection_bar.take().is_some() {
            cx.notify();
        }
    }

    /// Quotes the text at the end of the message box and focuses the box.
    pub(super) fn ask_about(
        &mut self,
        quoted_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_selection_bar(cx);
        if self.parent_session_id.is_some() {
            // A sub-agent has no message box, so the quote goes to the main chat's.
            let server_view = self.server_view.clone();
            let quoted_text = quoted_text.to_string();
            cx.defer_in(window, move |this, window, cx| {
                if !this.is_beside_chat(cx) {
                    this.close_subagent(window, cx);
                }
                window.defer(cx, move |window, cx| {
                    let main_chat = server_view
                        .read_with(cx, |server_view, _| server_view.root_thread_view())
                        .log_err()
                        .flatten();
                    if let Some(main_chat) = main_chat {
                        main_chat.update(cx, |main_chat, cx| {
                            main_chat.ask_about(&quoted_text, window, cx);
                        });
                    }
                });
            });
            return;
        }
        self.message_editor.update(cx, |message_editor, cx| {
            let existing_text = message_editor.text(cx);
            let quote = quote_for_message(&existing_text, quoted_text);
            let editor = message_editor.editor().clone();
            editor.update(cx, |editor, cx| {
                // `Editor::insert` would indent the quoted lines.
                editor.transact(window, cx, |editor, _, cx| {
                    let end = editor.buffer().read(cx).len(cx);
                    editor.edit([(end..end, quote)], cx);
                });
            });
            let end = message_editor.text(cx).len();
            message_editor.set_cursor_offset(end, window, cx);
        });
        self.message_editor.focus_handle(cx).focus(window, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_same(left: &u32, right: &u32) -> bool {
        left == right
    }

    fn pending(tracker: &SelectionTracker<&'static str, u32>) -> Option<u32> {
        tracker.pending(is_same).map(|(_, selection)| *selection)
    }

    #[test]
    fn test_selection_is_offered_until_handled() {
        let mut tracker = SelectionTracker::default();
        assert_eq!(pending(&tracker), None);
        assert!(tracker.set_current(Some(("login.ts", 1)), is_same));
        assert!(!tracker.set_current(Some(("login.ts", 1)), is_same));
        assert_eq!(pending(&tracker), Some(1));

        tracker.mark_handled("login.ts", 1);
        assert_eq!(pending(&tracker), None);
        assert!(!tracker.set_current(Some(("login.ts", 1)), is_same));
        assert_eq!(pending(&tracker), None);
    }

    #[test]
    fn test_changed_selection_is_offered_again() {
        let mut tracker = SelectionTracker::default();
        tracker.set_current(Some(("login.ts", 1)), is_same);
        tracker.mark_handled("login.ts", 1);
        tracker.set_current(Some(("login.ts", 2)), is_same);
        assert_eq!(pending(&tracker), Some(2));
        tracker.set_current(Some(("login.ts", 1)), is_same);
        assert_eq!(pending(&tracker), Some(1));
    }

    #[test]
    fn test_handled_selection_stays_handled_when_switching_files() {
        let mut tracker = SelectionTracker::default();
        tracker.set_current(Some(("login.ts", 1)), is_same);
        tracker.mark_handled("login.ts", 1);
        tracker.set_current(Some(("session.ts", 1)), is_same);
        assert_eq!(pending(&tracker), Some(1));
        tracker.set_current(Some(("login.ts", 1)), is_same);
        assert_eq!(pending(&tracker), None);
    }

    #[test]
    fn test_selection_made_while_sending_is_still_offered() {
        let mut tracker = SelectionTracker::default();
        tracker.set_current(Some(("login.ts", 1)), is_same);
        tracker.set_current(Some(("login.ts", 2)), is_same);
        tracker.mark_handled("login.ts", 1);
        assert_eq!(pending(&tracker), Some(2));
    }

    #[test]
    fn test_reselecting_after_clearing_offers_again() {
        let mut tracker = SelectionTracker::default();
        tracker.set_current(Some(("login.ts", 1)), is_same);
        tracker.mark_handled("login.ts", 1);
        tracker.forget_handled(&"login.ts");
        assert!(tracker.set_current(None, is_same));
        tracker.set_current(Some(("login.ts", 1)), is_same);
        assert_eq!(pending(&tracker), Some(1));
    }

    #[test]
    fn test_lines_label() {
        let label = |line_range| {
            let (name, lines) = lines_label(&MentionUri::Selection {
                abs_path: Some("/project/src/login.ts".into()),
                line_range,
                column: None,
            });
            format!("{name} {lines}")
        };
        assert_eq!(label(41..=57), "login.ts 42–58");
        assert_eq!(label(41..=41), "login.ts 42");
    }

    #[test]
    fn test_stray_selections_are_not_worth_suggesting() {
        for (text, expected) in [
            ("\"", false),
            (" \n\t", false),
            (" x ", false),
            ("if", true),
        ] {
            assert_eq!(is_worth_suggesting(text.chars()), expected, "{text:?}");
        }
    }

    #[test]
    fn test_append_context_separates_blocks() {
        let text = |text: &str| acp_v2::ContentBlock::from(text);
        let mut content = vec![text("Fix it")];
        append_context(&mut content, Vec::new());
        assert_eq!(content, vec![text("Fix it")]);

        let link = |name: &str| {
            acp_v2::ContentBlock::ResourceLink(acp_v2::ResourceLink::new(name, "file:///a"))
        };
        append_context(&mut content, vec![link("a"), link("b")]);
        assert_eq!(
            content,
            vec![text("Fix it\n"), link("a"), text(" "), link("b")]
        );

        let mut without_text = Vec::new();
        append_context(&mut without_text, vec![link("a"), link("b")]);
        assert_eq!(without_text, vec![link("a"), text(" "), link("b")]);
    }

    #[test]
    fn test_quote_for_message() {
        assert_eq!(quote_for_message("", "one\n\ntwo\n"), "> one\n>\n> two\n\n");
        assert_eq!(quote_for_message("Why?", "one"), "\n\n> one\n\n");
        assert_eq!(quote_for_message("Why?\n", "one"), "\n> one\n\n");
        assert_eq!(quote_for_message("Why?\n\n", "one"), "> one\n\n");
    }
}
