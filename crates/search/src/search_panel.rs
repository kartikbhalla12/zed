//! Search across the project in a side panel: the files with matches come first, and the code
//! stays open beside them.

use crate::{
    NextHistoryQuery, PreviousHistoryQuery, QuerySeed, ReplaceAll, ReplaceNext, SEARCH_ICON,
    SearchOption, SearchOptions, ToggleCaseSensitive, ToggleIncludeIgnored, ToggleRegex,
    ToggleReplace, ToggleWholeWord, query_seed,
    search_bar::{HistoryNavigationDirection, render_text_input, should_navigate_history},
    text_finder::{SearchMatch, render_matched_line_with_replacement},
};
use anyhow::Result;
use collections::{HashMap, HashSet};
use editor::{
    Editor, EditorEvent, EditorSettings,
    actions::{Backtab, SelectAll, Tab},
};
use file_icons::FileIcons;
use futures::StreamExt as _;
use gpui::{
    Action, AnyElement, App, AsyncWindowContext, ClickEvent, Context, Entity, EventEmitter,
    FocusHandle, Focusable, FontWeight, Pixels, PromptLevel, Render, ScrollStrategy, SharedString,
    Subscription, Task, UniformListScrollHandle, WeakEntity, Window, actions, uniform_list,
};
use language::{Buffer, BufferSnapshot};
use menu::{Cancel, Confirm, SelectFirst, SelectLast, SelectNext, SelectPrevious};
use project::{
    Project, ProjectItem as _, ProjectPath, Search, WorktreeId,
    search::{SearchInputKind, SearchQuery, SearchResult},
    search_history::SearchHistoryCursor,
};
use settings::Settings as _;
use std::{cmp::Ordering, ops::Range, path::Path, sync::Arc, time::Duration};
use text::{Anchor, Point, ToOffset as _, ToPoint as _};
use ui::{Checkbox, ToggleState, Tooltip, WithScrollbar as _, prelude::*};
use util::{
    ResultExt as _,
    paths::{PathMatcher, PathStyle},
    rel_path::RelPath,
};
use workspace::{
    DeploySearch, HideStatusItem, NewSearch, Panel, Workspace,
    dock::{DockPosition, PanelEvent},
};
use zed_actions::search::NewSearchInDirectory;

const PANEL_KEY: &str = "SearchPanel";
const SEARCH_ON_TYPE_DELAY: Duration = Duration::from_millis(250);
const RESULTS_BATCH_SIZE: usize = 64;
/// Saving thousands of files at the same moment would run out of file handles.
const SAVE_BATCH_SIZE: usize = 32;
const ROW_HEIGHT: Pixels = px(26.);
/// Room for the arrow in front of the search field.
const FIELD_INDENT: Pixels = px(20.);
const INDENT: Pixels = px(14.);
/// Files with more matches start closed, so that one file doesn't hide the others.
const MAX_MATCHES_SHOWN_AT_FIRST: usize = 10;

actions!(
    search_panel,
    [
        /// Shows the search panel, or leaves it.
        ToggleFocus,
        /// Shows the filters of the search panel, or hides them.
        ToggleFilters,
        /// Groups the files with matches by folder, or lists them.
        ToggleTree,
        /// Closes all files with matches, or opens them.
        ToggleAllFiles,
        /// Opens the selected file or folder in the search panel.
        ExpandSelected,
        /// Closes the selected file or folder in the search panel.
        CollapseSelected,
        /// Takes the selected file or match out of the results.
        HideSelected,
    ]
);

struct FileMatches {
    path: ProjectPath,
    buffer: Entity<Buffer>,
    /// The file as it was found, to notice results that were edited since.
    found_in: BufferSnapshot,
    ranges: Vec<Range<Anchor>>,
}

impl FileMatches {
    fn is_unchanged(&self, range: &Range<Anchor>, snapshot: &BufferSnapshot) -> bool {
        let text =
            |snapshot: &BufferSnapshot| snapshot.text_for_range(range.clone()).collect::<String>();
        text(&self.found_in) == text(snapshot)
    }
}

type FolderKey = (WorktreeId, Arc<RelPath>);

#[derive(Clone, Debug, PartialEq, Eq)]
enum Row {
    Folder {
        key: FolderKey,
        depth: usize,
    },
    File {
        file: usize,
        depth: usize,
    },
    Match {
        file: usize,
        index: usize,
        depth: usize,
    },
}

/// What stays selected while the rows around it change.
#[derive(Clone, Debug, PartialEq, Eq)]
enum RowId {
    Folder(FolderKey),
    File(ProjectPath),
    Match(ProjectPath, Range<Anchor>),
}

enum SearchState {
    /// Nothing was searched yet.
    Idle,
    Searching,
    Done {
        limit_reached: bool,
    },
}

struct ReplaceMessage {
    text: SharedString,
    is_error: bool,
}

pub struct SearchPanel {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    focus_handle: FocusHandle,
    query_editor: Entity<Editor>,
    replace_editor: Entity<Editor>,
    include_editor: Entity<Editor>,
    exclude_editor: Entity<Editor>,
    options: SearchOptions,
    shows_replace: bool,
    shows_filters: bool,
    changed_only: bool,
    open_only: bool,
    /// The included folder is ignored, which turned ignored files on by itself.
    included_ignored_by_itself: bool,
    shows_tree: bool,
    history_cursor: SearchHistoryCursor,
    query_error: Option<SharedString>,
    state: SearchState,
    /// The query that found the current results, with the text to replace them with.
    results_query: Option<SearchQuery>,
    /// The query or the filters were edited after the results were found.
    results_are_outdated: bool,
    replace_message: Option<ReplaceMessage>,
    files: Vec<FileMatches>,
    match_count: usize,
    rows: Vec<Row>,
    /// Files that the user opened or closed.
    file_choices: HashMap<ProjectPath, bool>,
    closed_folders: HashSet<FolderKey>,
    selection: Option<RowId>,
    scroll_handle: UniformListScrollHandle,
    search_task: Option<Task<()>>,
    open_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

pub(crate) fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
            workspace.toggle_panel_focus::<SearchPanel>(window, cx);
        });
        workspace.register_action(|workspace, action: &DeploySearch, window, cx| {
            let query_seed = query_seed(workspace, window, cx);
            SearchPanel::deploy(workspace, action, query_seed, window, cx);
        });
        workspace.register_action(|workspace, _: &NewSearch, window, cx| {
            SearchPanel::deploy(workspace, &DeploySearch::default(), None, window, cx);
        });
        workspace.register_action(|workspace, action: &NewSearchInDirectory, window, cx| {
            let action = DeploySearch {
                included_files: Some(action.directory.clone()),
                ..Default::default()
            };
            SearchPanel::deploy(workspace, &action, None, window, cx);
        });
    })
    .detach();
}

impl SearchPanel {
    pub async fn load(
        workspace: WeakEntity<Workspace>,
        mut cx: AsyncWindowContext,
    ) -> Result<Entity<Self>> {
        workspace.update_in(&mut cx, |workspace, window, cx| {
            let project = workspace.project().clone();
            let workspace = workspace.weak_handle();
            cx.new(|cx| Self::new(workspace, project, window, cx))
        })
    }

