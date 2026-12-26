use anyhow::Result;
use chrono::{DateTime, Local, TimeDelta, Utc};
use claude_completion::{
    AddClaudeAccountModal, ClaudeAccount, ClaudeCompletionStore, PlanLimit, UsageSummary,
};
use edit_prediction_types::EditPredictionDelegateHandle;
use editor::{
    Editor, MultiBufferOffset, SelectionEffects, actions::ShowEditPrediction, scroll::Autoscroll,
};
use fs::Fs;
use gpui::{
    Action, Anchor, App, AsyncWindowContext, Entity, FocusHandle, Focusable, IntoElement,
    ParentElement, Render, Subscription, TaskExt, WeakEntity, actions, div,
};
use indoc::indoc;
use language::{
    EditPredictionsMode, File, Language,
    language_settings::{
        AllLanguageSettings, ClaudeCompletionTrigger, EditPredictionProvider, LanguageSettings,
        all_language_settings,
    },
};
use project::{DisableAiSettings, Project};
use settings::{
    Settings, SettingsContent, SettingsStore, SplicingVec, find_value_range_in_json_text,
    update_settings_file,
};
use std::{ops::Range, sync::Arc, time::Duration};
use ui::{
    ButtonLike, ContextMenu, ContextMenuEntry, DocumentationSide, IconWithIndicator, Indicator,
    PopoverMenu, PopoverMenuHandle, ProgressBar, Tooltip, prelude::*,
};
use util::ResultExt as _;

use workspace::{
    HideStatusItem, StatusItemView, Workspace, create_and_open_local_file, item::ItemHandle,
};

actions!(
    edit_prediction,
    [
        /// Toggles the edit prediction menu.
        ToggleMenu
    ]
);

const CLAUDE_CODE_SETUP_URL: &str = "https://code.claude.com/docs/en/setup";
const USAGE_CHECK_INTERVAL: Duration = Duration::from_secs(60);
const USAGE_MAX_AGE: TimeDelta = TimeDelta::minutes(5);
const USAGE_MAX_AGE_IN_MENU: TimeDelta = TimeDelta::seconds(30);
/// Leaves time for the regular refresh to finish.
const USAGE_STALE_AFTER: TimeDelta = TimeDelta::minutes(7);

pub struct EditPredictionButton {
    editor_subscription: Option<(Subscription, usize)>,
    editor_enabled: Option<bool>,
    editor_show_predictions: bool,
    editor_focus_handle: Option<FocusHandle>,
    language: Option<Arc<Language>>,
    file: Option<Arc<dyn File>>,
    edit_prediction_provider: Option<Arc<dyn EditPredictionDelegateHandle>>,
    fs: Arc<dyn Fs>,
    popover_menu_handle: PopoverMenuHandle<ContextMenu>,
    project: WeakEntity<Project>,
}

impl Render for EditPredictionButton {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Return empty div if AI is disabled
        if DisableAiSettings::get_global(cx).disable_ai {
            return div().hidden();
        }

        let language_settings = all_language_settings(None, cx);

        if !language_settings.edit_predictions.button {
            return div().hidden();
        }

