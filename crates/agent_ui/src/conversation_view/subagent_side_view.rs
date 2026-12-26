use super::subagent_strip::SubagentSummary;
use super::*;
use gpui::canvas;
use ui::Tab;

/// The narrowest panel that fits two readable columns.
const MIN_WIDTH_FOR_SIDE_VIEW: Pixels = px(900.);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SubagentPlacement {
    BesideChat,
    InPlaceOfChat,
}

impl SubagentPlacement {
    fn for_width(width: Option<Pixels>) -> Self {
        if width.is_some_and(|width| width >= MIN_WIDTH_FOR_SIDE_VIEW) {
            Self::BesideChat
        } else {
            Self::InPlaceOfChat
        }
    }
}

/// Where the open subagent is shown. In place of the chat, it is the conversation's active
/// thread. Beside it, the root thread stays active, since that has the message box.
#[derive(Default)]
pub(super) struct SubagentLayout {
    width: Option<Pixels>,
    beside: Option<acp_v2::SessionId>,
}

/// The active thread and the subagent beside it, given the ones shown now.
fn arrange(
    placement: SubagentPlacement,
    root: &acp_v2::SessionId,
    active: acp_v2::SessionId,
    beside: Option<acp_v2::SessionId>,
) -> (acp_v2::SessionId, Option<acp_v2::SessionId>) {
    let open_subagent = beside.or_else(|| (&active != root).then(|| active.clone()));
    match (placement, open_subagent) {
        (_, None) => (active, None),
        (SubagentPlacement::BesideChat, Some(subagent)) => (root.clone(), Some(subagent)),
        (SubagentPlacement::InPlaceOfChat, Some(subagent)) => (subagent, None),
    }
}

impl ConversationView {
    pub(super) fn is_wide(&self) -> bool {
        SubagentPlacement::for_width(self.subagent_layout.width) == SubagentPlacement::BesideChat
    }

    pub(super) fn subagent_beside(&self) -> Option<&acp_v2::SessionId> {
        self.subagent_layout.beside.as_ref()
    }

    pub(super) fn subagent_beside_view(&self) -> Option<Entity<ThreadView>> {
        self.thread_view(self.subagent_beside()?)
    }

    pub(super) fn forget_subagent_beside(&mut self) {
        self.subagent_layout.beside = None;
    }

    /// Moves the open subagent, if any, to where the panel's width puts it. Returns whether
    /// it moved.
    pub(super) fn arrange_subagent(&mut self) -> bool {
        let placement = SubagentPlacement::for_width(self.subagent_layout.width);
        let previous_beside = self.subagent_layout.beside.clone();
        let Some(root_session_id) = self.root_session_id.clone() else {
            return false;
        };
        let Some(connected) = self.as_connected_mut() else {
            return false;
        };
        let Some(active_session_id) = connected.active_id.clone() else {
            return false;
        };
        if !connected.threads.contains_key(&root_session_id) {
            return false;
        }
        let (active, beside) = arrange(
            placement,
            &root_session_id,
            active_session_id,
            previous_beside.clone(),
        );
        connected.active_id = Some(active);
        let moved = beside != previous_beside;
        self.subagent_layout.beside = beside;
        moved
    }

    fn panel_width_changed(&mut self, width: Pixels, window: &mut Window, cx: &mut Context<Self>) {
        if width <= Pixels::ZERO {
            return;
        }
        let was_wide = self.is_wide();
        self.subagent_layout.width = Some(width);
        if was_wide != self.is_wide() && self.is_side_chat_open() {
            cx.notify();
        }
        let chat_had_focus = self
            .root_thread_view()
            .is_some_and(|view| view.focus_handle(cx).contains_focused(window, cx));
        if !self.arrange_subagent() {
            return;
        }
        // The subagent now covers the chat, so focus can't stay in there.
        if chat_had_focus
            && self.subagent_beside().is_none()
            && let Some(subagent_view) = self.active_thread()
        {
            subagent_view
                .read(cx)
                .activation_focus_handle(cx)
                .focus(window, cx);
        }
        cx.emit(AcpServerViewEvent::ActiveThreadChanged);
        cx.notify();
    }