    pub fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut field = |placeholder: &str| {
            cx.new(|cx| {
                let mut editor = Editor::single_line(window, cx);
                editor.set_placeholder_text(placeholder, window, cx);
                editor
            })
        };
        let query_editor = field("Search");
        let replace_editor = field("Replace");
        let include_editor = field("Only in, such as src or *.ts");
        let exclude_editor = field("Not in");
        let subscriptions = vec![
            cx.subscribe(&query_editor, |this, _, event: &EditorEvent, cx| {
                if matches!(event, EditorEvent::Edited { .. }) {
                    this.search_on_type(cx);
                }
            }),
            cx.subscribe(&replace_editor, |this, _, event: &EditorEvent, cx| {
                if matches!(event, EditorEvent::Edited { .. }) {
                    this.update_replacement(cx);
                }
            }),
            cx.subscribe(&include_editor, |this, _, event: &EditorEvent, cx| {
                if matches!(event, EditorEvent::Edited { .. }) {
                    this.update_ignored_by_itself(cx);
                    this.search_on_type(cx);
                }
            }),
            cx.subscribe(&exclude_editor, |this, _, event: &EditorEvent, cx| {
                if matches!(event, EditorEvent::Edited { .. }) {
                    this.search_on_type(cx);
                }
            }),
        ];
        Self {
            workspace,
            project,
            focus_handle: cx.focus_handle(),
            query_editor,
            replace_editor,
            include_editor,
            exclude_editor,
            options: SearchOptions::from_settings(&EditorSettings::get_global(cx).search),
            shows_replace: false,
            shows_filters: false,
            changed_only: false,
            open_only: false,
            included_ignored_by_itself: false,
            shows_tree: false,
            history_cursor: SearchHistoryCursor::default(),
            query_error: None,
            state: SearchState::Idle,
            results_query: None,
            results_are_outdated: false,
            replace_message: None,
            files: Vec::new(),
            match_count: 0,
            rows: Vec::new(),
            file_choices: HashMap::default(),
            closed_folders: HashSet::default(),
            selection: None,
            scroll_handle: UniformListScrollHandle::new(),
            search_task: None,
            open_task: None,
            _subscriptions: subscriptions,
        }
    }

    /// Opens the panel for `action`, with the selected text as the query.
    pub(crate) fn deploy(
        workspace: &mut Workspace,
        action: &DeploySearch,
        query_seed: Option<QuerySeed>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        if workspace.has_active_modal(window, cx) && !workspace.hide_modal(window, cx) {
            cx.propagate();
            return;
        }
        // From inside the panel, the file next to it must not replace what was typed.
        let was_in_panel = workspace
            .panel::<Self>(cx)
            .is_some_and(|panel| panel.read(cx).focus_handle.contains_focused(window, cx));
        let query_seed = query_seed.filter(|_| !was_in_panel);
        let Some(panel) = workspace.focus_panel::<Self>(window, cx) else {
            return;
        };
        panel.update(cx, |panel, cx| {
            for (option, value) in [
                (SearchOptions::REGEX, action.regex),
                (SearchOptions::CASE_SENSITIVE, action.case_sensitive),
                (SearchOptions::WHOLE_WORD, action.whole_word),
                (SearchOptions::INCLUDE_IGNORED, action.include_ignored),
            ] {
                if let Some(value) = value {
                    panel.options.set(option, value);
                }
            }
            for (editor, text) in [
                (&panel.include_editor, &action.included_files),
                (&panel.exclude_editor, &action.excluded_files),
            ] {
                if let Some(text) = text {
                    panel.shows_filters = true;
                    editor.update(cx, |editor, cx| {
                        editor.set_text(text.as_str(), window, cx);
                    });
                }
            }
            let query = action
                .query
                .clone()
                .filter(|query| !query.is_empty())
                .or_else(|| query_seed.map(|seed| seed.into_query(panel.options)));
            if let Some(query) = query {
                panel.set_query(&query, window, cx);
            }
            panel.update_ignored_by_itself(cx);
            panel.shows_replace |= action.replace_enabled;
            if action.replace_enabled && !panel.query(cx).is_empty() {
                panel.replace_editor.focus_handle(cx).focus(window, cx);
            } else {
                panel.focus_query(window, cx);
            }
            panel.search(Duration::ZERO, cx);
        });
    }

    pub fn query(&self, cx: &App) -> String {
        self.query_editor.read(cx).text(cx)
    }

    fn set_query(&mut self, query: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.query_editor.update(cx, |editor, cx| {
            editor.set_text(query, window, cx);
        });
    }

    fn focus_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.query_editor.update(cx, |editor, cx| {
            editor.select_all(&SelectAll, window, cx);
        });
        self.query_editor.focus_handle(cx).focus(window, cx);
    }

    fn search_on_type(&mut self, cx: &mut Context<Self>) {
        self.results_are_outdated = true;
        if self.query(cx).is_empty() || EditorSettings::get_global(cx).search.search_on_type {
            self.search(SEARCH_ON_TYPE_DELAY, cx);
        }
    }

    /// Someone who names an ignored folder, such as node_modules, wants to search in it.
    fn update_ignored_by_itself(&mut self, cx: &mut Context<Self>) {
        let include = self.include_editor.read(cx).text(cx);
        let includes_ignored = includes_ignored_folder(&include, self.project.read(cx), cx);
        if includes_ignored && !self.options.contains(SearchOptions::INCLUDE_IGNORED) {
            self.options.insert(SearchOptions::INCLUDE_IGNORED);
            self.included_ignored_by_itself = true;
        } else if !includes_ignored && self.included_ignored_by_itself {
            self.options.remove(SearchOptions::INCLUDE_IGNORED);
            self.included_ignored_by_itself = false;
        }
        cx.notify();
    }

    fn toggle_option(&mut self, option: SearchOptions, cx: &mut Context<Self>) {
        self.options.toggle(option);
        if option == SearchOptions::INCLUDE_IGNORED {
            self.included_ignored_by_itself = false;
        }
        self.search(Duration::ZERO, cx);
    }

    fn path_matcher(&self, editor: &Entity<Editor>, cx: &App) -> Result<PathMatcher> {
        let text = editor.read(cx).text(cx);
        let patterns = split_glob_patterns(&text, self.project.read(cx).path_style(cx))
            .into_iter()
            .map(str::trim)
            .filter(|pattern| !pattern.is_empty())
            .collect::<Vec<_>>();
        Ok(PathMatcher::new(
            &patterns,
            self.project.read(cx).path_style(cx),
        )?)
    }

    fn build_query(&self, buffers: Option<Vec<Entity<Buffer>>>, cx: &App) -> Result<SearchQuery> {
        // With several projects in one window, the patterns start with the project's name.
        let match_full_paths = self.project.read(cx).visible_worktrees(cx).count() > 1;
        self.options.build_query(
            self.query(cx),
            self.path_matcher(&self.include_editor, cx)?,
            self.path_matcher(&self.exclude_editor, cx)?,
            match_full_paths,
            buffers,
        )
    }

    /// `None` to search all files.
    fn buffers_to_search(&self, cx: &mut Context<Self>) -> Option<Task<Vec<Entity<Buffer>>>> {
        let open_buffers = self.open_only.then(|| {
            self.workspace
                .read_with(cx, |workspace, cx| {
                    workspace
                        .items_of_type::<Editor>(cx)
                        .filter_map(|editor| editor.read(cx).buffer().read(cx).as_singleton())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        });
        if !self.changed_only {
            return open_buffers.map(Task::ready);
        }
        let changed_paths = self
            .project
            .read(cx)
            .repositories(cx)
            .values()
            .flat_map(|repository| {
                let repository = repository.read(cx);
                repository
                    .cached_status()
                    .filter(|entry| !entry.status.is_deleted())
                    .filter_map(|entry| repository.repo_path_to_project_path(&entry.repo_path, cx))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        let changed_buffers = self.project.update(cx, |project, cx| {
            changed_paths
                .into_iter()
                .map(|path| project.open_buffer(path, cx))
                .collect::<Vec<_>>()
        });
        Some(cx.background_spawn(async move {
            // Photos and other files without text can't be opened, or searched.
            let mut buffers = futures::future::join_all(changed_buffers)
                .await
                .into_iter()
                .filter_map(|buffer| buffer.ok())
                .collect::<Vec<_>>();
            if let Some(open_buffers) = open_buffers {
                buffers.retain(|buffer| open_buffers.contains(buffer));
            }
            buffers
        }))
    }

    fn search(&mut self, delay: Duration, cx: &mut Context<Self>) {
        self.query_error = None;
        self.replace_message = None;
        if self.query(cx).is_empty() {
            self.search_task = None;
            self.state = SearchState::Idle;
            self.clear_results();
            self.results_query = None;
            self.update_rows(cx);
            return;
        }
        // Tells about a mistake in the query before anything is searched.
        if let Err(error) = self.build_query(None, cx) {
            self.search_task = None;
            self.query_error = Some(error.to_string().into());
            cx.notify();
            return;
        }
        self.state = SearchState::Searching;
        self.search_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let Ok(buffers) = this.update(cx, |this, cx| this.buffers_to_search(cx)) else {
                return;
            };
            let buffers = match buffers {
                Some(buffers) => Some(buffers.await),
                None => None,
            };
            let Ok(Some((query, results))) = this.update(cx, |this, cx| {
                let query = this.build_query(buffers, cx).log_err()?;
                this.results_are_outdated = false;
                let results = this
                    .project
                    .update(cx, |project, cx| project.search(query.clone(), cx));
                Some((query, results))
            }) else {
                return;
            };
            let _search = results.task_handle;
            let mut batches = std::pin::pin!(results.rx.ready_chunks(RESULTS_BATCH_SIZE));
            let mut is_first = true;
            let mut limit_reached = false;
            while let Some(batch) = batches.next().await {
                let is_alive = this.update(cx, |this, cx| {
                    // The old results stay until there are new ones, so the list doesn't flicker.
                    if std::mem::take(&mut is_first) {
                        this.clear_results();
                        this.results_query = Some(query.clone());
                        this.update_replacement(cx);
                    }
                    limit_reached |= this.add_results(batch, cx);
                    this.update_rows(cx);
                });
                if is_alive.is_err() || limit_reached {
                    break;
                }
            }
            this.update(cx, |this, cx| {
                if is_first {
                    this.clear_results();
                    this.results_query = None;
                }
                this.state = SearchState::Done { limit_reached };
                this.update_rows(cx);
            })
            .ok();
        }));
        cx.notify();
    }

    fn clear_results(&mut self) {
        self.files.clear();
        self.match_count = 0;
        self.file_choices.clear();
        self.closed_folders.clear();
    }

    /// Returns whether there are too many results to show them all.
    fn add_results(&mut self, results: Vec<SearchResult>, cx: &App) -> bool {
        for result in results {
            match result {
                SearchResult::Buffer { buffer, mut ranges } => {
                    let Some(path) = buffer.read(cx).project_path(cx) else {
                        continue;
                    };
                    let room = Search::MAX_SEARCH_RESULT_RANGES.saturating_sub(self.match_count);
                    let is_too_many = ranges.len() > room;
                    ranges.truncate(room);
                    if !ranges.is_empty() {
                        self.match_count += ranges.len();
                        self.files.push(FileMatches {
                            path,
                            found_in: buffer.read(cx).snapshot(),
                            buffer,
                            ranges,
                        });
                    }
                    if is_too_many {
                        return true;
                    }
                }
                SearchResult::LimitReached => return true,
                SearchResult::WaitingForScan | SearchResult::Searching => {}
            }
        }
        false
    }

    fn is_file_open(&self, file: &FileMatches) -> bool {
        self.file_choices
            .get(&file.path)
            .copied()
            .unwrap_or(file.ranges.len() <= MAX_MATCHES_SHOWN_AT_FIRST)
    }

    fn update_rows(&mut self, cx: &mut Context<Self>) {
        let files = self
            .files
            .iter()
            .map(|file| FileSummary {
                path: &file.path,
                open_matches: if self.is_file_open(file) {
                    file.ranges.len()
                } else {
                    0
                },
            })
            .collect::<Vec<_>>();
        self.rows = if self.shows_tree {
            tree_rows(&files, &self.closed_folders)
        } else {
            list_rows(&files)
        };
        if self.selected_index().is_none() {
            self.selection = None;
        }
        cx.notify();
    }

    fn row_id(&self, row: &Row) -> Option<RowId> {
        Some(match row {
            Row::Folder { key, .. } => RowId::Folder(key.clone()),
            Row::File { file, .. } => RowId::File(self.files.get(*file)?.path.clone()),
            Row::Match { file, index, .. } => {
                let file = self.files.get(*file)?;
                RowId::Match(file.path.clone(), file.ranges.get(*index)?.clone())
            }
        })
    }

    fn selected_index(&self) -> Option<usize> {
        let selection = self.selection.as_ref()?;
        self.rows
            .iter()
            .position(|row| self.row_id(row).as_ref() == Some(selection))
    }

    fn select_index(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(id) = self.rows.get(index).and_then(|row| self.row_id(row)) {
            self.selection = Some(id);
            self.scroll_handle
                .scroll_to_item(index, ScrollStrategy::Nearest);
            cx.notify();
        }
    }

    /// Moves to another row, and shows it if it is a match.
    fn move_selection(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.select_index(index, cx);
        self.focus_handle.focus(window, cx);
        if let Some(Row::Match { file, index, .. }) = self.rows.get(index).cloned() {
            self.open_match(file, index, false, window, cx);
        }
    }

    fn select_next(&mut self, _: &SelectNext, window: &mut Window, cx: &mut Context<Self>) {
        let index = self.selected_index().map_or(0, |index| index + 1);
        self.move_selection(index, window, cx);
    }

    fn select_previous(&mut self, _: &SelectPrevious, window: &mut Window, cx: &mut Context<Self>) {
        match self.selected_index() {
            Some(0) | None => self.focus_query(window, cx),
            Some(index) => self.move_selection(index - 1, window, cx),
        }
    }

    fn select_first(&mut self, _: &SelectFirst, window: &mut Window, cx: &mut Context<Self>) {
        self.move_selection(0, window, cx);
    }

    fn select_last(&mut self, _: &SelectLast, window: &mut Window, cx: &mut Context<Self>) {
        self.move_selection(self.rows.len().saturating_sub(1), window, cx);
    }

    fn confirm(&mut self, _: &Confirm, window: &mut Window, cx: &mut Context<Self>) {
        if !self.focus_handle.is_focused(window) {
            self.remember_query(cx);
            // The rows are still those of the query before.
            if self.rows.is_empty()
                || self.results_are_outdated
                || matches!(self.state, SearchState::Searching)
            {
                self.search(Duration::ZERO, cx);
                return;
            }
            if let Some(first_match) = self
                .rows
                .iter()
                .position(|row| matches!(row, Row::Match { .. }))
            {
                self.move_selection(first_match, window, cx);
            }
            return;
        }
        let Some(row) = self
            .selected_index()
            .and_then(|index| self.rows.get(index))
            .cloned()
        else {
            return;
        };
        match row {
            Row::Match { file, index, .. } => self.open_match(file, index, true, window, cx),
            row => self.toggle_row(&row, cx),
        }
    }

    fn cancel(&mut self, _: &Cancel, window: &mut Window, cx: &mut Context<Self>) {
        self.workspace
            .update(cx, |workspace, cx| {
                let pane = workspace.active_pane().focus_handle(cx);
                window.focus(&pane, cx);
            })
            .log_err();
    }

    fn remember_query(&mut self, cx: &mut Context<Self>) {
        let query = self.query(cx);
        if query.is_empty() {
            return;
        }
        let cursor = &mut self.history_cursor;
        self.project.update(cx, |project, _| {
            project
                .search_history_mut(SearchInputKind::Query)
                .add(cursor, query);
        });
    }

    fn previous_query(
        &mut self,
        _: &PreviousHistoryQuery,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let can_navigate =
            should_navigate_history(&self.query_editor, HistoryNavigationDirection::Previous, cx);
        if !self.query_editor.focus_handle(cx).is_focused(window) || !can_navigate {
            cx.propagate();
            return;
        }
        let current = self.query(cx);
        let cursor = &mut self.history_cursor;
        let query = self.project.update(cx, |project, _| {
            project
                .search_history_mut(SearchInputKind::Query)
                .previous(cursor, &current)
                .map(str::to_string)
        });
        if let Some(query) = query {
            self.set_query(&query, window, cx);
            self.search(Duration::ZERO, cx);
        }
    }

    /// After the newest query, goes on to the results.
    fn next_query(&mut self, _: &NextHistoryQuery, window: &mut Window, cx: &mut Context<Self>) {
        if self.query_editor.focus_handle(cx).is_focused(window) {
            let cursor = &mut self.history_cursor;
            let query = self.project.update(cx, |project, _| {
                project
                    .search_history_mut(SearchInputKind::Query)
                    .next(cursor)
                    .map(str::to_string)
            });
            if let Some(query) = query {
                self.set_query(&query, window, cx);
                self.search(Duration::ZERO, cx);
                return;
            }
        }
        if self.rows.is_empty() {
            cx.propagate();
        } else {
            self.select_index(self.selected_index().unwrap_or(0), cx);
            self.focus_handle.focus(window, cx);
        }
    }

    fn cycle_fields(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let mut handles = vec![self.query_editor.focus_handle(cx)];
        if self.shows_replace {
            handles.push(self.replace_editor.focus_handle(cx));
        }
        if self.shows_filters {
            handles.push(self.include_editor.focus_handle(cx));
            handles.push(self.exclude_editor.focus_handle(cx));
        }
        if !self.rows.is_empty() {
            handles.push(self.focus_handle.clone());
        }
        let current = handles
            .iter()
            .position(|handle| handle.is_focused(window))
            .unwrap_or(0);
        let next = if forward {
            current + 1
        } else {
            current + handles.len() - 1
        } % handles.len();
        if let Some(handle) = handles.get(next) {
            handle.focus(window, cx);
        }
        if self.focus_handle.is_focused(window) && self.selected_index().is_none() {
            self.select_index(0, cx);
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn set_row_open(&mut self, row: &Row, is_open: bool, cx: &mut Context<Self>) {
        match row {
            Row::Folder { key, .. } => {
                if is_open {
                    self.closed_folders.remove(key);
                } else {
                    self.closed_folders.insert(key.clone());
                }
            }
            Row::File { file, .. } | Row::Match { file, .. } => {
                let Some(path) = self.files.get(*file).map(|file| file.path.clone()) else {
                    return;
                };
                if !is_open {
                    self.selection = Some(RowId::File(path.clone()));
                }
                self.file_choices.insert(path, is_open);
            }
        }
        self.update_rows(cx);
    }

    fn is_row_open(&self, row: &Row) -> bool {
        match row {
            Row::Folder { key, .. } => !self.closed_folders.contains(key),
            Row::File { file, .. } | Row::Match { file, .. } => self
                .files
                .get(*file)
                .is_some_and(|file| self.is_file_open(file)),
        }
    }

    fn toggle_row(&mut self, row: &Row, cx: &mut Context<Self>) {
        self.set_row_open(row, !self.is_row_open(row), cx);
    }

    fn set_selected_open(&mut self, is_open: bool, cx: &mut Context<Self>) {
        if let Some(row) = self
            .selected_index()
            .and_then(|index| self.rows.get(index))
            .cloned()
        {
            self.set_row_open(&row, is_open, cx);
        }
    }

    fn toggle_all_files(&mut self, cx: &mut Context<Self>) {
        let is_open = !self.files.iter().any(|file| self.is_file_open(file));
        self.closed_folders.clear();
        self.file_choices = self
            .files
            .iter()
            .map(|file| (file.path.clone(), is_open))
            .collect();
        self.update_rows(cx);
    }

    /// Hidden results come back with the next search.
    fn hide_row(&mut self, row: &Row, cx: &mut Context<Self>) {
        // The row that takes its place is selected next.
        let index = self.selected_index();
        match row {
            Row::Folder { key, .. } => {
                let (worktree_id, folder) = key;
                self.files.retain(|file| {
                    file.path.worktree_id != *worktree_id || !file.path.path.starts_with(folder)
                });
            }
            Row::File { file, .. } => {
                if *file < self.files.len() {
                    self.files.remove(*file);
                }
            }
            Row::Match { file, index, .. } => {
                if let Some(matches) = self.files.get_mut(*file)
                    && *index < matches.ranges.len()
                {
                    matches.ranges.remove(*index);
                    if matches.ranges.is_empty() {
                        self.files.remove(*file);
                    }
                }
            }
        }
        self.update_after_removing(index, cx);
    }

    fn update_after_removing(&mut self, selected_index: Option<usize>, cx: &mut Context<Self>) {
        self.match_count = self.files.iter().map(|file| file.ranges.len()).sum();
        self.update_rows(cx);
        if self.selection.is_none()
            && let Some(index) = selected_index
        {
            self.select_index(index.min(self.rows.len().saturating_sub(1)), cx);
        }
    }

    fn toggle_replace(&mut self, _: &ToggleReplace, window: &mut Window, cx: &mut Context<Self>) {
        self.shows_replace = !self.shows_replace;
        if self.shows_replace {
            self.replace_editor.focus_handle(cx).focus(window, cx);
        } else if self.replace_editor.focus_handle(cx).is_focused(window) {
            self.focus_query(window, cx);
        }
        cx.notify();
    }

    fn update_replacement(&mut self, cx: &mut Context<Self>) {
        let replacement = self.replace_editor.read(cx).text(cx);
        self.results_query = self
            .results_query
            .take()
            .map(|query| query.with_replacement(replacement));
        cx.notify();
    }

    /// Only finished results of the query on screen can be replaced.
    fn can_replace(&self) -> bool {
        self.shows_replace
            && !self.files.is_empty()
            && !self.results_are_outdated
            && self.query_error.is_none()
            && matches!(self.state, SearchState::Done { .. })
    }

    /// Buffers in a tab, where a change can be undone.
    fn buffers_in_tabs(&self, cx: &App) -> HashSet<Entity<Buffer>> {
        self.workspace
            .read_with(cx, |workspace, cx| {
                workspace
                    .items(cx)
                    .filter_map(|item| item.act_as::<Editor>(cx))
                    .flat_map(|editor| editor.read(cx).buffer().read(cx).all_buffers())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn replace_selected(&mut self, _: &ReplaceNext, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(row) = self
            .selected_index()
            .and_then(|index| self.rows.get(index))
            .cloned()
        {
            self.replace_row(&row, cx);
        }
    }

    fn replace_row(&mut self, row: &Row, cx: &mut Context<Self>) {
        match row {
            // Replacing in many files at once asks first, which only Replace All does.
            Row::Folder { .. } => {}
            Row::File { file, .. } => {
                if let Some(matches) = self.files.get(*file) {
                    self.replace_matches(vec![(*file, 0..matches.ranges.len())], cx);
                }
            }
            Row::Match { file, index, .. } => {
                self.replace_matches(vec![(*file, *index..*index + 1)], cx);
            }
        }
    }

    fn replace_all(&mut self, _: &ReplaceAll, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_replace() {
            return;
        }
        let in_tabs = self.buffers_in_tabs(cx);
        let saved_count = self
            .files
            .iter()
            .filter(|file| !in_tabs.contains(&file.buffer))
            .count();
        let mut detail = match saved_count {
            0 => "All of these files are open. They stay unsaved, so you can undo.".to_string(),
            count => format!(
                "{} not open and will be saved right away. Open files stay unsaved, so you can undo there.",
                if count == 1 {
                    "1 file is".to_string()
                } else {
                    format!("{count} files are")
                }
            ),
        };
        if matches!(
            self.state,
            SearchState::Done {
                limit_reached: true
            }
        ) {
            detail.push_str(" There are more results than the list shows. Those stay as they are.");
        }
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("Replace {}?", self.count_results()),
            Some(&detail),
            &["Replace", "Cancel"],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if answer.await != Ok(0) {
                return anyhow::Ok(());
            }
            this.update(cx, |this, cx| {
                let targets = this
                    .files
                    .iter()
                    .enumerate()
                    .map(|(index, file)| (index, 0..file.ranges.len()))
                    .collect();
                this.replace_matches(targets, cx);
            })
        })
        .detach_and_log_err(cx);
    }

    /// Replaces matches, each given as a file and the positions of its matches.
    fn replace_matches(&mut self, targets: Vec<(usize, Range<usize>)>, cx: &mut Context<Self>) {
        if !self.can_replace() {
            return;
        }
        let Some(query) = self.results_query.clone() else {
            return;
        };
        let selected_index = self.selected_index();
        let in_tabs = self.buffers_in_tabs(cx);
        let mut replaced_count = 0;
        let mut skipped_count = 0;
        let mut buffers_to_save = Vec::new();
        for (file, indexes) in targets {
            let Some(file) = self.files.get_mut(file) else {
                continue;
            };
            let buffer = file.buffer.read(cx);
            // Saving a file that also changed on disk would undo that other change.
            let can_edit = !buffer.read_only() && !buffer.has_conflict();
            let snapshot = buffer.snapshot();
            let mut context = LineContext::default();
            let mut edits: Vec<(Range<usize>, Arc<str>)> = Vec::new();
            let mut replaced = HashSet::default();
            for index in indexes {
                let Some(range) = file.ranges.get(index) else {
                    continue;
                };
                let replacement = (can_edit && file.is_unchanged(range, &snapshot))
                    .then(|| context.replacement(&query, range, &snapshot))
                    .flatten();
                if let Some(replacement) = replacement {
                    let range = range.start.to_offset(&snapshot)..range.end.to_offset(&snapshot);
                    edits.push((range, replacement.into()));
                    replaced.insert(index);
                } else {
                    skipped_count += 1;
                }
            }
            if edits.is_empty() {
                continue;
            }
            replaced_count += edits.len();
            file.buffer.update(cx, |buffer, cx| {
                // One undo step of its own, apart from what was typed just before.
                buffer.finalize_last_transaction();
                buffer.start_transaction();
                buffer.edit(edits, None, cx);
                buffer.end_transaction(cx);
                buffer.finalize_last_transaction();
            });
            if !in_tabs.contains(&file.buffer) {
                buffers_to_save.push(file.buffer.clone());
            }
            let mut index = 0;
            file.ranges.retain(|_| {
                let stays = !replaced.contains(&index);
                index += 1;
                stays
            });
        }
        self.files.retain(|file| !file.ranges.is_empty());
        self.remember_query(cx);
        self.update_after_removing(selected_index, cx);

        let mut text = format!("Replaced {}.", count(replaced_count, "result", "results"));
        if skipped_count > 0 {
            text.push_str(&format!(
                " Left {} alone, because the file changed or can't be edited.",
                count(skipped_count, "result", "results")
            ));
        }
        self.replace_message = Some(ReplaceMessage {
            text: text.into(),
            is_error: false,
        });
        self.save(buffers_to_save, cx);
    }

    fn save(&mut self, buffers: Vec<Entity<Buffer>>, cx: &mut Context<Self>) {
        if buffers.is_empty() {
            return;
        }
        let project = self.project.clone();
        // Goes on without the panel, so that no file is left half done.
        cx.spawn(async move |this, cx| {
            let mut failed_count = 0;
            for batch in buffers.chunks(SAVE_BATCH_SIZE) {
                let saves = project.update(cx, |project, cx| {
                    batch
                        .iter()
                        .map(|buffer| project.save_buffer(buffer.clone(), cx))
                        .collect::<Vec<_>>()
                });
                failed_count += futures::future::join_all(saves)
                    .await
                    .into_iter()
                    .filter_map(|result| result.log_err().is_none().then_some(()))
                    .count();
            }
            if failed_count > 0 {
                this.update(cx, |this, cx| {
                    this.replace_message = Some(ReplaceMessage {
                        text: format!(
                            "{} couldn't be saved.",
                            count(failed_count, "file", "files")
                        )
                        .into(),
                        is_error: true,
                    });
                    cx.notify();
                })
                .log_err();
            }
        })
        .detach();
    }

    fn hide_selected(&mut self, _: &HideSelected, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(row) = self
            .selected_index()
            .and_then(|index| self.rows.get(index))
            .cloned()
        {
            self.hide_row(&row, cx);
        }
    }

    fn open_match(
        &mut self,
        file: usize,
        index: usize,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(file) = self.files.get(file) else {
            return;
        };
        let Some(range) = file.ranges.get(index) else {
            return;
        };
        let snapshot = file.buffer.read(cx).snapshot();
        let range = range.start.to_point(&snapshot)..range.end.to_point(&snapshot);
        let path = file.path.clone();
        self.remember_query(cx);
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let open = workspace.update(cx, |workspace, cx| {
            workspace.open_path_preview(path, None, focus, true, true, window, cx)
        });
        // Replaced by the next one, so that moving through results quickly ends on the last.
        self.open_task = Some(cx.spawn_in(window, async move |_, cx| {
            let Some(item) = open.await.log_err() else {
                return;
            };
            if let Some(editor) = item.downcast::<Editor>() {
                editor
                    .downgrade()
                    .update_in(cx, |editor, window, cx| {
                        editor.go_to_singleton_buffer_range(range, window, cx);
                    })
                    .log_err();
            }
        }));
    }

    fn has_filters(&self, cx: &App) -> bool {
        self.changed_only
            || self.open_only
            || self.options.contains(SearchOptions::INCLUDE_IGNORED)
            || [&self.include_editor, &self.exclude_editor]
                .into_iter()
                .any(|editor| !editor.read(cx).text(cx).is_empty())
    }

    fn render_header(&self, cx: &Context<Self>) -> impl IntoElement {
        let button = |id: &'static str, icon: IconName, label: &'static str| {
            IconButton::new(id, icon)
                .icon_size(IconSize::Small)
                .icon_color(Color::Muted)
                .aria_label(label)
        };
        h_flex()
            .flex_none()
            .pl_3()
            .pr_2()
            .py_1p5()
            .gap_1()
            .child(Label::new("Search").weight(FontWeight::SEMIBOLD))
            .child(div().flex_1())
            .child(
                button("search-filters", IconName::Filter, "Filters")
                    .toggle_state(self.shows_filters)
                    // Tells that results are missing because of a filter that isn't shown.
                    .when(self.has_filters(cx), |this| this.icon_color(Color::Accent))
                    .tooltip(|_, cx| Tooltip::for_action("Filters", &ToggleFilters, cx))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.shows_filters = !this.shows_filters;
                        cx.notify();
                    })),
            )
            .child(
                button("search-tree", IconName::ListTree, "Group by Folder")
                    .toggle_state(self.shows_tree)
                    .tooltip(|_, cx| Tooltip::for_action("Group by Folder", &ToggleTree, cx))
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_tree(cx))),
            )
            .child(
                button(
                    "search-collapse",
                    IconName::ListCollapse,
                    "Close or Open All",
                )
                .disabled(self.files.is_empty())
                .tooltip(|_, cx| Tooltip::for_action("Close or Open All", &ToggleAllFiles, cx))
                .on_click(cx.listener(|this, _, _, cx| this.toggle_all_files(cx))),
            )
    }

    fn toggle_tree(&mut self, cx: &mut Context<Self>) {
        self.shows_tree = !self.shows_tree;
        self.update_rows(cx);
    }

    fn render_field(
        &self,
        editor: &Entity<Editor>,
        window: &Window,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let colors = cx.theme().colors();
        let is_focused = editor.focus_handle(cx).is_focused(window);
        h_flex()
            .flex_1()
            .min_w_0()
            .h_8()
            .pl_2()
            .pr_1()
            .gap_1p5()
            .rounded_md()
            .border_1()
            .border_color(if is_focused {
                colors.border_focused
            } else {
                colors.border
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(render_text_input(editor, None, cx)),
            )
    }

    fn render_query(&self, window: &Window, cx: &Context<Self>) -> impl IntoElement {
        let options = [
            SearchOption::CaseSensitive,
            SearchOption::WholeWord,
            SearchOption::Regex,
        ];
        let field = self
            .render_field(&self.query_editor, window, cx)
            .children(options.map(|option| {
                IconButton::new(option.label(), option.icon())
                    .icon_size(IconSize::Small)
                    .icon_color(Color::Muted)
                    .aria_label(option.label())
                    .toggle_state(self.options.contains(option.as_options()))
                    .tooltip(move |_, cx| {
                        Tooltip::for_action(option.label(), option.to_toggle_action(), cx)
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_option(option.as_options(), cx);
                    }))
            }));
        let (icon, label) = if self.shows_replace {
            (IconName::ChevronDown, "Hide Replace")
        } else {
            (IconName::ChevronRight, "Show Replace")
        };
        h_flex()
            .flex_none()
            .pl_1()
            .pr_2()
            .child(
                h_flex().flex_none().w(FIELD_INDENT).child(
                    IconButton::new("search-toggle-replace", icon)
                        .icon_size(IconSize::XSmall)
                        .icon_color(Color::Muted)
                        .aria_label(label)
                        .tooltip(move |_, cx| Tooltip::for_action(label, &ToggleReplace, cx))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_replace(&ToggleReplace, window, cx);
                        })),
                ),
            )
            .child(field)
    }

    /// A field below the search field, in line with it.
    fn render_lower_field(
        &self,
        editor: &Entity<Editor>,
        button: Option<IconButton>,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        h_flex()
            .flex_none()
            .pl(FIELD_INDENT + px(4.))
            .pr_2()
            .child(self.render_field(editor, window, cx).children(button))
    }

    fn render_replace(&self, window: &Window, cx: &Context<Self>) -> impl IntoElement {
        let button = IconButton::new("search-replace-all", IconName::ReplaceAll)
            .icon_size(IconSize::Small)
            .icon_color(Color::Muted)
            .aria_label("Replace All")
            .disabled(!self.can_replace())
            .tooltip(|_, cx| Tooltip::for_action("Replace All", &ReplaceAll, cx))
            .on_click(cx.listener(|this, _, window, cx| {
                this.replace_all(&ReplaceAll, window, cx);
            }));
        div().flex_none().pt_1p5().child(self.render_lower_field(
            &self.replace_editor,
            Some(button),
            window,
            cx,
        ))
    }

    fn render_filters(&self, window: &Window, cx: &Context<Self>) -> impl IntoElement {
        let checkbox = |id: &'static str, label: &'static str, is_checked: bool| {
            Checkbox::new(id, ToggleState::from(is_checked))
                .fill()
                .label(label)
                .label_size(LabelSize::Small)
        };
        v_flex()
            .flex_none()
            .pt_1p5()
            .gap_1p5()
            .child(self.render_lower_field(&self.include_editor, None, window, cx))
            .child(self.render_lower_field(&self.exclude_editor, None, window, cx))
            .child(
                v_flex()
                    .pl(FIELD_INDENT + px(4.))
                    .pr_2()
                    .py_0p5()
                    .gap_1p5()
                    .child(
                        checkbox(
                            "search-ignored",
                            "Ignored files, like node_modules",
                            self.options.contains(SearchOptions::INCLUDE_IGNORED),
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_option(SearchOptions::INCLUDE_IGNORED, cx);
                        })),
                    )
                    .child(
                        checkbox("search-changed", "Changed files only", self.changed_only)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.changed_only = !this.changed_only;
                                this.search(Duration::ZERO, cx);
                            })),
                    )
                    .child(
                        checkbox("search-open", "Open files only", self.open_only).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.open_only = !this.open_only;
                                this.search(Duration::ZERO, cx);
                            }),
                        ),
                    ),
            )
    }

    fn count_results(&self) -> String {
        format!(
            "{} in {}",
            count(self.match_count, "result", "results"),
            count(self.files.len(), "file", "files")
        )
    }

    fn summary(&self) -> Option<SharedString> {
        let results = || self.count_results();
        Some(match &self.state {
            SearchState::Idle => return None,
            SearchState::Searching if self.files.is_empty() => "Searching…".into(),
            SearchState::Searching => format!("{}…", results()).into(),
            // What was replaced is said on a line of its own.
            SearchState::Done { .. } if self.files.is_empty() && self.replace_message.is_some() => {
                return None;
            }
            SearchState::Done { .. } if self.files.is_empty() => "No results".into(),
            SearchState::Done {
                limit_reached: true,
            } => format!("{}, and more. Search for something longer.", results()).into(),
            SearchState::Done { .. } => results().into(),
        })
    }

    fn render_row(&self, index: usize, cx: &Context<Self>) -> Option<AnyElement> {
        let row = self.rows.get(index)?;
        let colors = cx.theme().colors();
        let is_selected = self.selection.is_some() && self.row_id(row) == self.selection;
        let group = SharedString::from(format!("search-row-{index}"));
        let depth = match row {
            Row::Folder { depth, .. } | Row::File { depth, .. } | Row::Match { depth, .. } => {
                *depth
            }
        };
        let disclosure = |is_open: bool| {
            Icon::new(if is_open {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            })
            .size(IconSize::XSmall)
            .color(Color::Muted)
        };
        let hide_button = {
            let row = row.clone();
            IconButton::new(("search-hide", index), IconName::Close)
                .icon_size(IconSize::XSmall)
                .icon_color(Color::Muted)
                .aria_label("Hide")
                .tooltip(|_, cx| Tooltip::for_action("Hide", &HideSelected, cx))
                .on_click(cx.listener(move |this, _, _, cx| this.hide_row(&row, cx)))
        };
        let replace_button =
            (self.can_replace() && !matches!(row, Row::Folder { .. })).then(|| {
                let is_file = matches!(row, Row::File { .. });
                let (icon, label) = if is_file {
                    (IconName::ReplaceAll, "Replace in This File")
                } else {
                    (IconName::ReplaceNext, "Replace")
                };
                let row = row.clone();
                IconButton::new(("search-replace", index), icon)
                    .icon_size(IconSize::XSmall)
                    .icon_color(Color::Muted)
                    .aria_label(label)
                    .tooltip(move |_, cx| Tooltip::for_action(label, &ReplaceNext, cx))
                    .on_click(cx.listener(move |this, _, _, cx| this.replace_row(&row, cx)))
            });
        let base = h_flex()
            .id(("search-row", index))
            .group(group.clone())
            .relative()
            .h(ROW_HEIGHT)
            .w_full()
            .pr_2()
            .pl(px(8.) + INDENT * depth as f32)
            .gap_1p5()
            .overflow_hidden()
            .cursor_pointer()
            .hover(|style| style.bg(colors.ghost_element_hover))
            .when(is_selected, |this| this.bg(colors.ghost_element_selected));
        let trailing = |count: Option<usize>| {
            h_flex()
                .flex_none()
                .child(
                    h_flex()
                        .visible_on_hover(group.clone())
                        .children(replace_button)
                        .child(hide_button),
                )
                .children(count.map(|count| {
                    Label::new(count.to_string())
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                }))
        };

        let content = match row {
            Row::Folder { key, .. } => {
                let is_open = !self.closed_folders.contains(key);
                let name = key.1.file_name().unwrap_or_default().to_string();
                base.child(disclosure(is_open))
                    .child(
                        FileIcons::get_folder_icon(is_open, key.1.as_std_path(), cx)
                            .map(Icon::from_path)
                            .unwrap_or_else(|| Icon::new(IconName::Folder))
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Label::new(name).color(Color::Muted).truncate()),
                    )
                    .child(trailing(None))
            }
            Row::File { file, .. } => {
                let file = self.files.get(*file)?;
                let path = &file.path.path;
                let folder = path
                    .parent()
                    .filter(|_| !self.shows_tree)
                    .map(|folder| {
                        folder
                            .display(self.project.read(cx).path_style(cx))
                            .to_string()
                    })
                    .unwrap_or_default();
                base.child(disclosure(self.is_file_open(file)))
                    .child(
                        file_icon(path.as_std_path(), cx)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .child(
                        Label::new(path.file_name().unwrap_or_default().to_string()).single_line(),
                    )
                    .child(
                        div().flex_1().min_w_0().child(
                            Label::new(folder)
                                .size(LabelSize::Small)
                                .color(Color::Placeholder)
                                .truncate_start(),
                        ),
                    )
                    .child(trailing(Some(file.ranges.len())))
            }
            Row::Match { file, index, .. } => {
                let file = self.files.get(*file)?;
                let search_match = search_match(file, *index, cx)?;
                let replacement = self
                    .results_query
                    .as_ref()
                    .filter(|_| self.shows_replace)
                    .and_then(|query| {
                        let snapshot = file.buffer.read(cx).snapshot();
                        LineContext::default().replacement(
                            query,
                            &search_match.anchor_range,
                            &snapshot,
                        )
                    });
                base.child(
                    // Below the arrow of the file.
                    div()
                        .absolute()
                        .left(px(13.) + INDENT * depth.saturating_sub(1) as f32)
                        .top_0()
                        .h_full()
                        .w_px()
                        .bg(colors.border_variant),
                )
                .child(
                    h_flex().flex_none().w_8().justify_end().child(
                        Label::new(search_match.line_number.to_string())
                            .size(LabelSize::Small)
                            .color(Color::Placeholder),
                    ),
                )
                .child(div().flex_1().min_w_0().text_ui_sm(cx).truncate().child(
                    render_matched_line_with_replacement(&search_match, replacement.as_deref(), cx),
                ))
                .child(trailing(None))
            }
        };
        let row = row.clone();
        Some(
            content
                .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                    this.selection = this.row_id(&row);
                    match &row {
                        Row::Match { file, index, .. } => {
                            this.focus_handle.focus(window, cx);
                            this.open_match(*file, *index, event.click_count() > 1, window, cx);
                        }
                        row => {
                            this.focus_handle.focus(window, cx);
                            this.toggle_row(row, cx);
                        }
                    }
                    cx.notify();
                }))
                .into_any_element(),
        )
    }
}