        match language_settings.edit_predictions.provider {
            EditPredictionProvider::Claude => {
                let enabled = self.editor_enabled.unwrap_or(true);
                let (problem, tooltip_meta, session_usage) = match self.claude_account(cx) {
                    Some((store, account)) => {
                        let summary = store.read(cx).usage_summary(&account);
                        let mut status = vec![account.label().to_string()];
                        if let Some(plan) = &summary.plan {
                            status.extend(plan.limits().iter().map(|limit| {
                                let now = Utc::now();
                                let mut line =
                                    format!("{}: {}", limit.title(), used_text(limit, now));
                                if let Some(resets_at) =
                                    limit.resets_at.filter(|_| !limit.has_reset(now))
                                {
                                    line.push_str(" · ");
                                    line.push_str(&reset_text(resets_at, now));
                                }
                                line
                            }));
                        }
                        status.extend(stale_text(&summary, Utc::now()));
                        let session_usage = session_usage("claude-session".into(), &summary, cx)
                            .map(|(bar, text)| {
                                h_flex()
                                    .gap_1()
                                    .when(is_stale(&summary), |this| this.opacity(0.5))
                                    .children(bar.map(|bar| div().w_12().child(bar)))
                                    .child(
                                        Label::new(text).size(LabelSize::Small).color(Color::Muted),
                                    )
                            });
                        let has_problem = summary.paused.is_some() || summary.is_signed_out;
                        if summary.is_signed_out {
                            status.push("Not signed in".into());
                        }
                        status.extend(summary.paused.map(String::from));
                        (has_problem, status.join("\n"), session_usage)
                    }
                    None => (
                        true,
                        "Choose a Claude account for this project".to_string(),
                        None,
                    ),
                };
                let this = cx.weak_entity();
                let indicator = if problem {
                    Some(Color::Error)
                } else if !enabled {
                    Some(Color::Ignored)
                } else {
                    None
                };

                div().child(
                    PopoverMenu::new("claude")
                        .menu(move |window, cx| {
                            this.update(cx, |this, cx| this.build_claude_context_menu(window, cx))
                                .ok()
                        })
                        .anchor(Anchor::BottomRight)
                        .trigger_with_tooltip(
                            ButtonLike::new("claude-icon")
                                .tab_index(0isize)
                                .aria_label("Claude")
                                .child(
                                    h_flex()
                                        .gap_1()
                                        .child(
                                            IconWithIndicator::new(
                                                Icon::new(IconName::AiClaude).size(IconSize::Small),
                                                indicator
                                                    .map(|color| Indicator::dot().color(color)),
                                            )
                                            .indicator_border_color(Some(
                                                cx.theme().colors().status_bar_background,
                                            )),
                                        )
                                        .children(session_usage),
                                ),
                            move |_window, cx| {
                                Tooltip::with_meta(
                                    "Claude",
                                    Some(&ToggleMenu),
                                    tooltip_meta.clone(),
                                    cx,
                                )
                            },
                        )
                        .with_handle(self.popover_menu_handle.clone()),
                )
            }
            _ => div().hidden(),
        }
    }
}

impl EditPredictionButton {
    pub fn new(
        fs: Arc<dyn Fs>,
        popover_menu_handle: PopoverMenuHandle<ContextMenu>,
        project: Entity<Project>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe_global::<SettingsStore>(move |_, cx| cx.notify())
            .detach();

        if let Some(store) = ClaudeCompletionStore::try_global(cx) {
            cx.observe(&store, |this, _, cx| {
                this.refresh_claude_usage(USAGE_MAX_AGE, cx);
                cx.notify();
            })
            .detach();
            cx.spawn(async move |this, cx| {
                while this
                    .update(cx, |this, cx| {
                        this.refresh_claude_usage(USAGE_MAX_AGE, cx);
                        // The time left until the reset is shown in the button.
                        cx.notify();
                    })
                    .is_ok()
                {
                    cx.background_executor().timer(USAGE_CHECK_INTERVAL).await;
                }
            })
            .detach();
        }

        Self {
            editor_subscription: None,
            editor_enabled: None,
            editor_show_predictions: true,
            editor_focus_handle: None,
            language: None,
            file: None,
            edit_prediction_provider: None,
            popover_menu_handle,
            project: project.downgrade(),
            fs,
        }
    }

