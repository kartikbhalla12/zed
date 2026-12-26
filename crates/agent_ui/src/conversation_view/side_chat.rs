use super::*;
use claude_completion::{ClaudeAccount, SideChatEvent, SideChatOptions, SideChatSession};
use futures::StreamExt as _;
use gpui::AnyWindowHandle;
use theme_settings::ThemeSettings;
use ui::{ContextMenu, PopoverMenu, Tab};

const CARD_MAX_HEIGHT: Pixels = px(320.);
const DEFAULT_MODEL: &str = "default";

#[derive(PartialEq)]
enum AnswerState {
    Working,
    Done,
    Stopped,
    Failed(SharedString),
}

struct Exchange {
    quote: Option<SharedString>,
    question: SharedString,
    answer: Entity<Markdown>,
    /// Set until the first text of a message arrives, to keep messages apart.
    starts_paragraph: bool,
    files_read: usize,
    state: AnswerState,
}

/// Questions about a chat that don't become part of it.
pub(super) struct SideChat {
    conversation: WeakEntity<ConversationView>,
    input: Entity<Editor>,
    /// Editors belong to a window, and a chat can move to another one.
    input_window: AnyWindowHandle,
    pending_quote: Option<SharedString>,
    exchanges: Vec<Exchange>,
    session: Option<SideChatSession>,
    events_task: Option<Task<()>>,
    is_stopping: bool,
    model: Option<String>,
    scroll_handle: ScrollHandle,
}