fn count(count: usize, one: &str, many: &str) -> String {
    match count {
        1 => format!("1 {one}"),
        count => format!("{count} {many}"),
    }
}

/// The lines around a match, which a regular expression can look at. Kept for the next match,
/// because a file can have thousands of them on one line.
#[derive(Default)]
struct LineContext {
    lines: Option<(Range<usize>, String)>,
}

impl LineContext {
    fn replacement(
        &mut self,
        query: &SearchQuery,
        range: &Range<Anchor>,
        snapshot: &BufferSnapshot,
    ) -> Option<String> {
        if !query.replacement_requires_context() {
            return query.replacement().map(str::to_string);
        }
        let start = range.start.to_offset(snapshot);
        let end = range.end.to_offset(snapshot);
        let end_row = range.end.to_point(snapshot).row;
        let lines_start = Point::new(range.start.to_point(snapshot).row, 0).to_offset(snapshot);
        let lines_end = Point::new(end_row, snapshot.line_len(end_row)).to_offset(snapshot);
        let lines = lines_start..lines_end;
        if self.lines.as_ref().is_none_or(|(known, _)| *known != lines) {
            let text = snapshot.text_for_range(lines.clone()).collect();
            self.lines = Some((lines, text));
        }
        let (_, text) = self.lines.as_ref()?;
        query
            .replacement_for(text, start - lines_start..end - lines_start)
            .map(|replacement| replacement.into_owned())
    }
}

