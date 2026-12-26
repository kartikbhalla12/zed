use super::*;
use editor::MultiBufferOffset;
use gpui::TextStyleRefinement;
use theme_settings::ThemeSettings;

/// What the user writes while the agent still starts, so that nobody has to wait for that. The
/// real message box needs a session, and takes this over once there is one.
pub(super) struct StartingMessage {
    editor: Entity<Editor>,
    /// Sent already, and goes out once the agent is ready.
    waiting: Option<SharedString>,
}

/// The text of a [`StartingMessage`], to continue in another window.
#[derive(Default)]
pub(super) struct StartingText {
    typed: String,
    waiting: Option<SharedString>,
}

impl StartingMessage {
    pub(super) fn new(window: &mut Window, cx: &mut Context<ConversationView>) -> Self {
        let font_size = ThemeSettings::get_global(cx).agent_message_font_size(cx);
        let editor = cx.new(|cx| {
            let mut editor = Editor::auto_height(
                AgentSettings::get_global(cx).message_editor_min_lines,
                AgentSettings::get_global(cx).set_message_editor_max_lines(),
                window,
                cx,
            );
            editor.set_text_style_refinement(TextStyleRefinement {
                font_size: Some(font_size.into()),
                ..Default::default()
            });
            editor
        });
        Self {
            editor,
            waiting: None,
        }
    }

    pub(super) fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }

    fn typed(&self, cx: &App) -> String {
        self.editor.read(cx).text(cx)
    }

    fn is_empty(&self, cx: &App) -> bool {
        self.waiting.is_none() && self.typed(cx).trim().is_empty()
    }

    fn set_typed(&self, text: String, cx: &mut App) {
        self.editor.update(cx, |editor, cx| {
            let end = editor.buffer().read(cx).len(cx);
            editor.edit([(MultiBufferOffset(0)..end, text)], cx);
        });
    }

    pub(super) fn take(&mut self, cx: &mut App) -> StartingText {
        let typed = self.typed(cx);
        if !typed.is_empty() {
            self.set_typed(String::new(), cx);
        }
        StartingText {
            typed,
            waiting: self.waiting.take(),
        }
    }

    pub(super) fn restore(&mut self, text: StartingText, cx: &mut App) {
        self.waiting = text.waiting;
        if !text.typed.is_empty() {
            self.set_typed(text.typed, cx);
        }
    }
}

impl ConversationView {
    fn send_starting_message(&mut self, cx: &mut Context<Self>) {
        let typed = self.starting_message.typed(cx);
        let typed = typed.trim();
        if typed.is_empty() {
            return;
        }
        let waiting = match self.starting_message.waiting.take() {
            Some(waiting) => format!("{waiting}\n\n{typed}"),
            None => typed.to_string(),
        };
        self.starting_message.waiting = Some(waiting.into());
        self.starting_message.set_typed(String::new(), cx);
        cx.notify();
    }

