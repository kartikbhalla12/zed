//! A window that shows only the chats, so that the code can have a whole monitor.
//!
//! It shows the agent panels of the code window's own workspaces, so both windows share the
//! projects, the open files and the connection to the agent. This changes how Zed keeps panels
//! and windows together. See "Chat window" in `PLAN.md` before merging changes to those from Zed.

use crate::Sidebar;
use agent_ui::{AgentPanel, ToggleChatWindow};
use anyhow::{Context as _, Result};
use db::kvp::KeyValueStore;
use edit_prediction_ui::EditPredictionButton;
use gpui::{
    AnyWindowHandle, App, Bounds, ClickEvent, Context, DragMoveEvent, Entity, FocusHandle, Global,
    MouseButton, Pixels, Subscription, Task, TaskExt as _, WeakEntity, Window, WindowBounds, point,
    size,
};
use platform_title_bar::PlatformTitleBar;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use ui::{PopoverMenuHandle, Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::{
    CloseWindow, DraggedSidebar, HideStatusItem, ItemHandle, MultiWorkspace, MultiWorkspaceEvent,
    NextProject, NextThread, PreviousProject, PreviousThread, Sidebar as _, SidebarSide,
    StatusItemView, Workspace,
};
use zed_actions::agents_sidebar::ToggleThreadSwitcher;

const STATE_KEY: &str = "chat_window";
const SAVE_DELAY: Duration = Duration::from_millis(500);
const DEFAULT_WIDTH: Pixels = px(980.);
const DEFAULT_HEIGHT: Pixels = px(900.);
const RESIZE_HANDLE_WIDTH: Pixels = px(6.);

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct SavedChatWindow {
    is_open: bool,
    display: Option<String>,
    /// The left and top edge, the width and the height.
    bounds: Option<[f32; 4]>,
    /// `None` until the user changes it. The list is then as wide as in the code window.
    #[serde(default)]
    list_width: Option<f32>,
}

impl SavedChatWindow {
    fn read(cx: &App) -> Self {
        KeyValueStore::global(cx)
            .read_kvp(STATE_KEY)
            .log_err()
            .flatten()
            .and_then(|state| serde_json::from_str(&state).log_err())
            .unwrap_or_default()
    }

    fn write(&self, cx: &App) -> Task<Result<()>> {
        let state = serde_json::to_string(self);
        let database = KeyValueStore::global(cx);
        cx.background_spawn(async move { database.write_kvp(STATE_KEY.to_string(), state?).await })
    }

    fn window_bounds(&self) -> Option<Bounds<Pixels>> {
        let [left, top, width, height] = self.bounds?;
        Some(Bounds::new(
            point(px(left), px(top)),
            size(px(width), px(height)),
        ))
    }
}

/// Set after the first window of a session, which is the one that gets its chat window back.
struct RestoredChatWindow;

impl Global for RestoredChatWindow {}

struct ShownChat {
    workspace: WeakEntity<Workspace>,
    /// `None` until the workspace has loaded its panels.
    panel: Option<Entity<AgentPanel>>,
    claude_usage: Entity<EditPredictionButton>,
    _subscriptions: [Subscription; 2],
}

pub struct ChatWindow {
    multi_workspace: WeakEntity<MultiWorkspace>,
    code_window: AnyWindowHandle,
    /// Has the focus when nothing else does. Without any focus, no shortcut would work.
    focus_handle: FocusHandle,
    sidebar: Entity<Sidebar>,
    title_bar: Entity<PlatformTitleBar>,
    shown: Option<ShownChat>,
    reopens_code_sidebar: bool,
    list_width: Option<Pixels>,
    save_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl ChatWindow {
    pub fn register(workspace: &mut Workspace) {
        workspace.register_action(|workspace, _: &ToggleChatWindow, _, cx| {
            let Some(multi_workspace) = workspace
                .multi_workspace()
                .and_then(|multi_workspace| multi_workspace.upgrade())
            else {
                return;
            };
            // The workspace is in use here, and moving its panel needs it.
            cx.defer(move |cx| Self::toggle(multi_workspace, cx));
        });
    }

    /// Opens the chat window again if it was open when Kade quit.
    pub fn restore(multi_workspace: Entity<MultiWorkspace>, cx: &mut App) {
        if cx.has_global::<RestoredChatWindow>() {
            return;
        }
        cx.set_global(RestoredChatWindow);
        if SavedChatWindow::read(cx).is_open {
            // The code window is still in use while it is being set up.
            cx.defer(move |cx| Self::open(multi_workspace, false, cx));
        }
    }

    pub(crate) fn toggle(multi_workspace: Entity<MultiWorkspace>, cx: &mut App) {
        let chat_window = multi_workspace
            .read(cx)
            .chat_window()
            .and_then(|window| window.downcast::<Self>());
        match chat_window {
            Some(chat_window) => {
                chat_window
                    .update(cx, |this, window, cx| this.move_back(window, cx))
                    .log_err();
            }
            None => Self::open(multi_workspace, true, cx),
        }
    }

    /// `focus` is false when Kade starts, where the code window comes first.
    fn open(multi_workspace: Entity<MultiWorkspace>, focus: bool, cx: &mut App) {
        let saved = SavedChatWindow::read(cx);
        let code_window = multi_workspace.read(cx).own_window();
        let code_display = code_window
            .update(cx, |_, window, cx| {
                window.display(cx).map(|display| display.id())
            })
            .log_err()
            .flatten();
        let displays = cx.displays();
        let saved_display = displays.iter().find(|display| {
            saved.display.is_some()
                && display.uuid().ok().map(|uuid| uuid.to_string()) == saved.display
        });
        // Without its old monitor, its old place could be out of sight.
        let bounds = saved_display.and_then(|_| saved.window_bounds());
        let display = saved_display.or_else(|| {
            displays
                .iter()
                .find(|display| Some(display.id()) != code_display)
        });
        let display_id = display.map(|display| display.id()).or(code_display);

        let app_state = multi_workspace
            .read(cx)
            .workspace()
            .read(cx)
            .app_state()
            .clone();
        let mut options = (app_state.build_window_options)(None, cx);
        // Code windows are made hidden and shown later, by the code that opens their project.
        options.show = true;
        options.focus = focus;
        options.display_id = display_id;
        options.window_bounds = Some(WindowBounds::Windowed(bounds.unwrap_or_else(|| {
            Bounds::centered(display_id, size(DEFAULT_WIDTH, DEFAULT_HEIGHT), cx)
        })));

        cx.open_window(options, move |window, cx| {
            cx.new(|cx| Self::new(multi_workspace, focus, window, cx))
        })
        .detach_and_log_err(cx);
    }

    fn new(
        multi_workspace: Entity<MultiWorkspace>,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let code_window = multi_workspace.read(cx).own_window();
        let sidebar = cx.new(|cx| Sidebar::new_in_chat_window(multi_workspace.clone(), window, cx));
        let code_sidebar_width = multi_workspace
            .read(cx)
            .sidebar()
            .map(|code_sidebar| code_sidebar.width(cx));
        let list_width = SavedChatWindow::read(cx).list_width.map(px);
        sidebar.update(cx, |sidebar, cx| {
            sidebar.set_width(list_width.or(code_sidebar_width), cx);
        });

        let this = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            this.update(cx, |this, cx| this.return_chats(window, cx))
                .log_err();
            true
        });

        let subscriptions = vec![
            cx.subscribe_in(
                &multi_workspace,
                window,
                |this, _, event: &MultiWorkspaceEvent, window, cx| {
                    if matches!(event, MultiWorkspaceEvent::ActiveWorkspaceChanged { .. }) {
                        this.show_active_workspace(window, cx);
                    }
                },
            ),
            cx.observe_release_in(&multi_workspace, window, |_, _, window, _| {
                window.remove_window();
            }),
            // The list holds the chat switcher, which is drawn above the whole window.
            cx.observe(&sidebar, |_, _, cx| cx.notify()),
            cx.observe_window_bounds(window, |this, window, cx| this.save(true, window, cx)),
            cx.on_focus_lost(window, |this, window, cx| {
                let focus_handle = window
                    .focus_lost_restore_target(cx)
                    .unwrap_or_else(|| this.focus_handle.clone());
                window.focus(&focus_handle, cx);
            }),
        ];
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);

        let mut reopens_code_sidebar = false;
        let chat_window = window.window_handle();
        multi_workspace.update(cx, |multi_workspace, cx| {
            reopens_code_sidebar = multi_workspace.sidebar_open();
            multi_workspace.set_chat_window(Some(chat_window), cx);
        });
        cx.defer_in(window, move |this, window, cx| {
            if this.reopens_code_sidebar {
                this.update_code_window(cx, |multi_workspace, window, cx| {
                    multi_workspace.close_sidebar(window, cx);
                });
            }
            this.show_active_workspace(window, cx);
            this.save(true, window, cx);
            if focus {
                window.activate_window();
                if let Some(panel) = this.shown.as_ref().and_then(|shown| shown.panel.as_ref()) {
                    let focus_handle =
                        workspace::Panel::activation_focus_handle(panel.read(cx), cx);
                    focus_handle.focus(window, cx);
                }
            }
        });

        Self {
            multi_workspace: multi_workspace.downgrade(),
            code_window,
            focus_handle,
            sidebar,
            title_bar: cx.new(|cx| PlatformTitleBar::new("chat-window-title-bar", cx)),
            shown: None,
            reopens_code_sidebar,
            list_width,
            save_task: None,
            _subscriptions: subscriptions,
        }
    }

    fn update_code_window(
        &self,
        cx: &mut Context<Self>,
        update: impl FnOnce(&mut MultiWorkspace, &mut Window, &mut Context<MultiWorkspace>),
    ) {
        let multi_workspace = self.multi_workspace.clone();
        self.code_window
            .update(cx, |_, window, cx| {
                multi_workspace.update(cx, |multi_workspace, cx| {
                    update(multi_workspace, window, cx);
                })
            })
            .flatten()
            .log_err();
    }

    fn show_active_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        let workspace = multi_workspace.read(cx).workspace().clone();
        let is_shown = self
            .shown
            .as_ref()
            .is_some_and(|shown| shown.panel.is_some() && shown.workspace == workspace.downgrade());
        if is_shown {
            return;
        }

        let chat_window = window.window_handle();
        self.code_window
            .update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.detach_panel::<AgentPanel>(chat_window, window, cx);
                });
            })
            .log_err();
        let panel = workspace.read(cx).panel::<AgentPanel>(cx);
        if let Some(panel) = &panel {
            panel.update(cx, |panel, cx| {
                panel.move_to_window(window, cx);
                workspace::Panel::set_active(panel, true, window, cx);
            });
        }
        let project_name = workspace
            .read(cx)
            .project()
            .read(cx)
            .visible_worktrees(cx)
            .next()
            .map(|worktree| worktree.read(cx).root_name_str().to_string());
        window.set_window_title(&match project_name {
            Some(project_name) => format!("Chats — {project_name}"),
            None => "Chats".to_string(),
        });
        let project = workspace.read(cx).project().clone();
        let fs = workspace.read(cx).app_state().fs.clone();
        let claude_usage =
            cx.new(|cx| EditPredictionButton::new(fs, PopoverMenuHandle::default(), project, cx));
        self.shown = Some(ShownChat {
            workspace: workspace.downgrade(),
            panel,
            claude_usage,
            _subscriptions: [
                cx.subscribe_in(
                    &workspace,
                    window,
                    |this, _, event: &workspace::Event, window, cx| {
                        if matches!(event, workspace::Event::PanelAdded(_)) {
                            this.show_active_workspace(window, cx);
                        }
                    },
                ),
                // Its notifications are shown here as well.
                cx.observe(&workspace, |_, _, cx| cx.notify()),
            ],
        });
        cx.notify();
    }

    fn resize_list(
        &mut self,
        event: &DragMoveEvent<DraggedSidebar>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let position = event.event.position.x;
        let width = match self.sidebar.read(cx).side(cx) {
            SidebarSide::Left => position,
            SidebarSide::Right => window.viewport_size().width - position,
        };
        self.set_list_width(Some(width), window, cx);
    }

    fn set_list_width(
        &mut self,
        width: Option<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The list keeps its width within limits.
        self.list_width = self.sidebar.update(cx, |sidebar, cx| {
            sidebar.set_width(width, cx);
            width.map(|_| sidebar.width(cx))
        });
        self.save(true, window, cx);
        cx.notify();
    }

    fn render_resize_handle(&self, list_on_right: bool, cx: &Context<Self>) -> impl IntoElement {
        div()
            .id("chat-list-resize-handle")
            .debug_selector(|| "chat-list-resize-handle".into())
            .absolute()
            .top_0()
            .h_full()
            .w(RESIZE_HANDLE_WIDTH)
            .map(|this| {
                if list_on_right {
                    this.left(-RESIZE_HANDLE_WIDTH / 2.)
                } else {
                    this.right(-RESIZE_HANDLE_WIDTH / 2.)
                }
            })
            .cursor_col_resize()
            .on_drag(DraggedSidebar, |dragged, _, _, cx| {
                cx.stop_propagation();
                cx.new(|_| dragged.clone())
            })
            .on_click(cx.listener(|this, event: &ClickEvent, window, cx| {
                if event.click_count() == 2 {
                    this.set_list_width(None, window, cx);
                }
            }))
            .occlude()
    }

    fn move_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.return_chats(window, cx);
        window.remove_window();
    }

    /// Puts the chats of every project back into the code window.
    fn return_chats(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.save(false, window, cx);
        self.shown = None;
        let reopens_code_sidebar = self.reopens_code_sidebar;
        self.update_code_window(cx, |multi_workspace, window, cx| {
            multi_workspace.set_chat_window(None, cx);
            let active_workspace = multi_workspace.workspace().clone();
            for workspace in multi_workspace.workspaces().cloned().collect::<Vec<_>>() {
                if !workspace.read(cx).is_panel_detached::<AgentPanel>() {
                    continue;
                }
                if let Some(panel) = workspace.read(cx).panel::<AgentPanel>(cx) {
                    panel.update(cx, |panel, cx| panel.move_to_window(window, cx));
                }
                workspace.update(cx, |workspace, cx| {
                    workspace.attach_panel::<AgentPanel>(window, cx);
                    if cx.entity() == active_workspace {
                        workspace.open_panel::<AgentPanel>(window, cx);
                    }
                });
            }
            if reopens_code_sidebar && !multi_workspace.sidebar_open() {
                multi_workspace.open_sidebar(cx);
            }
            window.activate_window();
        });
    }

    fn save(&mut self, is_open: bool, window: &mut Window, cx: &mut Context<Self>) {
        let bounds = window.window_bounds().get_bounds();
        let saved = SavedChatWindow {
            is_open,
            display: window
                .display(cx)
                .and_then(|display| display.uuid().ok())
                .map(|uuid| uuid.to_string()),
            bounds: Some([
                bounds.origin.x.into(),
                bounds.origin.y.into(),
                bounds.size.width.into(),
                bounds.size.height.into(),
            ]),
            list_width: self.list_width.map(Into::into),
        };
        if !is_open {
            // This window is about to go, and would take a task of its own with it.
            self.save_task = None;
            saved.write(cx).detach_and_log_err(cx);
            return;
        }
        self.save_task = Some(cx.spawn(async move |_, cx| {
            cx.background_executor().timer(SAVE_DELAY).await;
            let write = cx.update(|cx| saved.write(cx));
            write
                .await
                .context("saving the place of the chat window")
                .log_err();
        }));
    }
}