fn file_icon(path: &Path, cx: &App) -> Icon {
    FileIcons::get_icon(path, cx)
        .map(Icon::from_path)
        .unwrap_or_else(|| Icon::new(IconName::File))
}

/// Where the match is now, because the file can change after the search.
fn search_match(file: &FileMatches, index: usize, cx: &App) -> Option<SearchMatch> {
    let anchor_range = file.ranges.get(index)?.clone();
    let snapshot = file.buffer.read(cx).snapshot();
    let start = anchor_range.start.to_point(&snapshot);
    Some(SearchMatch {
        path: file.path.clone(),
        buffer: file.buffer.clone(),
        range: anchor_range.start.to_offset(&snapshot)..anchor_range.end.to_offset(&snapshot),
        anchor_range,
        match_start_byte_column: start.column,
        line_number: start.row + 1,
    })
}

/// Whether one of the patterns starts with a folder that git ignores.
fn includes_ignored_folder(include: &str, project: &Project, cx: &App) -> bool {
    let path_style = project.path_style(cx);
    split_glob_patterns(include, path_style)
        .into_iter()
        .any(|pattern| {
            let folder = literal_folder(pattern.trim(), path_style);
            if folder.is_empty() {
                return false;
            }
            project.visible_worktrees(cx).any(|worktree| {
                let worktree = worktree.read(cx);
                let mut candidates = vec![folder.as_str()];
                // With several projects in one window, the pattern starts with the project's name.
                if let Some(rest) = folder
                    .strip_prefix(worktree.root_name_str())
                    .and_then(|rest| rest.strip_prefix('/'))
                {
                    candidates.push(rest);
                }
                candidates.into_iter().any(|folder| {
                    RelPath::from_unix_str(folder).is_ok_and(|folder| {
                        // Ignored folders are not loaded, so what is in them isn't known yet.
                        folder.ancestors().any(|folder| {
                            worktree
                                .entry_for_path(folder)
                                .is_some_and(|entry| entry.is_ignored)
                        })
                    })
                })
            })
        })
}