    pub(super) fn close_subagent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(root_session_id) = self.root_session_id.clone() {
            self.navigate_to_thread(root_session_id, window, cx);
        }
    }

    /// Reports the panel's width as it is laid out.
    pub(super) fn measure_panel_width(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let this = cx.entity().downgrade();
        let last_width = self.subagent_layout.width;
        canvas(
            move |bounds, window, cx| {
                let width = bounds.size.width;
                if last_width == Some(width) {
                    return;
                }
                window.defer(cx, move |window, cx| {
                    this.update(cx, |this, cx| this.panel_width_changed(width, window, cx))
                        .ok();
                });
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full()
    }

    pub(super) fn render_chat_and_subagent(
        &self,
        active_view: &Entity<ThreadView>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let (selector, side_view) = if let Some(subagent_view) = self.subagent_beside_view() {
            ("subagent-side-view", subagent_view.into_any_element())
        } else if let Some(side_chat) = self.open_side_chat().filter(|_| self.is_side_chat_beside())
        {
            ("side-chat-side-view", side_chat.clone().into_any_element())
        } else {
            return active_view.clone().into_any_element();
        };
        div()
            .flex()
            .flex_row()
            .size_full()
            .child(div().flex_1().min_w_0().h_full().child(active_view.clone()))
            .child(
                div()
                    .debug_selector(move || selector.into())
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .border_l_1()
                    .border_color(cx.theme().colors().border)
                    .child(side_view),
            )
            .into_any_element()
    }
}

impl ThreadView {
    /// Whether this subagent is shown next to the chat rather than in place of it.
    pub(super) fn is_beside_chat(&self, cx: &App) -> bool {
        self.server_view.upgrade().is_some_and(|server_view| {
            server_view.read(cx).subagent_beside() == Some(&self.session_id)
        })
    }

    pub(super) fn close_subagent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.server_view
            .update(cx, |server_view, cx| server_view.close_subagent(window, cx))
            .log_err();
    }

    fn model_name(&self, cx: &App) -> Option<SharedString> {
        if let Some(thread) = self.as_native_thread(cx) {
            return thread.read(cx).model().map(|model| model.name().0);
        }
        self.config_options_view
            .as_ref()?
            .read(cx)
            .current_model_name()
            .map(SharedString::from)
    }

    pub(super) fn render_subagent_header(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let parent_session_id = self.parent_session_id.clone()?;
        let summary = SubagentSummary::new(self.conversation.read(cx), self.thread.read(cx), cx);
        self.sync_subagent_elapsed_time(summary.phase.is_live(), cx);

        let is_beside_chat = self.is_beside_chat(cx);
        let parent_is_chat = self.server_view.upgrade().is_some_and(|server_view| {
            server_view.read(cx).root_session_id.as_ref() == Some(&parent_session_id)
        });
        let details = [
            self.model_name(cx).map(|name| name.to_string()),
            summary.elapsed.map(duration_alt_display),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
        let thread = self.thread.clone();

        Some(
            h_flex()
                .w_full()
                .flex_none()
                .h(Tab::container_height(cx))
                .px_1p5()
                .gap_2()
                .border_b_1()
                .border_color(cx.theme().colors().border)
                .bg(cx.theme().colors().editor_background.opacity(0.2))
                .when(!is_beside_chat || !parent_is_chat, |this| {
                    this.child(
                        div()
                            .flex_none()
                            .debug_selector(|| "subagent-back".into())
                            .child(
                                IconButton::new("subagent-back", IconName::ArrowLeft)
                                    .icon_size(IconSize::Small)
                                    .tooltip(Tooltip::text(if parent_is_chat {
                                        "Back to Chat"
                                    } else {
                                        "Back"
                                    }))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.server_view
                                            .update(cx, |server_view, cx| {
                                                server_view.navigate_to_thread(
                                                    parent_session_id.clone(),
                                                    window,
                                                    cx,
                                                );
                                            })
                                            .log_err();
                                    })),
                            ),
                    )
                })
                .child(summary.phase.dot())
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_2()
                        .child(
                            div()
                                .flex_initial()
                                .min_w_0()
                                .child(Label::new(summary.title.clone()).truncate()),
                        )
                        .when(!details.is_empty(), |this| {
                            this.child(
                                div().flex_none().child(
                                    Label::new(details)
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                ),
                            )
                        }),
                )
                .when(summary.can_stop, |this| {
                    this.child(
                        div()
                            .flex_none()
                            .debug_selector(|| "subagent-titlebar-stop".into())
                            .child(
                                Button::new("stop_subagent", "Stop")
                                    .style(ButtonStyle::Filled)
                                    .label_size(LabelSize::Small)
                                    .start_icon(
                                        Icon::new(IconName::Stop)
                                            .size(IconSize::Small)
                                            .color(Color::Muted),
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.cancel_thread(&thread, cx).detach();
                                    })),
                            ),
                    )
                })
                .when(is_beside_chat, |this| {
                    this.child(
                        div()
                            .flex_none()
                            .debug_selector(|| "subagent-close".into())
                            .child(
                                IconButton::new("subagent-close", IconName::Close)
                                    .icon_size(IconSize::Small)
                                    .tooltip(Tooltip::text("Close"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.close_subagent(window, cx);
                                    })),
                            ),
                    )
                })
                .into_any_element(),
        )
    }

    /// Takes the place of the message box, which a subagent doesn't have.
    pub(super) fn render_subagent_footer(&self, cx: &App) -> AnyElement {
        let is_live = SubagentSummary::new(self.conversation.read(cx), self.thread.read(cx), cx)
            .phase
            .is_live();
        div()
            .w_full()
            .flex_none()
            .mt_auto()
            .when(is_live, |this| {
                this.p_2().child(
                    div()
                        .debug_selector(|| "subagent-running-note".into())
                        .w_full()
                        .px_2()
                        .py_1p5()
                        .rounded_md()
                        .bg(cx.theme().colors().element_background)
                        .child(
                            Label::new("Its answer goes back to the main chat when it finishes.")
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                )
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wide_panel_shows_the_subagent_beside_the_chat() {
        for (width, placement) in [
            (None, SubagentPlacement::InPlaceOfChat),
            (Some(px(899.)), SubagentPlacement::InPlaceOfChat),
            (Some(px(900.)), SubagentPlacement::BesideChat),
        ] {
            assert_eq!(SubagentPlacement::for_width(width), placement, "{width:?}");
        }
    }

    #[test]
    fn resizing_keeps_the_same_subagent_open() {
        let root = acp_v2::SessionId::new("root");
        let child = acp_v2::SessionId::new("child");

        let beside = arrange(SubagentPlacement::BesideChat, &root, child.clone(), None);
        assert_eq!(beside, (root.clone(), Some(child.clone())));

        let in_place = arrange(SubagentPlacement::InPlaceOfChat, &root, beside.0, beside.1);
        assert_eq!(in_place, (child, None));

        for placement in [
            SubagentPlacement::BesideChat,
            SubagentPlacement::InPlaceOfChat,
        ] {
            assert_eq!(
                arrange(placement, &root, root.clone(), None),
                (root.clone(), None),
                "nothing opens on its own"
            );
        }
    }
}