impl SideChat {
    fn new(
        conversation: WeakEntity<ConversationView>,
        model: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            conversation,
            input: Self::create_input(String::new(), window, cx),
            input_window: window.window_handle(),
            pending_quote: None,
            exchanges: Vec::new(),
            session: None,
            events_task: None,
            is_stopping: false,
            model,
            scroll_handle: ScrollHandle::new(),
        }
    }

    fn create_input(text: String, window: &mut Window, cx: &mut Context<Self>) -> Entity<Editor> {
        cx.new(|cx| {
            let mut editor = Editor::auto_height(1, 8, window, cx);
            editor.set_placeholder_text("Ask about this chat…", window, cx);
            editor.set_text(text, window, cx);
            editor
        })
    }

    fn is_working(&self) -> bool {
        self.exchanges
            .last()
            .is_some_and(|exchange| exchange.state == AnswerState::Working)
    }

    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let question = self.input.read(cx).text(cx).trim().to_string();
        if question.is_empty() || self.is_working() {
            return;
        }
        if self.session.is_none() {
            let Some(options) = self
                .conversation
                .upgrade()
                .and_then(|conversation| conversation.read(cx).side_chat_options(cx))
            else {
                return;
            };
            self.start_session(options, cx);
        }
        let quote = self.pending_quote.take();
        let prompt = match &quote {
            Some(quote) => {
                let quote = quote
                    .lines()
                    .map(|line| format!("> {line}\n"))
                    .collect::<String>();
                format!("{quote}\n{question}")
            }
            None => question.clone(),
        };
        if let Some(session) = &self.session {
            session.ask(prompt);
        }
        let languages = self
            .conversation
            .upgrade()
            .map(|conversation| conversation.read(cx).project.read(cx).languages().clone());
        self.exchanges.push(Exchange {
            quote,
            question: question.into(),
            answer: cx.new(|cx| Markdown::new("".into(), languages, None, cx)),
            starts_paragraph: false,
            files_read: 0,
            state: AnswerState::Working,
        });
        self.input.update(cx, |input, cx| input.clear(window, cx));
        self.scroll_handle.scroll_to_bottom();
        cx.notify();
    }

    fn start_session(&mut self, mut options: SideChatOptions, cx: &mut Context<Self>) {
        options.model = self.model.clone().filter(|model| model != DEFAULT_MODEL);
        let (session, mut events) = SideChatSession::start(options, cx);
        self.session = Some(session);
        self.events_task = Some(cx.spawn(async move |this, cx| {
            while let Some(event) = events.next().await {
                if this
                    .update(cx, |this, cx| this.handle_event(event, cx))
                    .is_err()
                {
                    break;
                }
            }
        }));
    }

    fn handle_event(&mut self, event: SideChatEvent, cx: &mut Context<Self>) {
        if let SideChatEvent::Closed { .. } = &event {
            self.session = None;
        }
        let Some(exchange) = self
            .exchanges
            .last_mut()
            .filter(|exchange| exchange.state == AnswerState::Working)
        else {
            return;
        };
        let is_at_end =
            self.scroll_handle.offset().y <= -self.scroll_handle.max_offset().y + px(8.);
        match event {
            SideChatEvent::MessageStarted => exchange.starts_paragraph = true,
            SideChatEvent::Text(text) => {
                let starts_paragraph = std::mem::take(&mut exchange.starts_paragraph);
                exchange.answer.update(cx, |answer, cx| {
                    if starts_paragraph && !answer.source().is_empty() {
                        answer.append(&format!("\n\n{text}"), cx);
                    } else {
                        answer.append(&text, cx);
                    }
                });
            }
            SideChatEvent::ToolUsed(tool) => {
                if tool == "Read" {
                    exchange.files_read += 1;
                }
            }
            SideChatEvent::Answered { .. } if std::mem::take(&mut self.is_stopping) => {
                exchange.state = AnswerState::Stopped;
            }
            SideChatEvent::Answered { error: None } => exchange.state = AnswerState::Done,
            SideChatEvent::Answered { error: Some(error) } | SideChatEvent::Closed { error } => {
                exchange.state = AnswerState::Failed(error.into());
            }
        }
        if is_at_end {
            self.scroll_handle.scroll_to_bottom();
        }
        cx.notify();
    }

    /// The question ends when Claude confirms it, so that a next one can't get its answer.
    fn stop(&mut self) {
        if let Some(session) = &self.session {
            session.stop();
            self.is_stopping = true;
        }
    }

    fn clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.session = None;
        self.events_task = None;
        self.exchanges.clear();
        self.is_stopping = false;
        self.pending_quote = None;
        self.input.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    fn set_model(&mut self, model: String, cx: &mut Context<Self>) {
        if let Some(session) = &self.session {
            session.set_model(model.clone());
        }
        self.model = Some(model);
        cx.notify();
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let conversation = self.conversation.clone();
        window.defer(cx, move |window, cx| {
            conversation
                .update(cx, |conversation, cx| {
                    conversation.toggle_side_chat(window, cx);
                })
                .log_err();
        });
    }

    fn use_in_main_chat(&mut self, answer: String, window: &mut Window, cx: &mut Context<Self>) {
        let conversation = self.conversation.clone();
        window.defer(cx, move |window, cx| {
            let main_chat = conversation
                .read_with(cx, |conversation, _| conversation.root_thread_view())
                .log_err()
                .flatten();
            if let Some(main_chat) = main_chat {
                main_chat.update(cx, |main_chat, cx| main_chat.ask_about(&answer, window, cx));
            }
        });
    }

    fn render_header(&self, cx: &Context<Self>) -> impl IntoElement {
        h_flex()
            .flex_none()
            .w_full()
            .h(Tab::container_height(cx))
            .pl_2()
            .pr_1p5()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(
                Icon::new(IconName::Chat)
                    .size(IconSize::Small)
                    .color(Color::Accent),
            )
            .child(Label::new("Side chat"))
            .child(
                div().flex_1().min_w_0().child(
                    Label::new("Can read files, can’t change them")
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .truncate(),
                ),
            )
            .when(!self.exchanges.is_empty(), |this| {
                this.child(
                    IconButton::new("clear-side-chat", IconName::Eraser)
                        .icon_size(IconSize::Small)
                        .icon_color(Color::Muted)
                        .tooltip(Tooltip::text("Clear and Start Over"))
                        .on_click(cx.listener(|this, _, window, cx| this.clear(window, cx))),
                )
            })
            .child(
                IconButton::new("close-side-chat", IconName::Close)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::text("Close"))
                    .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
            )
    }

    fn render_quote(quote: SharedString, cx: &App) -> impl IntoElement {
        div()
            .pl_2()
            .border_l_2()
            .border_color(cx.theme().colors().text.opacity(0.2))
            .child(
                Label::new(quote)
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .line_clamp(3),
            )
    }

    fn render_exchange(
        &self,
        index: usize,
        exchange: &Exchange,
        conversation: &ConversationView,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let answer = exchange.answer.read(cx).source().clone();
        let files_read = exchange.files_read;
        v_flex()
            .w_full()
            .gap_2()
            .child(
                h_flex().w_full().justify_end().child(
                    v_flex()
                        .max_w(relative(0.85))
                        .px_3()
                        .py_2()
                        .gap_1p5()
                        .rounded_xl()
                        .bg(cx.theme().colors().element_background)
                        .children(
                            exchange
                                .quote
                                .clone()
                                .map(|quote| Self::render_quote(quote, cx)),
                        )
                        .child(
                            div()
                                .text_size(
                                    ThemeSettings::get_global(cx).agent_message_font_size(cx),
                                )
                                .child(exchange.question.clone()),
                        ),
                ),
            )
            .when(files_read > 0, |this| {
                this.child(
                    Label::new(if files_read == 1 {
                        "Read 1 file".to_string()
                    } else {
                        format!("Read {files_read} files")
                    })
                    .size(LabelSize::Small)
                    .color(Color::Muted),
                )
            })
            .when(!answer.is_empty(), |this| {
                this.child(render_agent_markdown(
                    exchange.answer.clone(),
                    MarkdownStyle::themed(MarkdownFont::Agent, window, cx),
                    &conversation.workspace,
                    &conversation.code_span_resolver,
                    cx,
                ))
            })
            .map(|this| match &exchange.state {
                AnswerState::Working => this.child(
                    LoadingLabel::new("Answering")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                ),
                AnswerState::Stopped => this.child(
                    Label::new("Stopped")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                ),
                AnswerState::Failed(error) => this.child(
                    Label::new(error.clone())
                        .size(LabelSize::Small)
                        .color(Color::Error),
                ),
                AnswerState::Done => this.child(
                    h_flex()
                        .gap_1()
                        .child(
                            Button::new(("use-in-main-chat", index), "Use in main chat")
                                .style(ButtonStyle::Filled)
                                .label_size(LabelSize::Small)
                                .start_icon(
                                    Icon::new(IconName::ReplyArrowRight)
                                        .size(IconSize::XSmall)
                                        .color(Color::Muted),
                                )
                                .on_click(cx.listener({
                                    let answer = answer.to_string();
                                    move |this, _, window, cx| {
                                        this.use_in_main_chat(answer.clone(), window, cx);
                                    }
                                })),
                        )
                        .child(
                            CopyButton::new(("copy-side-answer", index), answer)
                                .tooltip_label("Copy Answer"),
                        ),
                ),
            })
    }

    fn render_model_menu(
        &self,
        conversation: &ConversationView,
        cx: &Context<Self>,
    ) -> Option<impl IntoElement> {
        let models = conversation.side_chat_models(cx);
        let current = self.model.clone()?;
        let name = models
            .iter()
            .find(|(value, _)| *value == current)
            .map(|(_, name)| name.clone())?;
        let this = cx.weak_entity();
        Some(
            PopoverMenu::new("side-chat-model")
                .trigger(
                    Button::new("side-chat-model-button", name)
                        .label_size(LabelSize::Small)
                        .color(Color::Muted)
                        .end_icon(
                            Icon::new(IconName::ChevronDown)
                                .size(IconSize::XSmall)
                                .color(Color::Muted),
                        ),
                )
                .anchor(gpui::Anchor::BottomRight)
                .menu(move |window, cx| {
                    let models = models.clone();
                    let current = current.clone();
                    let this = this.clone();
                    Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                        for (value, name) in models {
                            let this = this.clone();
                            menu = menu.toggleable_entry(
                                name,
                                value == current,
                                ui::IconPosition::End,
                                None,
                                move |_, cx| {
                                    this.update(cx, |this, cx| this.set_model(value.clone(), cx))
                                        .log_err();
                                },
                            );
                        }
                        menu
                    }))
                }),
        )
    }

    fn render_input(
        &self,
        conversation: &ConversationView,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let colors = cx.theme().colors();
        let is_empty = self.input.read(cx).is_empty(cx);
        v_flex()
            .debug_selector(|| "side-chat-input".into())
            .w_full()
            .p_1p5()
            .gap_1p5()
            .rounded_xl()
            .border_1()
            .border_color(colors.border)
            .bg(colors.editor_background)
            .when_some(self.pending_quote.clone(), |this, quote| {
                this.child(
                    h_flex()
                        .items_start()
                        .pt_1()
                        .px_1()
                        .gap_1()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(Self::render_quote(quote, cx)),
                        )
                        .child(
                            IconButton::new("remove-side-chat-quote", IconName::Close)
                                .icon_size(IconSize::XSmall)
                                .icon_color(Color::Muted)
                                .tooltip(Tooltip::text("Remove"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.pending_quote = None;
                                    cx.notify();
                                })),
                        ),
                )
            })
            .child(div().pt_1().px_1().child(self.input.clone()))
            .child(
                h_flex()
                    .justify_end()
                    .gap_1()
                    .children(self.render_model_menu(conversation, cx))
                    .child(if self.is_working() {
                        IconButton::new("stop-side-chat", IconName::Stop)
                            .icon_color(Color::Error)
                            .style(ButtonStyle::Tinted(TintColor::Error))
                            .tooltip(Tooltip::text("Stop"))
                            .on_click(cx.listener(|this, _, _, _| this.stop()))
                    } else {
                        IconButton::new("send-side-chat", IconName::Send)
                            .style(ButtonStyle::Filled)
                            .disabled(is_empty)
                            .icon_color(if is_empty {
                                Color::Muted
                            } else {
                                Color::Accent
                            })
                            .tooltip(Tooltip::text("Ask"))
                            .on_click(cx.listener(|this, _, window, cx| this.send(window, cx)))
                    }),
            )
    }
}