impl Render for ChatWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ui_font = theme_settings::setup_ui_font(window, cx);
        let sidebar_on_right = self.sidebar.read(cx).side(cx) == SidebarSide::Right;
        let panel = self.shown.as_ref().and_then(|shown| shown.panel.clone());
        let claude_usage = self.shown.as_ref().map(|shown| shown.claude_usage.clone());
        let switcher = self.sidebar.read(cx).chat_window_overlay();
        // Around everything else, so that it only gets what nothing here handles.
        let root = div()
            .size_full()
            .relative()
            .key_context("Workspace")
            .track_focus(&self.focus_handle);
        let (root, messages) = match self
            .shown
            .as_ref()
            .and_then(|shown| shown.workspace.upgrade())
        {
            Some(workspace) => workspace.update(cx, |workspace, cx| {
                (
                    workspace.add_workspace_actions_listeners(root, window, cx),
                    Some(workspace.render_messages(window, cx)),
                )
            }),
            None => (root, None),
        };

        let title = h_flex()
            .w_full()
            .px_2()
            .justify_between()
            .child(Label::new("Chats").size(LabelSize::Small))
            .child(
                h_flex()
                    .gap_2()
                    // Windows drags the window by any press in the title bar that nothing takes.
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .children(claude_usage)
                    .child(
                        Button::new("move-chats-back", "Move Back")
                            .style(ButtonStyle::Subtle)
                            .label_size(LabelSize::Small)
                            .tooltip(|_, cx| {
                                Tooltip::for_action(
                                    "Move Chats to the Code Window",
                                    &ToggleChatWindow,
                                    cx,
                                )
                            })
                            .on_click(
                                cx.listener(|this, _, window, cx| this.move_back(window, cx)),
                            ),
                    ),
            )
            .into_any_element();
        self.title_bar
            .update(cx, |title_bar, _| title_bar.set_children([title]));

        let content = v_flex()
            .size_full()
            .font(ui_font)
            .text_color(cx.theme().colors().text)
            .bg(cx.theme().colors().background)
            .on_action(cx.listener(|this, _: &ToggleChatWindow, window, cx| {
                this.move_back(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseWindow, window, cx| {
                this.move_back(window, cx);
            }))
            .on_action(
                cx.listener(|this, action: &ToggleThreadSwitcher, window, cx| {
                    this.sidebar.update(cx, |sidebar, cx| {
                        sidebar.toggle_thread_switcher(action.select_last, window, cx);
                    });
                }),
            )
            .on_action(cx.listener(|this, _: &NextThread, window, cx| {
                this.sidebar
                    .update(cx, |sidebar, cx| sidebar.cycle_thread(true, window, cx));
            }))
            .on_action(cx.listener(|this, _: &PreviousThread, window, cx| {
                this.sidebar
                    .update(cx, |sidebar, cx| sidebar.cycle_thread(false, window, cx));
            }))
            .on_action(cx.listener(|this, _: &NextProject, window, cx| {
                this.sidebar
                    .update(cx, |sidebar, cx| sidebar.cycle_project(true, window, cx));
            }))
            .on_action(cx.listener(|this, _: &PreviousProject, window, cx| {
                this.sidebar
                    .update(cx, |sidebar, cx| sidebar.cycle_project(false, window, cx));
            }))
            .child(self.title_bar.clone())
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .items_stretch()
                    .when(sidebar_on_right, |this| this.flex_row_reverse())
                    .on_drag_move(cx.listener(Self::resize_list))
                    .child(
                        div()
                            .relative()
                            .h_full()
                            .flex_none()
                            .child(self.sidebar.clone())
                            // Drawn last, so that it lies above the chat beside it.
                            .child(gpui::deferred(
                                self.render_resize_handle(sidebar_on_right, cx),
                            )),
                    )
                    .child(div().h_full().flex_1().min_w_0().children(panel)),
            );

        root.child(content)
            .children(messages)
            .children(switcher.map(|switcher| {
                gpui::deferred(
                    div().absolute().inset_0().occlude().child(
                        v_flex()
                            .pt_20()
                            .items_center()
                            .child(h_flex().occlude().child(switcher)),
                    ),
                )
                .with_priority(2)
            }))
    }
}

