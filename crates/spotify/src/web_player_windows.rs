use super::WebPlayerEvent;
use anyhow::{Context as _, Result};
use futures::channel::mpsc::UnboundedSender;
use std::sync::mpsc;
use tao::{
    event::Event,
    event_loop::{ControlFlow, EventLoop, EventLoopBuilder, EventLoopProxy},
    platform::{
        run_return::EventLoopExtRunReturn as _,
        windows::{EventLoopBuilderExtWindows as _, WindowBuilderExtWindows as _},
    },
    window::WindowBuilder,
};
use util::ResultExt as _;
use wry::{
    NewWindowResponse, WebContext, WebViewBuilder, WebViewBuilderExtWindows as _, http::Response,
};

const PAGE: &str = include_str!("web_player.html");
const SCHEME: &str = "kade-spotify";
/// Windows turns the scheme into this address, which counts as encrypted. Spotify needs that.
const PAGE_ORIGIN: &str = "https://kade-spotify.localhost/";

enum Message {
    Run(String),
    Close,
}

pub(super) struct Page {
    messages: EventLoopProxy<Message>,
}

impl Page {
    pub(super) fn open(events: UnboundedSender<WebPlayerEvent>) -> Result<Self> {
        let (sender, messages) = mpsc::channel();
        // The page needs a thread that handles its window messages, and must not slow down Kade's.
        std::thread::Builder::new()
            .name("spotify player".into())
            .spawn(move || {
                let mut event_loop = EventLoopBuilder::with_user_event()
                    .with_any_thread(true)
                    .with_dpi_aware(false)
                    .build();
                if sender.send(event_loop.create_proxy()).is_err() {
                    return;
                }
                if let Err(error) = run(&mut event_loop, events.clone()) {
                    let error = format!("{error:#}");
                    send(&events, WebPlayerEvent::InitializationError(error));
                }
            })?;
        Ok(Self {
            messages: messages.recv().context("the player did not start")?,
        })
    }

    pub(super) fn run_script(&self, script: String) {
        // Not the error itself, which holds the script, and that can hold the token.
        if self.messages.send_event(Message::Run(script)).is_err() {
            log::warn!("The Spotify player has already ended");
        }
    }
}

impl Drop for Page {
    fn drop(&mut self) {
        if self.messages.send_event(Message::Close).is_err() {
            log::debug!("the Spotify player has already ended");
        }
    }
}

fn send(events: &UnboundedSender<WebPlayerEvent>, event: WebPlayerEvent) {
    if events.unbounded_send(event).is_err() {
        log::debug!("nothing listens to the Spotify player anymore");
    }
}

/// Returns when the page is dropped.
fn run(event_loop: &mut EventLoop<Message>, events: UnboundedSender<WebPlayerEvent>) -> Result<()> {
    let window = WindowBuilder::new()
        .with_title("Kade Spotify Player")
        .with_visible(false)
        .with_skip_taskbar(true)
        .build(event_loop)?;
    let mut context = WebContext::new(Some(paths::data_dir().join("spotify_player")));
    let page = WebViewBuilder::new_with_web_context(&mut context)
        .with_https_scheme(true)
        .with_custom_protocol(SCHEME.into(), |_, _| {
            let mut response = Response::new(PAGE.as_bytes().into());
            response.headers_mut().insert(
                "Content-Type",
                wry::http::HeaderValue::from_static("text/html; charset=utf-8"),
            );
            response
        })
        // `SCHEME://` is how the page is opened, before Windows turns it into the address.
        .with_navigation_handler(|url| {
            url.starts_with(PAGE_ORIGIN) || url == format!("{SCHEME}://localhost/")
        })
        .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
        .with_ipc_handler(move |request| {
            match serde_json::from_str::<WebPlayerEvent>(request.body()) {
                Ok(event) => send(&events, event),
                Err(error) => log::warn!("Unknown message of the Spotify player: {error}"),
            }
        })
        .with_autoplay(true)
        .with_url(format!("{SCHEME}://localhost/"))
        .build(&window)
        .context("Windows could not open the page of the player")?;
    event_loop.run_return(|event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::UserEvent(Message::Run(script)) => {
                page.evaluate_script(&script).log_err();
            }
            Event::UserEvent(Message::Close) => *control_flow = ControlFlow::Exit,
            _ => {}
        }
    });
    Ok(())
}
