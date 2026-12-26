use std::path::PathBuf;

use anyhow::{Context as _, Result, bail};
use futures::{
    AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, FutureExt as _, StreamExt as _,
    channel::mpsc, io::BufReader,
};
use gpui::{App, AppContext as _, Task};
use serde_json::{Value, json};
use util::{
    ResultExt as _,
    command::{Child, Stdio},
};

use crate::{
    ClaudeAccount,
    session::{claude_command, claude_program},
};

const PROMPT: &str = "The user opened a side chat to ask about the conversation so far, which \
    goes on in the main chat without you. Tools that seem interrupted are still running there. \
    Answer briefly. You can read files, but not change anything, and nothing you say reaches \
    the main chat.";

pub struct SideChatOptions {
    pub account: ClaudeAccount,
    /// The chat that the questions are about. It stays unchanged.
    pub session_id: String,
    /// Claude Code finds the chat by the folder it was started in.
    pub working_directory: PathBuf,
    pub model: Option<String>,
}

#[derive(Debug, PartialEq)]
pub enum SideChatEvent {
    MessageStarted,
    Text(String),
    ToolUsed(String),
    Answered {
        error: Option<String>,
    },
    /// Claude is gone, so no more questions can be asked.
    Closed {
        error: String,
    },
}

enum Input {
    Question(String),
    Model(String),
    Stop,
}

/// A copy of a chat that is only kept in memory. Dropping it stops Claude.
pub struct SideChatSession {
    inputs: mpsc::UnboundedSender<Input>,
    _task: Task<()>,
}

impl SideChatSession {
    pub fn start(
        options: SideChatOptions,
        cx: &App,
    ) -> (Self, mpsc::UnboundedReceiver<SideChatEvent>) {
        let (inputs, input_receiver) = mpsc::unbounded();
        let (events, event_receiver) = mpsc::unbounded();
        let task = cx.background_spawn(async move {
            if let Err(error) = run(options, input_receiver, &events).await {
                events
                    .unbounded_send(SideChatEvent::Closed {
                        error: format!("{error:#}"),
                    })
                    .log_err();
            }
        });
        (
            Self {
                inputs,
                _task: task,
            },
            event_receiver,
        )
    }

    pub fn ask(&self, question: String) {
        self.send(Input::Question(question));
    }

    pub fn set_model(&self, model: String) {
        self.send(Input::Model(model));
    }

    pub fn stop(&self) {
        self.send(Input::Stop);
    }

    fn send(&self, input: Input) {
        // This only fails after Claude is gone, which `SideChatEvent::Closed` reports.
        self.inputs.unbounded_send(input).log_err();
    }
}

fn spawn(options: &SideChatOptions) -> Result<Child> {
    let mut command = claude_command(&claude_program()?, options.account.config_dir.as_deref());
    command
        .current_dir(&options.working_directory)
        .args(["-p", "--resume", &options.session_id])
        .args(["--fork-session", "--no-session-persistence"])
        .args(["--tools", "Read,Grep,Glob"])
        .args(["--strict-mcp-config", "--disable-slash-commands"])
        // The user's settings still apply, because they can forbid reading some files.
        .args(["--settings", r#"{"disableAllHooks":true}"#])
        .args(["--append-system-prompt", PROMPT])
        .args(["--input-format", "stream-json"])
        .args(["--output-format", "stream-json", "--verbose"])
        .arg("--include-partial-messages");
    if let Some(model) = &options.model {
        command.args(["--model", model]);
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("failed to start claude")
}

async fn run(
    options: SideChatOptions,
    mut inputs: mpsc::UnboundedReceiver<Input>,
    events: &mpsc::UnboundedSender<SideChatEvent>,
) -> Result<()> {
    let mut child = spawn(&options)?;
    let mut stdin = child.stdin.take().context("claude has no input")?;
    let stdout = child.stdout.take().context("claude has no output")?;
    let mut stderr = child.stderr.take().context("claude has no error output")?;
    let mut lines = BufReader::new(stdout).lines().fuse();

    loop {
        futures::select_biased! {
            input = inputs.next() => {
                let Some(input) = input else {
                    return Ok(());
                };
                stdin.write_all(format!("{}\n", message(input)).as_bytes()).await?;
                stdin.flush().await?;
            }
            line = lines.next() => {
                let Some(line) = line else {
                    let mut details = String::new();
                    stderr.read_to_string(&mut details).fuse().await?;
                    match details.trim() {
                        "" => bail!("Claude stopped unexpectedly"),
                        details => bail!("{details}"),
                    }
                };
                if let Some(event) = parse_event(&line?)
                    && events.unbounded_send(event).is_err()
                {
                    return Ok(());
                }
            }
        }
    }
}

fn message(input: Input) -> Value {
    let control = |request: Value| json!({ "type": "control_request", "request_id": "side_chat", "request": request });
    match input {
        Input::Question(question) => json!({
            "type": "user",
            "message": { "role": "user", "content": question },
        }),
        Input::Model(model) => control(json!({ "subtype": "set_model", "model": model })),
        Input::Stop => control(json!({ "subtype": "interrupt" })),
    }
}

fn parse_event(line: &str) -> Option<SideChatEvent> {
    let message = serde_json::from_str::<Value>(line).log_err()?;
    let text = |pointer: &str| message.pointer(pointer).and_then(Value::as_str);
    match text("/type")? {
        "stream_event" => match text("/event/type")? {
            "message_start" => Some(SideChatEvent::MessageStarted),
            "content_block_start" if text("/event/content_block/type") == Some("tool_use") => Some(
                SideChatEvent::ToolUsed(text("/event/content_block/name")?.to_string()),
            ),
            "content_block_delta" if text("/event/delta/type") == Some("text_delta") => {
                Some(SideChatEvent::Text(text("/event/delta/text")?.to_string()))
            }
            _ => None,
        },
        "result" => {
            let is_error = message["is_error"].as_bool().unwrap_or(false);
            Some(SideChatEvent::Answered {
                error: is_error.then(|| {
                    text("/result")
                        .or_else(|| text("/errors/0"))
                        .unwrap_or("Claude could not answer")
                        .to_string()
                }),
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_events_of_an_answer() {
        let events = [
            r#"{"type":"system","subtype":"init"}"#,
            r#"{"type":"stream_event","event":{"type":"message_start"}}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_start","content_block":{"type":"tool_use","name":"Read"}}}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"Hm"}}}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Teal"}}}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"Teal"}"#,
            r#"{"type":"result","subtype":"error_during_execution","is_error":true}"#,
        ]
        .into_iter()
        .filter_map(parse_event)
        .collect::<Vec<_>>();
        assert_eq!(
            events,
            [
                SideChatEvent::MessageStarted,
                SideChatEvent::ToolUsed("Read".into()),
                SideChatEvent::Text("Teal".into()),
                SideChatEvent::Answered { error: None },
                SideChatEvent::Answered {
                    error: Some("Claude could not answer".into())
                },
            ]
        );
    }
}