/// Shows in the code window that its chats are in another window, and leads to it.
pub struct ChatWindowButton {
    workspace: WeakEntity<Workspace>,
    is_detached: bool,
    _workspace_subscription: Option<Subscription>,
}

impl ChatWindowButton {
    pub fn new(workspace: &Workspace, cx: &mut Context<Self>) -> Self {
        let workspace = workspace.weak_handle();
        Self {
            is_detached: false,
            _workspace_subscription: workspace.upgrade().map(|workspace| {
                cx.observe(&workspace, |this, workspace, cx| {
                    let is_detached = workspace.read(cx).is_panel_detached::<AgentPanel>();
                    if this.is_detached != is_detached {
                        this.is_detached = is_detached;
                        cx.notify();
                    }
                })
            }),
            workspace,
        }
    }
}

impl Render for ChatWindowButton {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        if !self.is_detached {
            return div().hidden();
        }
        let workspace = self.workspace.clone();
        div().child(
            IconButton::new("show-chat-window", IconName::ChatWindow)
                .icon_size(IconSize::Small)
                .icon_color(Color::Accent)
                .aria_label("Show Chat Window")
                .tooltip(Tooltip::text("Show Chat Window"))
                .on_click(move |_, window, cx| {
                    workspace
                        .update(cx, |workspace, cx| {
                            workspace.focus_panel::<AgentPanel>(window, cx);
                        })
                        .log_err();
                }),
        )
    }
}

impl StatusItemView for ChatWindowButton {
    fn set_active_pane_item(
        &mut self,
        _: Option<&dyn ItemHandle>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
    }

    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
        // Only shown while the chats have a window of their own.
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_saved_place_survives_a_restart() {
        let saved = SavedChatWindow {
            is_open: true,
            display: Some("monitor".into()),
            bounds: Some([-1200., 40., 980., 900.]),
            list_width: Some(320.),
        };
        let restored: SavedChatWindow = serde_json::from_str(
            &serde_json::to_string(&saved).expect("the state should serialize"),
        )
        .expect("the state should deserialize");
        assert_eq!(restored, saved);
        let bounds = restored.window_bounds().expect("bounds");
        assert_eq!(bounds.origin.x, px(-1200.));
        assert_eq!(bounds.size.height, px(900.));
    }
}