impl Focusable for SideChat {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl Render for SideChat {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.input_window != window.window_handle() {
            let text = self.input.read(cx).text(cx);
            self.input = Self::create_input(text, window, cx);
            self.input_window = window.window_handle();
        }
        let Some(conversation) = self.conversation.upgrade() else {
            return div().into_any_element();
        };
        let conversation = conversation.read(cx);
        let is_beside_chat = conversation.is_side_chat_beside();
        let colors = cx.theme().colors();
        let exchanges = self
            .exchanges
            .iter()
            .enumerate()
            .map(|(index, exchange)| {
                self.render_exchange(index, exchange, conversation, window, cx)
                    .into_any_element()
            })
            .collect::<Vec<_>>();
        let has_exchanges = !exchanges.is_empty();

        v_flex()
            .key_context("SideChat")
            .debug_selector(move || {
                if is_beside_chat {
                    "side-chat-beside".into()
                } else {
                    "side-chat-card".into()
                }
            })
            .on_action(cx.listener(|this, _: &Chat, window, cx| this.send(window, cx)))
            .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| this.close(window, cx)))
            .on_action(
                cx.listener(|this, _: &editor::actions::Cancel, window, cx| this.close(window, cx)),
            )
            .w_full()
            .map(|this| {
                if is_beside_chat {
                    this.h_full()
                } else {
                    this.flex_none()
                        .rounded_xl()
                        .border_1()
                        .border_color(colors.border)
                        .bg(colors.editor_background)
                        .overflow_hidden()
                }
            })
            .child(self.render_header(cx))
            .when(has_exchanges, |this| {
                this.child(
                    v_flex()
                        .id("side-chat-messages")
                        .map(|this| {
                            if is_beside_chat {
                                this.flex_1().min_h_0()
                            } else {
                                this.max_h(CARD_MAX_HEIGHT)
                            }
                        })
                        .overflow_y_scroll()
                        .track_scroll(&self.scroll_handle)
                        .p_3()
                        .gap_4()
                        .children(exchanges),
                )
            })
            .when(!has_exchanges, |this| {
                this.child(
                    v_flex()
                        .when(is_beside_chat, |this| this.flex_1().min_h_0())
                        .items_center()
                        .justify_center()
                        .p_4()
                        .gap_1()
                        .child(Label::new("Ask anything about this chat"))
                        .child(
                            div().max_w(px(330.)).text_center().child(
                                Label::new(
                                    "It knows the chat so far. Claude keeps working, and nothing \
                                    is added to the main chat.",
                                )
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                            ),
                        ),
                )
            })
            .child(
                div()
                    .flex_none()
                    .p_2()
                    .child(self.render_input(conversation, cx)),
            )
            .into_any_element()
    }
}