    pub fn build_language_settings_menu(&self, mut menu: ContextMenu, cx: &mut App) -> ContextMenu {
        let fs = self.fs.clone();

        menu = menu.header("Show Edit Predictions For");

        let language_state = self.language.as_ref().map(|language| {
            (
                language.clone(),
                LanguageSettings::resolve(None, Some(&language.name()), cx).show_edit_predictions,
            )
        });

        if let Some(editor_focus_handle) = self.editor_focus_handle.clone() {
            let entry = ContextMenuEntry::new("This Buffer")
                .toggleable(IconPosition::Start, self.editor_show_predictions)
                .action(Box::new(editor::actions::ToggleEditPrediction))
                .handler(move |window, cx| {
                    editor_focus_handle.dispatch_action(
                        &editor::actions::ToggleEditPrediction,
                        window,
                        cx,
                    );
                });

            match language_state.clone() {
                Some((language, false)) => {
                    menu = menu.item(entry.disabled(true).documentation_aside(
                        DocumentationSide::Left,
                        move |_cx| {
                            Label::new(format!(
                                "Edit predictions are disabled for {}",
                                language.name()
                            ))
                            .into_any_element()
                        },
                    ));
                }
                Some(_) | None => menu = menu.item(entry),
            }
        }

        if let Some((language, language_enabled)) = language_state {
            let fs = fs.clone();
            let language_name = language.name();

            menu = menu.toggleable_entry(
                language_name.clone(),
                language_enabled,
                IconPosition::Start,
                None,
                move |_, cx| {
                    telemetry::event!(
                        "Edit Prediction Setting Changed",
                        setting = "language",
                        language = language_name.to_string(),
                        enabled = !language_enabled,
                    );
                    toggle_show_edit_predictions_for_language(language.clone(), fs.clone(), cx)
                },
            );
        }

        let settings = AllLanguageSettings::get_global(cx);

        let globally_enabled = settings.show_edit_predictions(None, cx);
        let entry = ContextMenuEntry::new("All Files")
            .toggleable(IconPosition::Start, globally_enabled)
            .action(workspace::ToggleEditPrediction.boxed_clone())
            .handler(|window, cx| {
                window.dispatch_action(workspace::ToggleEditPrediction.boxed_clone(), cx)
            });
        menu = menu.item(entry);

        let current_mode = settings.edit_predictions_mode();
        let subtle_mode = matches!(current_mode, EditPredictionsMode::Subtle);
        let eager_mode = matches!(current_mode, EditPredictionsMode::Eager);

        menu = menu
                .separator()
                .header("Display Modes")
                .item(
                    ContextMenuEntry::new("Eager")
                        .toggleable(IconPosition::Start, eager_mode)
                        .documentation_aside(DocumentationSide::Left, move |_| {
                            Label::new("Display predictions inline when there are no language server completions available.").into_any_element()
                        })
                        .handler({
                            let fs = fs.clone();
                            move |_, cx| {
                                telemetry::event!(
                                    "Edit Prediction Setting Changed",
                                    setting = "mode",
                                    value = "eager",
                                );
                                toggle_edit_prediction_mode(fs.clone(), EditPredictionsMode::Eager, cx)
                            }
                        }),
                )
                .item(
                    ContextMenuEntry::new("Subtle")
                        .toggleable(IconPosition::Start, subtle_mode)
                        .documentation_aside(DocumentationSide::Left, move |_| {
                            Label::new(concat!(
                                "Display predictions inline only when holding a modifier key (",
                                ui::alt_key_name!(),
                                " by default)."
                            ))
                            .into_any_element()
                        })
                        .handler({
                            let fs = fs.clone();
                            move |_, cx| {
                                telemetry::event!(
                                    "Edit Prediction Setting Changed",
                                    setting = "mode",
                                    value = "subtle",
                                );
                                toggle_edit_prediction_mode(fs.clone(), EditPredictionsMode::Subtle, cx)
                            }
                        }),
                );

        menu = menu.separator().header("Privacy");

        menu = menu.item(
            ContextMenuEntry::new("Configure Excluded Files")
                .icon(IconName::Lock)
                .icon_color(Color::Muted)
                .documentation_aside(DocumentationSide::Left, |_| {
                    Label::new(indoc!{"
                        Open your settings to add sensitive paths for which Kade will never predict edits."}).into_any_element()
                })
                .handler(move |window, cx| {
                    telemetry::event!(
                        "Edit Prediction Menu Action",
                        action = "configure_excluded_files",
                    );
                    if let Some(workspace) = Workspace::for_window(window, cx) {
                        let workspace = workspace.downgrade();
                        window
                            .spawn(cx, async |cx| {
                                open_disabled_globs_setting_in_editor(
                                    workspace,
                                    cx,
                                ).await
                            })
                            .detach_and_log_err(cx);
                    }
                }),
        );

        if !self.editor_enabled.unwrap_or(true) {
            let icons = self
                .edit_prediction_provider
                .as_ref()
                .map(|p| p.icons(cx))
                .unwrap_or_else(|| {
                    edit_prediction_types::EditPredictionIconSet::new(IconName::ZedPredict)
                });
            menu = menu.item(
                ContextMenuEntry::new("This file is excluded.")
                    .disabled(true)
                    .icon(icons.disabled)
                    .icon_size(IconSize::Small),
            );
        }

        if let Some(editor_focus_handle) = self.editor_focus_handle.clone() {
            menu = menu
                .separator()
                .header("Actions")
                .item(
                    ContextMenuEntry::new("Predict Edit at Cursor")
                        .action(Box::new(ShowEditPrediction))
                        .handler({
                            let editor_focus_handle = editor_focus_handle.clone();
                            move |window, cx| {
                                telemetry::event!(
                                    "Edit Prediction Menu Action",
                                    action = "predict_at_cursor",
                                );
                                editor_focus_handle.dispatch_action(
                                    &ShowEditPrediction,
                                    window,
                                    cx,
                                );
                            }
                        }),
                )
                .context(editor_focus_handle);
        }

        menu
    }

    fn claude_account(&self, cx: &App) -> Option<(Entity<ClaudeCompletionStore>, ClaudeAccount)> {
        let store = ClaudeCompletionStore::try_global(cx)?;
        let account = store
            .read(cx)
            .account_for_project(&self.project.upgrade()?, cx)?;
        Some((store, account))
    }

    fn refresh_claude_usage(&self, max_age: TimeDelta, cx: &mut Context<Self>) {
        let settings = &all_language_settings(None, cx).edit_predictions;
        if DisableAiSettings::get_global(cx).disable_ai
            || !settings.button
            || settings.provider != EditPredictionProvider::Claude
        {
            return;
        }
        if let Some((store, account)) = self.claude_account(cx) {
            store.update(cx, |store, cx| store.refresh_usage(&account, max_age, cx));
        }
    }

    fn build_claude_context_menu(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<ContextMenu> {
        if let Some(store) = ClaudeCompletionStore::try_global(cx) {
            store.update(cx, |store, cx| {
                for account in ClaudeAccount::all(cx) {
                    store.refresh_usage(&account, USAGE_MAX_AGE_IN_MENU, cx);
                }
            });
        }
        ContextMenu::build(window, cx, |mut menu, _, cx| {
            let current = self.claude_account(cx);

            let mut accounts = ClaudeAccount::all(cx);
            let has_choice = accounts.len() > 1;
            if has_choice {
                menu = menu.header("Claude Account for This Project");
            } else {
                menu = menu.header("Claude");
                accounts.clear();
            }
            for account in accounts {
                let is_current = current
                    .as_ref()
                    .is_some_and(|(_, current)| *current == account);
                let project = self.project.clone();
                menu = menu.custom_entry(
                    {
                        let account = account.clone();
                        move |_, cx| {
                            let session_usage =
                                ClaudeCompletionStore::try_global(cx).and_then(|store| {
                                    let summary = store.read(cx).usage_summary(&account);
                                    let id = format!("claude-session-{}", account.name);
                                    session_usage(id.into(), &summary, cx).map(|(bar, text)| {
                                        h_flex()
                                            .flex_none()
                                            .gap_2()
                                            .when(is_stale(&summary), |this| this.opacity(0.5))
                                            .children(bar.map(|bar| div().w_24().child(bar)))
                                            // A fixed width lines up the bars of all accounts.
                                            .child(
                                                h_flex()
                                                    .w(rems(6.75))
                                                    .justify_end()
                                                    .child(Label::new(text).color(Color::Muted)),
                                            )
                                    })
                                });
                            render_account_row(account.label(), is_current, session_usage)
                        }
                    },
                    move |_, cx| {
                        if let Some(project) = project.upgrade() {
                            claude_completion::choose_account(&project, account.name.clone(), cx);
                        }
                    },
                );
            }

            let mut signed_out_account = None;
            if let Some((store, account)) = current {
                let summary = store.read(cx).usage_summary(&account);
                if summary.is_signed_out {
                    signed_out_account = Some(account.clone());
                }
                if has_choice {
                    menu = menu.separator().header("Usage");
                }
                menu = menu.custom_row(move |_, cx| {
                    let summary = store.read(cx).usage_summary(&account);
                    render_usage(summary, cx).into_any_element()
                });
            }

            menu = menu.separator();
            if claude_completion::is_claude_installed() {
                menu = menu
                    .when_some(signed_out_account, |menu, account| {
                        menu.entry("Sign In to Claude…", None, move |window, cx| {
                            if let Some(workspace) = Workspace::for_window(window, cx) {
                                workspace.update(cx, |workspace, cx| {
                                    claude_completion::sign_in(
                                        account.clone(),
                                        workspace,
                                        window,
                                        cx,
                                    );
                                });
                            }
                        })
                    })
                    .entry("Add Another Claude Account…", None, |window, cx| {
                        if let Some(workspace) = Workspace::for_window(window, cx) {
                            workspace.update(cx, |workspace, cx| {
                                AddClaudeAccountModal::toggle(workspace, window, cx);
                            });
                        }
                    });
            } else {
                menu = menu.entry("Install Claude Code…", None, |_, cx| {
                    cx.open_url(CLAUDE_CODE_SETUP_URL);
                });
            }

            menu = menu.separator().header("Request Completions");
            let current_trigger = all_language_settings(None, cx)
                .edit_predictions
                .claude
                .trigger;
            for (label, trigger) in [
                ("When Typing Pauses", ClaudeCompletionTrigger::Automatic),
                ("Only on Shortcut", ClaudeCompletionTrigger::Manual),
            ] {
                let fs = self.fs.clone();
                let action = (trigger == ClaudeCompletionTrigger::Manual)
                    .then(|| ShowEditPrediction.boxed_clone());
                menu = menu.toggleable_entry(
                    label,
                    trigger == current_trigger,
                    IconPosition::Start,
                    action,
                    move |_, cx| {
                        update_settings_file(fs.clone(), cx, move |settings, _| {
                            settings
                                .project
                                .all_languages
                                .edit_predictions
                                .get_or_insert_default()
                                .claude
                                .get_or_insert_default()
                                .trigger = Some(trigger);
                        });
                    },
                );
            }

            self.build_language_settings_menu(menu.separator(), cx)
        })
    }

    pub fn update_enabled(&mut self, editor: Entity<Editor>, cx: &mut Context<Self>) {
        let editor = editor.read(cx);
        let snapshot = editor.buffer().read(cx).snapshot(cx);
        let suggestion_anchor = editor.selections.newest_anchor().start;
        let language = snapshot.language_at(suggestion_anchor);
        let file = snapshot.file_at(suggestion_anchor).cloned();
        self.editor_enabled = {
            let file = file.as_ref();
            Some(
                file.map(|file| {
                    all_language_settings(Some(file), cx)
                        .edit_predictions_enabled_for_file(file, cx)
                })
                .unwrap_or(true),
            )
        };
        self.editor_show_predictions = editor.edit_predictions_enabled();
        self.edit_prediction_provider = editor.edit_prediction_provider();
        self.language = language.cloned();
        self.file = file;
        self.editor_focus_handle = Some(editor.focus_handle(cx));

        cx.notify();
    }
}

impl StatusItemView for EditPredictionButton {
    fn set_active_pane_item(
        &mut self,
        item: Option<&dyn ItemHandle>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(editor) = item.and_then(|item| item.act_as::<Editor>(cx)) {
            self.editor_subscription = Some((
                cx.observe(&editor, Self::update_enabled),
                editor.entity_id().as_u64() as usize,
            ));
            self.update_enabled(editor, cx);
        } else {
            self.language = None;
            self.editor_subscription = None;
            self.editor_enabled = None;
        }
        cx.notify();
    }

    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
        Some(HideStatusItem::new(|settings| {
            settings
                .project
                .all_languages
                .edit_predictions
                .get_or_insert_default()
                .button = Some(false);
        }))
    }
}

fn usage_bar(id: impl Into<ElementId>, limit: &PlanLimit, cx: &App) -> ProgressBar {
    let status = cx.theme().status();
    ProgressBar::new(id, limit.percent, 100., cx)
        .bg_color(cx.theme().colors().element_active)
        .fg_color(match limit.severity.as_str() {
            "critical" => status.error,
            "warning" => status.warning,
            _ => status.info,
        })
}

fn time_left(resets_at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let minutes = (resets_at - now).num_minutes().max(0);
    if minutes < 60 {
        format!("{minutes}m")
    } else {
        format!("{}h {}m", minutes / 60, minutes % 60)
    }
}

fn reset_text(resets_at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    if resets_at - now < TimeDelta::hours(24) {
        format!("Resets in {}", time_left(resets_at, now))
    } else {
        resets_at
            .with_timezone(&Local)
            .format("Resets %a %-d %b, %H:%M")
            .to_string()
    }
}

fn used_text(limit: &PlanLimit, now: DateTime<Utc>) -> String {
    if limit.has_reset(now) {
        "Reset".into()
    } else {
        format!("{:.0}% used", limit.percent)
    }
}

/// When the usage was last reported, if that is too long ago to be the current usage.
fn stale_text(summary: &UsageSummary, now: DateTime<Utc>) -> Option<String> {
    let age = now - summary.plan_reported_at?;
    if summary.plan_error.is_none() && age < USAGE_STALE_AFTER {
        return None;
    }
    let age = if age < TimeDelta::minutes(1) {
        "just now".into()
    } else if age < TimeDelta::hours(1) {
        format!("{} min ago", age.num_minutes())
    } else if age < TimeDelta::days(1) {
        format!("{} h ago", age.num_hours())
    } else {
        format!("{} d ago", age.num_days())
    };
    Some(format!("Last updated {age}"))
}

fn is_stale(summary: &UsageSummary) -> bool {
    stale_text(summary, Utc::now()).is_some()
}

/// The bar and text for the session limit, without a bar once the session was reset. `None` when
/// the account has not reported a session limit yet.
fn session_usage(
    id: SharedString,
    summary: &UsageSummary,
    cx: &App,
) -> Option<(Option<ProgressBar>, String)> {
    let limit = summary.plan.as_ref()?.session_limit()?;
    let now = Utc::now();
    if limit.has_reset(now) {
        return Some((None, "Session reset".into()));
    }
    let text = match limit.resets_at {
        Some(resets_at) => format!("{:.0}% · {}", limit.percent, time_left(resets_at, now)),
        None => format!("{:.0}%", limit.percent),
    };
    Some((Some(usage_bar(id, limit, cx)), text))
}

fn render_account_row(
    name: SharedString,
    is_current: bool,
    session_usage: Option<impl IntoElement>,
) -> AnyElement {
    h_flex()
        .w_full()
        .gap_4()
        .justify_between()
        .child(
            h_flex()
                .gap_1p5()
                .child(div().flex_none().size_4().when(is_current, |this| {
                    this.child(
                        Icon::new(IconName::Check)
                            .size(IconSize::Small)
                            .color(Color::Accent),
                    )
                }))
                .child(Label::new(name)),
        )
        .children(session_usage)
        .into_any_element()
}

fn render_usage(summary: UsageSummary, cx: &App) -> impl IntoElement {
    let detail = |text: String| {
        Label::new(text)
            .size(LabelSize::Small)
            .color(Color::Muted)
            .into_any_element()
    };
    let now = Utc::now();
    let stale_text = stale_text(&summary, now);
    let is_stale = stale_text.is_some();
    let plan = summary.plan.as_ref();
    let mut details = Vec::new();
    details.extend(stale_text.map(detail));
    if summary.is_signed_out {
        details.push(detail("Not signed in".into()));
    } else if let Some(error) = summary.plan_error {
        details.push(detail(format!("Could not update usage: {error}")));
    } else if plan.is_none() {
        details.push(detail("Loading usage…".into()));
    } else if plan.is_some_and(|plan| plan.limits().is_empty()) {
        details.push(detail("This account does not report limits".into()));
    }
    details.extend(summary.paused.map(|paused| detail(paused.into())));
    if let Some(plan) = plan {
        let shares = plan
            .weekly_shares()
            .iter()
            .filter(|share| share.percent_of_limit > 0.)
            .map(|share| format!("{} {:.0}%", share.display_name, share.percent_of_limit))
            .collect::<Vec<_>>();
        if !shares.is_empty() {
            details.push(detail(format!("This week: {}", shares.join(" · "))));
        }
        for (period, activity) in [
            ("Last 24 hours", plan.last_day()),
            ("Last 7 days", plan.last_week()),
        ] {
            if let Some(activity) = activity {
                details.push(detail(format!(
                    "{period}: {} requests in {} sessions",
                    activity.request_count, activity.session_count
                )));
            }
        }
        if let Some(subscription) = &plan.subscription_type {
            details.push(detail(format!("Plan: {subscription}")));
        }
    }
    details.push(detail(format!(
        "Completions and commit messages today: {}",
        summary.requests_today
    )));

    v_flex()
        .w(rems(24.))
        .py_1()
        .gap_2()
        .children(
            plan.map(|plan| plan.limits())
                .unwrap_or_default()
                .iter()
                .enumerate()
                .map(|(index, limit)| {
                    v_flex()
                        .gap_1()
                        .when(is_stale, |this| this.opacity(0.5))
                        .child(
                            h_flex()
                                .justify_between()
                                .child(Label::new(limit.title()).size(LabelSize::Small))
                                .child(Label::new(used_text(limit, now)).size(LabelSize::Small)),
                        )
                        .when(!limit.has_reset(now), |this| {
                            this.child(usage_bar(("claude-limit", index), limit, cx))
                                .children(
                                    limit
                                        .resets_at
                                        .map(|resets_at| detail(reset_text(resets_at, now))),
                                )
                        })
                }),
        )
        .child(v_flex().gap_0p5().children(details))
}

fn initialize_disabled_globs_setting(file: &mut SettingsContent) {
    file.project
        .all_languages
        .edit_predictions
        .get_or_insert_with(Default::default)
        .disabled_globs
        .get_or_insert_with(|| SplicingVec::from(vec![SplicingVec::REST.to_string()]));
}

fn disabled_globs_content_range(text: &str) -> Option<Range<usize>> {
    let array_range = find_value_range_in_json_text(text, &["edit_predictions", "disabled_globs"])?;
    let content = text
        .get(array_range.clone())?
        .strip_prefix('[')?
        .strip_suffix(']')?;
    let start = array_range.start + 1 + (content.len() - content.trim_start().len());
    Some(start..start + content.trim().len())
}

async fn open_disabled_globs_setting_in_editor(
    workspace: WeakEntity<Workspace>,
    cx: &mut AsyncWindowContext,
) -> Result<()> {
    let settings_editor = workspace
        .update_in(cx, |_, window, cx| {
            create_and_open_local_file(paths::settings_file(), window, cx, || {
                settings::initial_user_settings_content().as_ref().into()
            })
        })?
        .await?
        .downcast::<Editor>()
        .unwrap();

    settings_editor
        .downgrade()
        .update_in(cx, |item, window, cx| {
            let text = item.buffer().read(cx).snapshot(cx).text();

            let settings = cx.global::<SettingsStore>();

            let Some(edits) = settings
                .edits_for_update(&text, initialize_disabled_globs_setting)
                .log_err()
            else {
                return;
            };

            if !edits.is_empty() {
                item.edit(
                    edits
                        .into_iter()
                        .map(|(r, s)| (MultiBufferOffset(r.start)..MultiBufferOffset(r.end), s)),
                    cx,
                );
            }

            let text = item.buffer().read(cx).snapshot(cx).text();

            if let Some(range) = disabled_globs_content_range(&text) {
                let range = MultiBufferOffset(range.start)..MultiBufferOffset(range.end);
                item.change_selections(
                    SelectionEffects::scroll(Autoscroll::newest()),
                    window,
                    cx,
                    |selections| {
                        selections.select_ranges(vec![range]);
                    },
                );
            }
        })?;

    anyhow::Ok(())
}

fn toggle_show_edit_predictions_for_language(
    language: Arc<Language>,
    fs: Arc<dyn Fs>,
    cx: &mut App,
) {
    let show_edit_predictions =
        all_language_settings(None, cx).show_edit_predictions(Some(&language), cx);
    update_settings_file(fs, cx, move |settings, _| {
        settings
            .project
            .all_languages
            .languages
            .0
            .entry(language.name().0.to_string())
            .or_default()
            .show_edit_predictions = Some(!show_edit_predictions);
    });
}

fn toggle_edit_prediction_mode(fs: Arc<dyn Fs>, mode: EditPredictionsMode, cx: &mut App) {
    let settings = AllLanguageSettings::get_global(cx);
    let current_mode = settings.edit_predictions_mode();

    if current_mode != mode {
        update_settings_file(fs, cx, move |settings, _cx| {
            if let Some(edit_predictions) = settings.project.all_languages.edit_predictions.as_mut()
            {
                edit_predictions.mode = Some(mode);
            } else {
                settings.project.all_languages.edit_predictions =
                    Some(settings::EditPredictionSettingsContent {
                        mode: Some(mode),
                        ..Default::default()
                    });
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context as _;
    use settings::RootUserSettings;

    #[test]
    fn test_reset_text() {
        let now = Utc::now();
        for (minutes, expected) in [
            (-3, "Resets in 0m"),
            (34, "Resets in 34m"),
            (125, "Resets in 2h 5m"),
        ] {
            assert_eq!(reset_text(now + TimeDelta::minutes(minutes), now), expected);
        }
    }

    #[test]
    fn test_stale_text() {
        let now = Utc::now();
        let summary = |minutes, error: Option<&'static str>| UsageSummary {
            requests_today: 0,
            plan: None,
            plan_reported_at: Some(now - TimeDelta::minutes(minutes)),
            plan_error: error.map(Into::into),
            is_signed_out: false,
            paused: None,
        };
        for (minutes, error, expected) in [
            (5, None, None),
            (12, None, Some("Last updated 12 min ago")),
            (0, Some("timed out"), Some("Last updated just now")),
            (150, None, Some("Last updated 2 h ago")),
            (3000, None, Some("Last updated 2 d ago")),
        ] {
            assert_eq!(
                stale_text(&summary(minutes, error), now).as_deref(),
                expected
            );
        }
    }

    #[test]
    fn test_disabled_globs_selection_and_replacement() -> Result<()> {
        for contents in [
            r#""[.][.][.]""#,
            r#""**/[ab]/**", "...""#,
            r#""escaped\"]", "backslash\\", "...""#,
            r#""escaped\\]", "line\nbreak]", "unicode\u005d""#,
            "\n    \"é[ab]\",\n    \"...\"\n  ",
            "// Ignore filenames containing a \" character\n    \"**/private/**\"\n",
            "/* Ignore \" and ] */\n    \"**/private/**\"\n",
            "\"**/private/**\", // Keep \" and ]\n    \"...\"\n",
            r#""**/build/**", "...""#,
            "",
            "\n  ",
        ] {
            let mut text = format!(
                r#"// "disabled_globs": ["commented/**"]
{{"languages":{{"Rust":{{"disabled_globs":["nested/**"]}}}},
/* "disabled_globs": ["commented/**"] */
"edit_predictions":{{"disabled_globs":[{contents}],"mode":"subtle"}}}}"#
            );
            let mut expected = SettingsContent::parse_json_with_comments(&text)?;
            let range = disabled_globs_content_range(&text).context("disabled globs selection")?;
            assert_eq!(text.get(range.clone()), Some(contents.trim()));

            text.replace_range(range, r#""**/replacement/**", "...""#);
            expected
                .project
                .all_languages
                .edit_predictions
                .as_mut()
                .context("edit prediction settings")?
                .disabled_globs = Some(SplicingVec::from(vec![
                "**/replacement/**".to_string(),
                SplicingVec::REST.to_string(),
            ]));
            assert_eq!(SettingsContent::parse_json_with_comments(&text)?, expected);
        }
        Ok(())
    }

    #[gpui::test]
    fn test_initialize_disabled_globs_setting(cx: &mut App) {
        let store = SettingsStore::new(cx, &settings::default_settings());

        let cases: &[(&str, &[&str])] = &[
            ("", &[SplicingVec::REST]),
            (r#"{}"#, &[SplicingVec::REST]),
            (r#"{"edit_predictions":{}}"#, &[SplicingVec::REST]),
            (
                r#"{"edit_predictions":{"mode":"subtle"}}"#,
                &[SplicingVec::REST],
            ),
            (r#"{"edit_predictions":{"disabled_globs":[]}}"#, &[]),
            (
                r#"{"edit_predictions":{"disabled_globs":["**/build/**"]}}"#,
                &["**/build/**"],
            ),
            (
                r#"{"edit_predictions":{"disabled_globs":["...","**/build/**"]}}"#,
                &[SplicingVec::REST, "**/build/**"],
            ),
            (
                r#"{"edit_predictions":{"disabled_globs":["[.][.][.]"]}}"#,
                &["[.][.][.]"],
            ),
        ];
        for &(content, expected_globs) in cases {
            let original = if content.is_empty() { "{}" } else { content };
            let mut expected_content = SettingsContent::parse_json_with_comments(original)
                .expect("settings content parses");
            let original_globs = &mut expected_content
                .project
                .all_languages
                .edit_predictions
                .get_or_insert_with(Default::default)
                .disabled_globs;
            let already_configured = original_globs.is_some();
            *original_globs = Some(SplicingVec::from(
                expected_globs
                    .iter()
                    .map(|glob| glob.to_string())
                    .collect::<Vec<_>>(),
            ));

            let edits = store
                .edits_for_update(content, initialize_disabled_globs_setting)
                .expect("settings edits are generated");
            assert_eq!(edits.is_empty(), already_configured, "{content}");
            let mut updated = content.to_string();
            for (range, replacement) in edits {
                updated.replace_range(range, &replacement);
            }
            assert_eq!(
                SettingsContent::parse_json_with_comments(&updated)
                    .expect("updated settings parse"),
                expected_content,
                "{content}",
            );
            assert!(
                store
                    .edits_for_update(&updated, initialize_disabled_globs_setting)
                    .expect("repeated settings edits are generated")
                    .is_empty(),
                "{content}",
            );
        }
    }
}