/// Splits at commas, but not at those inside braces.
fn split_glob_patterns(text: &str, path_style: PathStyle) -> Vec<&str> {
    let mut patterns = Vec::new();
    let mut pattern_start = 0;
    let mut brace_depth: usize = 0;
    let mut escaped = false;

    for (index, character) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match character {
            '\\' if path_style.is_posix() => escaped = true,
            '{' => brace_depth += 1,
            '}' => brace_depth = brace_depth.saturating_sub(1),
            ',' if brace_depth == 0 => {
                patterns.push(&text[pattern_start..index]);
                pattern_start = index + 1;
            }
            _ => {}
        }
    }
    patterns.push(&text[pattern_start..]);
    patterns
}

/// The folders at the start of a pattern, up to the first one with a wildcard.
fn literal_folder(pattern: &str, path_style: PathStyle) -> String {
    // A backslash separates folders on Windows, and escapes the next character elsewhere.
    let separators: &[char] = if path_style.is_posix() {
        &['/']
    } else {
        &['/', '\\']
    };
    pattern
        .split(separators)
        .skip_while(|part| *part == ".")
        .take_while(|part| !part.contains(['*', '?', '[', '{', '!']))
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("/")
}

struct FileSummary<'a> {
    path: &'a ProjectPath,
    /// Zero while the file is closed.
    open_matches: usize,
}