impl ConversationView {
    fn side_chat_account(&self, cx: &App) -> Option<ClaudeAccount> {
        let agent_id = self.agent.agent_id();
        ClaudeAccount::all(cx)
            .into_iter()
            .find(|account| account.name == agent_id.0)
    }

    /// Only Claude Code can answer, and only about a chat that it has saved.
    pub(crate) fn can_open_side_chat(&self, cx: &App) -> bool {
        self.root_thread_view()
            .is_some_and(|view| !view.read(cx).thread.read(cx).entries().is_empty())
            && self.side_chat_account(cx).is_some()
    }

    fn side_chat_options(&self, cx: &App) -> Option<SideChatOptions> {
        let thread_view = self.root_thread_view()?;
        let working_directory = thread_view
            .read(cx)
            .thread
            .read(cx)
            .work_dirs()?
            .ordered_paths()
            .next()?
            .clone();
        Some(SideChatOptions {
            account: self.side_chat_account(cx)?,
            session_id: self.root_session_id.as_ref()?.0.to_string(),
            working_directory,
            model: None,
        })
    }

    fn side_chat_models(&self, cx: &App) -> Vec<(String, SharedString)> {
        self.root_thread_view()
            .and_then(|view| view.read(cx).config_options_view.clone())
            .map(|view| view.read(cx).models())
            .unwrap_or_default()
    }

