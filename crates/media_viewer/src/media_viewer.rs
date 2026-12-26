//! Opens PDFs and videos in a tab, using the system's own decoders.

#[cfg(any(target_os = "macos", target_os = "windows"))]
mod media_view;
#[cfg(any(target_os = "macos", target_os = "windows"))]
mod pdf;
#[cfg(any(target_os = "macos", target_os = "windows"))]
mod video;

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod video {
    use gpui::{
        AnyElement, App, Context, EventEmitter, IntoElement, Render, SharedString, Task, Window,
    };
    use std::path::Path;

    pub enum VideoEvent {
        Failed,
        Stalled,
        DoubleClicked,
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    pub struct Playback {
        pub position: f64,
        pub is_playing: bool,
        pub is_muted: bool,
    }

    /// There is no player for this system, so every video fails.
    pub struct VideoView {
        _failure: Task<()>,
    }

    impl VideoView {
        pub fn from_path(
            _: &Path,
            _: impl Fn(&mut Window, &mut App) -> AnyElement + 'static,
            cx: &mut Context<Self>,
        ) -> Self {
            Self {
                _failure: cx.spawn(async move |this, cx| {
                    this.update(cx, |_, cx| cx.emit(VideoEvent::Failed)).ok();
                }),
            }
        }

        pub fn from_url(
            _: &str,
            _: &Path,
            render_actions: impl Fn(&mut Window, &mut App) -> AnyElement + 'static,
            cx: &mut Context<Self>,
        ) -> Self {
            Self::from_path(Path::new(""), render_actions, cx)
        }

        pub fn playback(&self) -> Playback {
            Playback::default()
        }

        pub fn restore(&mut self, _: Playback, _: &mut Context<Self>) {}

        pub fn was_ready(&self) -> bool {
            false
        }

        pub fn set_full_screen(&mut self, _: Option<SharedString>, _: &mut Context<Self>) {}

        pub fn toggle_playback(&mut self, _: &mut Context<Self>) {}

        pub fn play(&mut self, _: &mut Context<Self>) {}

        pub fn pause(&mut self, _: &mut Context<Self>) {}
    }

    impl EventEmitter<VideoEvent> for VideoView {}

    impl Render for VideoView {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            gpui::Empty
        }
    }
}

pub use video::{Playback, VideoEvent, VideoView};

use gpui::App;
use std::path::Path;

/// Whether files with this name open in the media viewer instead of the editor.
pub fn can_open(name: &Path) -> bool {
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    return media_view::MediaKind::for_path(name).is_some();
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = name;
        false
    }
}

/// Whether the system has a player for files with this name.
pub fn can_play_video(name: &Path) -> bool {
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    return media_view::MediaKind::for_path(name) == Some(media_view::MediaKind::Video);
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = name;
        false
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
pub fn init(cx: &mut App) {
    workspace::register_project_item::<media_view::MediaView>(cx);
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn init(_: &mut App) {}