fn push_file(rows: &mut Vec<Row>, file: usize, summary: &FileSummary, depth: usize) {
    rows.push(Row::File { file, depth });
    rows.extend((0..summary.open_matches).map(|index| Row::Match {
        file,
        index,
        depth: depth + 1,
    }));
}

fn list_rows(files: &[FileSummary]) -> Vec<Row> {
    let mut rows = Vec::new();
    for (index, file) in files.iter().enumerate() {
        push_file(&mut rows, index, file, 0);
    }
    rows
}

/// Compares paths so that a folder's own folders come before its files.
fn compare_in_tree(left: &RelPath, right: &RelPath) -> Ordering {
    let mut left = left.components().peekable();
    let mut right = right.components().peekable();
    loop {
        let (left_part, right_part) = match (left.next(), right.next()) {
            (Some(left_part), Some(right_part)) => (left_part, right_part),
            (left_part, right_part) => return left_part.is_some().cmp(&right_part.is_some()),
        };
        let is_left_file = left.peek().is_none();
        let is_right_file = right.peek().is_none();
        let ordering = is_left_file
            .cmp(&is_right_file)
            .then_with(|| left_part.to_lowercase().cmp(&right_part.to_lowercase()))
            .then_with(|| left_part.cmp(right_part));
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
}

fn tree_rows(files: &[FileSummary], closed_folders: &HashSet<FolderKey>) -> Vec<Row> {
    let mut order = (0..files.len()).collect::<Vec<_>>();
    order.sort_by(|left, right| {
        let (left, right) = (files[*left].path, files[*right].path);
        left.worktree_id
            .cmp(&right.worktree_id)
            .then_with(|| compare_in_tree(&left.path, &right.path))
    });

    let mut rows = Vec::new();
    let mut open_folders: Vec<FolderKey> = Vec::new();
    for index in order {
        let file = &files[index];
        let mut folders = file
            .path
            .path
            .ancestors()
            .skip(1)
            .filter(|folder| !folder.is_empty())
            .map(|folder| (file.path.worktree_id, Arc::<RelPath>::from(folder)))
            .collect::<Vec<_>>();
        folders.reverse();

        let shared = open_folders
            .iter()
            .zip(&folders)
            .take_while(|(open, folder)| open == folder)
            .count();
        open_folders.truncate(shared);
        let mut is_hidden = open_folders
            .iter()
            .any(|folder| closed_folders.contains(folder));
        for folder in folders.into_iter().skip(shared) {
            if !is_hidden {
                rows.push(Row::Folder {
                    key: folder.clone(),
                    depth: open_folders.len(),
                });
            }
            is_hidden |= closed_folders.contains(&folder);
            open_folders.push(folder);
        }
        if !is_hidden {
            push_file(&mut rows, index, file, open_folders.len());
        }
    }
    rows
}

impl Focusable for SearchPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<PanelEvent> for SearchPanel {}

impl Panel for SearchPanel {
    fn persistent_name() -> &'static str {
        PANEL_KEY
    }

    fn panel_key() -> &'static str {
        PANEL_KEY
    }

    fn activation_focus_handle(&self, cx: &App) -> FocusHandle {
        self.query_editor.focus_handle(cx)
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

    fn icon(&self, _: &Window, cx: &App) -> Option<IconName> {
        EditorSettings::get_global(cx)
            .search
            .button
            .then_some(SEARCH_ICON)
    }

    fn hide_button_setting(&self, _: &App) -> Option<HideStatusItem> {
        Some(HideStatusItem::new(|settings| {
            settings.editor.search.get_or_insert_default().button = Some(false);
        }))
    }

    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some("Search Panel")
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }

    fn activation_priority(&self) -> u32 {
        7
    }
}