    pub(crate) fn is_side_chat_open(&self) -> bool {
        self.is_side_chat_open
    }

    pub(super) fn open_side_chat(&self) -> Option<&Entity<SideChat>> {
        self.side_chat.as_ref().filter(|_| self.is_side_chat_open)
    }

    /// Otherwise it is a card above the message box.
    pub(super) fn is_side_chat_beside(&self) -> bool {
        self.is_side_chat_open && self.is_wide() && self.subagent_beside().is_none()
    }

    pub(super) fn adopt_side_chat(&self, cx: &mut Context<Self>) {
        let conversation = cx.weak_entity();
        if let Some(side_chat) = &self.side_chat {
            side_chat.update(cx, |side_chat, _| side_chat.conversation = conversation);
        }
    }

    pub(crate) fn toggle_side_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_side_chat_open {
            self.is_side_chat_open = false;
            if let Some(main_chat) = self.root_thread_view() {
                main_chat
                    .read(cx)
                    .activation_focus_handle(cx)
                    .focus(window, cx);
            }
            cx.emit(AcpServerViewEvent::ActiveThreadChanged);
            cx.notify();
        } else {
            self.show_side_chat(None, window, cx);
        }
    }

    pub(super) fn show_side_chat(
        &mut self,
        quote: Option<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_open_side_chat(cx) {
            return;
        }
        // In a narrow panel, a sub-agent covers the chat that the card belongs to.
        if self.subagent_beside().is_none() {
            self.close_subagent(window, cx);
        }
        let side_chat = match &self.side_chat {
            Some(side_chat) => side_chat.clone(),
            None => {
                let model = self
                    .root_thread_view()
                    .and_then(|view| view.read(cx).config_options_view.clone())
                    .and_then(|view| view.read(cx).current_model());
                let conversation = cx.weak_entity();
                let side_chat = cx.new(|cx| SideChat::new(conversation, model, window, cx));
                self.side_chat = Some(side_chat.clone());
                side_chat
            }
        };
        self.is_side_chat_open = true;
        side_chat.update(cx, |side_chat, cx| {
            if quote.is_some() {
                side_chat.pending_quote = quote;
            }
            cx.notify();
        });
        side_chat.focus_handle(cx).focus(window, cx);
        cx.emit(AcpServerViewEvent::ActiveThreadChanged);
        cx.notify();
    }
}

impl ThreadView {
    pub(super) fn render_side_chat_card(&self, cx: &App) -> Option<AnyElement> {
        if self.parent_session_id.is_some() {
            return None;
        }
        let conversation = self.server_view.upgrade()?;
        let conversation = conversation.read(cx);
        if conversation.is_side_chat_beside() {
            return None;
        }
        let side_chat = conversation.open_side_chat()?.clone();
        Some(
            div()
                .w_full()
                .flex_none()
                .px_2()
                .pt_2()
                .child(side_chat)
                .into_any_element(),
        )
    }

    pub(super) fn can_ask_in_side_chat(&self, cx: &App) -> bool {
        // This runs while the thread view is drawn, so the conversation can't read it.
        self.parent_session_id.is_none()
            && !self.thread.read(cx).entries().is_empty()
            && self
                .server_view
                .upgrade()
                .is_some_and(|conversation| conversation.read(cx).side_chat_account(cx).is_some())
    }

    pub(super) fn ask_in_side_chat(
        &mut self,
        quote: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_selection_bar(cx);
        let conversation = self.server_view.clone();
        window.defer(cx, move |window, cx| {
            conversation
                .update(cx, |conversation, cx| {
                    conversation.show_side_chat(Some(quote), window, cx);
                })
                .log_err();
        });
    }
}

#[cfg(test)]
impl SideChat {
    /// Adds a question without starting Claude.
    pub(super) fn ask_for_test(&mut self, question: &str, cx: &mut Context<Self>) {
        self.exchanges.push(Exchange {
            quote: self.pending_quote.take(),
            question: question.to_string().into(),
            answer: cx.new(|cx| Markdown::new("".into(), None, None, cx)),
            starts_paragraph: false,
            files_read: 0,
            state: AnswerState::Working,
        });
        cx.notify();
    }

    pub(super) fn receive_for_test(&mut self, event: SideChatEvent, cx: &mut Context<Self>) {
        self.handle_event(event, cx);
    }

    pub(super) fn last_answer_for_test(&self, cx: &App) -> Option<(String, bool)> {
        let exchange = self.exchanges.last()?;
        Some((
            exchange.answer.read(cx).source().to_string(),
            exchange.state == AnswerState::Done,
        ))
    }
}