    fn edit_waiting_message(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(waiting) = self.starting_message.waiting.take() else {
            return;
        };
        let typed = self.starting_message.typed(cx);
        let text = if typed.trim().is_empty() {
            waiting.to_string()
        } else {
            format!("{waiting}\n\n{typed}")
        };
        self.starting_message.set_typed(text, cx);
        self.starting_message.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    /// Hands over to the real message box, and sends what waits.
    pub(super) fn deliver_starting_message(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(view) = self.root_thread_view() else {
            return;
        };
        let StartingText { typed, waiting } = self.starting_message.take(cx);
        if waiting.is_none() && typed.trim().is_empty() {
            return;
        }
        view.update(cx, |view, cx| {
            let is_read_only = view.message_editor.read(cx).editor().read(cx).read_only(cx);
            // Commands need the message box, and a busy agent its queue.
            let can_send = !is_read_only
                && view.thread.read(cx).status() != ThreadStatus::Generating
                && !waiting.as_ref().is_some_and(|text| text.starts_with('/'));
            let mut rest = typed;
            if let Some(waiting) = waiting {
                if can_send {
                    let contents = (vec![waiting.to_string().into()], Vec::new());
                    view.send_content(Task::ready(Ok(Some(contents))), false, window, cx);
                } else if rest.trim().is_empty() {
                    rest = waiting.to_string();
                } else {
                    rest = format!("{waiting}\n\n{rest}");
                }
            }
            if rest.trim().is_empty() || is_read_only {
                return;
            }
            view.message_editor.update(cx, |message_editor, cx| {
                let editor = message_editor.editor().clone();
                editor.update(cx, |editor, cx| {
                    let end = editor.buffer().read(cx).len(cx);
                    // A draft from before stays in front.
                    let separator = if end == MultiBufferOffset(0) {
                        ""
                    } else {
                        "\n\n"
                    };
                    editor.edit([(end..end, format!("{separator}{rest}"))], cx);
                });
                let end = message_editor.text(cx).len();
                message_editor.set_cursor_offset(end, window, cx);
            });
        });
    }

    fn render_waiting_message(
        &self,
        waiting: SharedString,
        has_failed: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let font_size = ThemeSettings::get_global(cx).agent_message_font_size(cx);
        v_flex()
            .debug_selector(|| "waiting-message".into())
            .w_full()
            .px_5()
            .pt_2()
            .gap_1()
            .items_end()
            .child(
                div()
                    .max_w(relative(0.85))
                    .px_3()
                    .py_2()
                    .rounded_xl()
                    .bg(cx.theme().colors().element_background)
                    .text_size(font_size)
                    .child(waiting),
            )
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Label::new(if has_failed {
                            "Not sent yet"
                        } else {
                            "Sends when Claude is ready"
                        })
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                    )
                    .child(
                        Button::new("edit-waiting-message", "Edit")
                            .label_size(LabelSize::Small)
                            .color(Color::Muted)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.edit_waiting_message(window, cx);
                            })),
                    ),
            )
    }

    fn render_starting_message_box(
        &self,
        has_failed: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let colors = cx.theme().colors();
        let is_empty = self.starting_message.typed(cx).trim().is_empty();
        let status = self
            .loading_status
            .clone()
            .unwrap_or_else(|| "Starting Claude…".into());
        // The same spacing as the real message box, so that nothing moves when that takes over.
        h_flex().w_full().py_2().justify_center().child(
            v_flex()
                .map(
                    |this| match AgentSettings::get_global(cx).max_content_width {
                        Some(max_width) => this.flex_basis(max_width),
                        None => this.w_full(),
                    },
                )
                .min_w_0()
                .px_2()
                .flex_shrink_1()
                .flex_grow_0()
                .child(
                    v_flex()
                        .key_context("AcpThread")
                        .debug_selector(|| "starting-message-box".into())
                        .on_action(cx.listener(|this, _: &Chat, _, cx| {
                            this.send_starting_message(cx);
                        }))
                        .w_full()
                        .justify_between()
                        .gap_1p5()
                        .p_1p5()
                        .rounded_xl()
                        .border_1()
                        .border_color(colors.border)
                        .bg(colors.editor_background)
                        .child(
                            div()
                                .w_full()
                                .pt_1()
                                .px_1()
                                .pr_6()
                                .child(self.starting_message.editor.clone()),
                        )
                        .child(
                            h_flex()
                                .w_full()
                                .justify_end()
                                .gap_1()
                                .when(!has_failed, |this| {
                                    this.child(
                                        LoadingLabel::new(status)
                                            .size(LabelSize::Small)
                                            .color(Color::Muted),
                                    )
                                })
                                .child(
                                    IconButton::new("send-starting-message", IconName::Send)
                                        .style(ButtonStyle::Filled)
                                        .disabled(is_empty)
                                        .icon_color(if is_empty {
                                            Color::Muted
                                        } else {
                                            Color::Accent
                                        })
                                        .tooltip(Tooltip::text("Send When Claude Is Ready"))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.send_starting_message(cx);
                                        })),
                                ),
                        ),
                ),
        )
    }

    pub(super) fn render_starting(&self, cx: &Context<Self>) -> AnyElement {
        let waiting = self.starting_message.waiting.clone();
        let is_older_chat = self.root_session_id.is_some();
        v_flex()
            .size_full()
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .when(is_older_chat && waiting.is_none(), |this| {
                        this.items_center().justify_center().child(
                            Label::new("Loading the chat…")
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                    })
                    .children(
                        waiting.map(|waiting| self.render_waiting_message(waiting, false, cx)),
                    ),
            )
            .child(self.render_starting_message_box(false, cx))
            .into_any_element()
    }

    /// Shows what was written before the agent failed to start, so that it isn't lost.
    pub(super) fn render_unsent_starting_message(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if self.starting_message.is_empty(cx) {
            return None;
        }
        let waiting = self.starting_message.waiting.clone();
        Some(
            v_flex()
                .w_full()
                .flex_none()
                .children(waiting.map(|waiting| self.render_waiting_message(waiting, true, cx)))
                .child(self.render_starting_message_box(true, cx))
                .into_any_element(),
        )
    }
}

#[cfg(test)]
impl ConversationView {
    pub(super) fn write_starting_message_for_test(
        &mut self,
        text: &str,
        send: bool,
        cx: &mut Context<Self>,
    ) {
        self.starting_message.set_typed(text.to_string(), cx);
        if send {
            self.send_starting_message(cx);
        }
    }
}