impl Render for SearchPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_in_results = self.focus_handle.is_focused(window);
        let mut key_context = gpui::KeyContext::new_with_defaults(cx.platform_info().os);
        key_context.add(PANEL_KEY);
        key_context.add("menu");
        if is_in_results {
            key_context.add("results");
        }
        let error = self.query_error.clone();
        let summary = self.summary().filter(|_| error.is_none());

        v_flex()
            .id("search-panel")
            .key_context(key_context)
            .track_focus(&self.focus_handle)
            .capture_action(cx.listener(|this, _: &Tab, window, cx| {
                this.cycle_fields(true, window, cx);
            }))
            .capture_action(cx.listener(|this, _: &Backtab, window, cx| {
                this.cycle_fields(false, window, cx);
            }))
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::select_first))
            .on_action(cx.listener(Self::select_last))
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::previous_query))
            .on_action(cx.listener(Self::next_query))
            .on_action(cx.listener(Self::hide_selected))
            .on_action(cx.listener(Self::toggle_replace))
            .on_action(cx.listener(Self::replace_selected))
            .on_action(cx.listener(Self::replace_all))
            .on_action(cx.listener(|this, _: &ToggleFilters, _, cx| {
                this.shows_filters = !this.shows_filters;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToggleTree, _, cx| this.toggle_tree(cx)))
            .on_action(cx.listener(|this, _: &ToggleAllFiles, _, cx| this.toggle_all_files(cx)))
            .on_action(cx.listener(|this, _: &ExpandSelected, _, cx| {
                this.set_selected_open(true, cx);
            }))
            .on_action(cx.listener(|this, _: &CollapseSelected, _, cx| {
                this.set_selected_open(false, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleCaseSensitive, _, cx| {
                this.toggle_option(SearchOptions::CASE_SENSITIVE, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleWholeWord, _, cx| {
                this.toggle_option(SearchOptions::WHOLE_WORD, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleRegex, _, cx| {
                this.toggle_option(SearchOptions::REGEX, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleIncludeIgnored, _, cx| {
                this.toggle_option(SearchOptions::INCLUDE_IGNORED, cx);
            }))
            .size_full()
            .overflow_hidden()
            .bg(cx.theme().colors().panel_background)
            .child(self.render_header(cx))
            .child(self.render_query(window, cx))
            .when(self.shows_replace, |this| {
                this.child(self.render_replace(window, cx))
            })
            .when(self.shows_filters, |this| {
                this.child(self.render_filters(window, cx))
            })
            .children(self.replace_message.as_ref().map(|message| {
                div().flex_none().px_3().pt_1p5().child(
                    Label::new(message.text.clone())
                        .size(LabelSize::Small)
                        .color(if message.is_error {
                            Color::Error
                        } else {
                            Color::Default
                        }),
                )
            }))
            .children(error.map(|error| {
                div()
                    .flex_none()
                    .px_3()
                    .py_1p5()
                    .child(Label::new(error).size(LabelSize::Small).color(Color::Error))
            }))
            .children(summary.map(|summary| {
                div().flex_none().px_3().py_1p5().child(
                    Label::new(summary)
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            }))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .child(
                        uniform_list(
                            "search-results",
                            self.rows.len(),
                            cx.processor(|this, range: Range<usize>, _, cx| {
                                range
                                    .filter_map(|index| this.render_row(index, cx))
                                    .collect::<Vec<_>>()
                            }),
                        )
                        .track_scroll(&self.scroll_handle)
                        .size_full(),
                    )
                    .vertical_scrollbar_beside(&self.scroll_handle, window, cx),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};
    use project::FakeFs;
    use serde_json::json;
    use settings::SettingsStore;
    use util::{path, rel_path::rel_path};
    use workspace::MultiWorkspace;

    fn paths(paths: &[&str]) -> Vec<ProjectPath> {
        paths
            .iter()
            .map(|path| ProjectPath {
                worktree_id: WorktreeId::from_usize(0),
                path: rel_path(path).into(),
            })
            .collect()
    }

    fn describe(rows: &[Row], paths: &[ProjectPath]) -> Vec<String> {
        rows.iter()
            .map(|row| match row {
                Row::Folder { key, depth } => {
                    format!("{}{}/", "  ".repeat(*depth), key.1.as_unix_str())
                }
                Row::File { file, depth } => {
                    format!("{}{}", "  ".repeat(*depth), paths[*file].path.as_unix_str())
                }
                Row::Match { index, depth, .. } => format!("{}#{index}", "  ".repeat(*depth)),
            })
            .collect()
    }

    #[test]
    fn test_rows_as_list_and_tree() {
        let paths = paths(&["README.md", "src/lib/b.ts", "src/a.ts", "src/lib/A.ts"]);
        let files = paths
            .iter()
            .enumerate()
            .map(|(index, path)| FileSummary {
                path,
                open_matches: usize::from(index == 2) * 2,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            describe(&list_rows(&files), &paths),
            [
                "README.md",
                "src/lib/b.ts",
                "src/a.ts",
                "  #0",
                "  #1",
                "src/lib/A.ts"
            ]
        );
        assert_eq!(
            describe(&tree_rows(&files, &HashSet::default()), &paths),
            [
                "src/",
                "  src/lib/",
                "    src/lib/A.ts",
                "    src/lib/b.ts",
                "  src/a.ts",
                "    #0",
                "    #1",
                "README.md",
            ]
        );
        let closed = HashSet::from_iter([(WorktreeId::from_usize(0), rel_path("src/lib").into())]);
        assert_eq!(
            describe(&tree_rows(&files, &closed), &paths),
            [
                "src/",
                "  src/lib/",
                "  src/a.ts",
                "    #0",
                "    #1",
                "README.md"
            ]
        );
    }

    #[test]
    fn test_split_glob_patterns_with_backslashes_on_windows() {
        assert_eq!(
            super::split_glob_patterns(r"dist\,src\{a,b}", PathStyle::Windows),
            vec![r"dist\", r"src\{a,b}"]
        );
    }

    #[test]
    fn test_split_glob_patterns() {
        let split_glob_patterns =
            |text: &'static str| super::split_glob_patterns(text, PathStyle::Unix);
        assert_eq!(split_glob_patterns("a,b,c"), vec!["a", "b", "c"]);
        assert_eq!(split_glob_patterns("a, b, c"), vec!["a", " b", " c"]);
        assert_eq!(
            split_glob_patterns("src/{a,b}/**/*.rs"),
            vec!["src/{a,b}/**/*.rs"]
        );
        assert_eq!(
            split_glob_patterns("src/{a,b}/*.rs, tests/**/*.rs"),
            vec!["src/{a,b}/*.rs", " tests/**/*.rs"]
        );
        assert_eq!(split_glob_patterns("{a,b},{c,d}"), vec!["{a,b}", "{c,d}"]);
        assert_eq!(split_glob_patterns("{{a,b},{c,d}}"), vec!["{{a,b},{c,d}}"]);
        assert_eq!(split_glob_patterns(""), vec![""]);
        assert_eq!(split_glob_patterns("a"), vec!["a"]);
        // Escaped characters should not be treated as special
        assert_eq!(split_glob_patterns(r"a\,b,c"), vec![r"a\,b", "c"]);
        assert_eq!(split_glob_patterns(r"\{a,b\}"), vec![r"\{a", r"b\}"]);
        assert_eq!(split_glob_patterns(r"a\\,b"), vec![r"a\\", "b"]);
        assert_eq!(split_glob_patterns(r"a\\\,b"), vec![r"a\\\,b"]);
    }

    #[test]
    fn test_literal_folder_of_a_pattern() {
        for (pattern, expected) in [
            ("node_modules/@tanstack", "node_modules/@tanstack"),
            ("./dist/**/*.js", "dist"),
            ("*.ts", ""),
            ("src/{a,b}", "src"),
            ("node_modules/", "node_modules"),
        ] {
            assert_eq!(
                literal_folder(pattern, PathStyle::Unix),
                expected,
                "{pattern}"
            );
        }
        for (pattern, expected) in [
            (r"node_modules\@tanstack", "node_modules/@tanstack"),
            (r".\dist\**\*.js", "dist"),
            (r"src\ignored/*.ts", "src/ignored"),
        ] {
            assert_eq!(
                literal_folder(pattern, PathStyle::Windows),
                expected,
                "{pattern}"
            );
        }
    }

    async fn setup(cx: &mut TestAppContext) -> (Entity<SearchPanel>, &mut VisualTestContext) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            crate::init(cx);
        });
        let fs = FakeFs::new(cx.executor());
        let many = "total\n".repeat(MAX_MATCHES_SHOWN_AT_FIRST + 1);
        fs.insert_tree(
            path!("/shop"),
            json!({
                ".git": {},
                ".gitignore": "node_modules",
                "node_modules": { "money": { "index.js": "total in a package" } },
                "src": { "cart.ts": "let total = 1;\nprint(total);", "many.ts": many },
                "README.md": "No sums here",
            }),
        )
        .await;
        let project = Project::test(fs, [Path::new(path!("/shop"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let handle = workspace.weak_handle();
            let panel = cx.new(|cx| SearchPanel::new(handle, project, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        cx.run_until_parked();
        (panel, cx)
    }

    fn results(panel: &Entity<SearchPanel>, cx: &mut VisualTestContext) -> Vec<(String, usize)> {
        cx.executor().advance_clock(SEARCH_ON_TYPE_DELAY * 2);
        cx.run_until_parked();
        panel.read_with(cx, |panel, _| {
            panel
                .files
                .iter()
                .map(|file| (file.path.path.as_unix_str().to_string(), file.ranges.len()))
                .collect()
        })
    }

    #[gpui::test]
    async fn test_shortcut_searches_in_the_panel(cx: &mut TestAppContext) {
        let (panel, cx) = setup(cx).await;
        cx.dispatch_action(DeploySearch {
            query: Some("total".into()),
            ..Default::default()
        });
        assert_eq!(
            results(&panel, cx),
            [("src/cart.ts".into(), 2), ("src/many.ts".into(), 11)]
        );
        panel.read_with(cx, |panel, _| {
            assert_eq!(panel.summary().as_deref(), Some("13 results in 2 files"));
            assert_eq!(panel.rows.len(), 4, "the file with many matches is closed");
        });

        panel.update_in(cx, |panel, window, cx| panel.confirm(&Confirm, window, cx));
        cx.run_until_parked();
        panel.update_in(cx, |panel, window, cx| {
            assert!(panel.focus_handle.is_focused(window));
            let editor = panel
                .workspace
                .read_with(cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
                .expect("workspace")
                .expect("the match opens beside the panel");
            assert_eq!(editor.read(cx).text(cx), "let total = 1;\nprint(total);");

            panel.hide_selected(&HideSelected, window, cx);
            assert_eq!(panel.match_count, 12);
        });
    }

    #[gpui::test]
    async fn test_including_an_ignored_folder_searches_it(cx: &mut TestAppContext) {
        let (panel, cx) = setup(cx).await;
        panel.update_in(cx, |panel, window, cx| {
            panel.set_query("total", window, cx);
            panel.include_editor.update(cx, |editor, cx| {
                editor.set_text("node_modules/money", window, cx);
            });
            panel.update_ignored_by_itself(cx);
            panel.search(Duration::ZERO, cx);
            assert!(panel.options.contains(SearchOptions::INCLUDE_IGNORED));
        });
        assert_eq!(
            results(&panel, cx),
            [("node_modules/money/index.js".into(), 1)]
        );

        panel.update_in(cx, |panel, window, cx| {
            panel
                .include_editor
                .update(cx, |editor, cx| editor.clear(window, cx));
            panel.update_ignored_by_itself(cx);
            panel.search(Duration::ZERO, cx);
            assert!(!panel.options.contains(SearchOptions::INCLUDE_IGNORED));
        });
        assert_eq!(results(&panel, cx).len(), 2);
    }

    fn set_field(
        panel: &Entity<SearchPanel>,
        field: impl FnOnce(&SearchPanel) -> Entity<Editor>,
        text: &str,
        cx: &mut VisualTestContext,
    ) {
        let editor = panel.read_with(cx, |panel, _| field(panel));
        editor.update_in(cx, |editor, window, cx| editor.set_text(text, window, cx));
        cx.executor().advance_clock(SEARCH_ON_TYPE_DELAY * 2);
        cx.run_until_parked();
    }

    async fn file_text(
        path: &str,
        cx: &mut VisualTestContext,
        panel: &Entity<SearchPanel>,
    ) -> String {
        let fs = panel.read_with(cx, |panel, cx| panel.project.read(cx).fs().clone());
        fs.load(Path::new(path)).await.expect("file")
    }

    #[gpui::test]
    async fn test_replace_keeps_open_files_unsaved(cx: &mut TestAppContext) {
        let (panel, cx) = setup(cx).await;
        cx.dispatch_action(DeploySearch {
            query: Some("total".into()),
            replace_enabled: true,
            ..Default::default()
        });
        assert_eq!(results(&panel, cx).len(), 2);
        set_field(&panel, |panel| panel.replace_editor.clone(), "sum", cx);

        // Opens cart.ts, then replaces only its first match.
        panel.update_in(cx, |panel, window, cx| {
            assert!(panel.can_replace());
            panel.open_match(0, 0, false, window, cx);
        });
        cx.run_until_parked();
        panel.update(cx, |panel, cx| {
            panel.replace_row(
                &Row::Match {
                    file: 0,
                    index: 0,
                    depth: 1,
                },
                cx,
            );
        });
        cx.run_until_parked();
        let cart = panel.read_with(cx, |panel, cx| {
            assert_eq!(panel.match_count, 12);
            let cart = panel.files[0].buffer.clone();
            assert_eq!(cart.read(cx).text(), "let sum = 1;\nprint(total);");
            assert!(cart.read(cx).is_dirty(), "an open file can be undone");
            cart
        });

        panel.update_in(cx, |panel, window, cx| {
            panel.replace_all(&ReplaceAll, window, cx);
        });
        cx.run_until_parked();
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        assert_eq!(panel.read_with(cx, |panel, _| panel.match_count), 12);

        panel.update_in(cx, |panel, window, cx| {
            panel.replace_all(&ReplaceAll, window, cx);
        });
        cx.run_until_parked();
        cx.simulate_prompt_answer("Replace");
        cx.run_until_parked();
        assert_eq!(
            cart.read_with(cx, |cart, _| cart.text()),
            "let sum = 1;\nprint(sum);"
        );
        assert_eq!(
            file_text(path!("/shop/src/many.ts"), cx, &panel).await,
            "sum\n".repeat(MAX_MATCHES_SHOWN_AT_FIRST + 1)
        );
        assert_eq!(
            file_text(path!("/shop/src/cart.ts"), cx, &panel).await,
            "let total = 1;\nprint(total);"
        );
        cart.update(cx, |cart, cx| {
            cart.undo(cx);
            assert_eq!(cart.text(), "let sum = 1;\nprint(total);");
        });
    }

    #[gpui::test]
    async fn test_replace_with_groups_leaves_edited_results_alone(cx: &mut TestAppContext) {
        let (panel, cx) = setup(cx).await;
        panel.update(cx, |panel, _| {
            panel.shows_replace = true;
            panel.options.insert(SearchOptions::REGEX);
        });
        set_field(
            &panel,
            |panel| panel.query_editor.clone(),
            r"(let|print).(total)",
            cx,
        );
        set_field(&panel, |panel| panel.replace_editor.clone(), "$2 $1", cx);
        assert_eq!(results(&panel, cx), [("src/cart.ts".into(), 2)]);

        panel.update(cx, |panel, cx| {
            let buffer = panel.files[0].buffer.clone();
            buffer.update(cx, |buffer, cx| {
                buffer.edit([(4..9, "price")], None, cx);
            });
            panel.replace_matches(vec![(0, 0..2)], cx);
            assert_eq!(buffer.read(cx).text(), "let price = 1;\ntotal print);");
            assert_eq!(panel.match_count, 1);
        });
    }
}
