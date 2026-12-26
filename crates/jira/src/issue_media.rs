//! The images and videos in the tab of an issue.

use crate::{
    attachment_media::{
        AttachmentImage, AttachmentVideo, AttachmentVideoEvent, full_screen_button, large_image,
    },
    client::{Attachment, AttachmentKind, Issue, JiraClient, MAX_PREVIEW_LENGTH},
    document::Document,
    full_screen::{FullScreen, FullScreenHost, MediaKey, full_screen_layer},
    issue_view::{IssueView, muted, small_icon},
    media_tab::{MediaContent, MediaTab},
};
use anyhow::{Result, ensure};
use collections::HashMap;
use futures::channel::mpsc::{UnboundedReceiver, unbounded};
use gpui::{
    AnyElement, App, AsyncWindowContext, Context, Entity, ImageFrame, ImageSource, KeyDownEvent,
    ObjectFit, RenderImage, SharedString, Subscription, Task, WeakEntity, Window, canvas, img,
    linear_color_stop, linear_gradient,
};
use image::{DynamicImage, ImageDecoder as _, ImageReader};
use markdown::Markdown;
use media_viewer::can_play_video;
use std::{
    cell::Cell,
    collections::VecDeque,
    io::Cursor,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use ui::{Tooltip, prelude::*};
use util::size::format_file_size;
use workspace::{OpenOptions, OpenVisible, Workspace};

pub(crate) const ATTACHMENTS_KEY: &str = "attachments";
const MAX_CONCURRENT_PREVIEWS: usize = 4;
const MAX_PREVIEW_MEMORY: u64 = 256 * 1024 * 1024;
const TILE_WIDTH: f32 = 200.;
const MAX_TILE_COLUMNS: usize = 4;
const TILE_HEIGHT: Pixels = px(130.);
const MAX_INLINE_IMAGE_HEIGHT: f32 = 480.;
/// Kept free until the size of an image is known.
const UNKNOWN_IMAGE_SIZE: (f32, f32) = (480., 270.);
/// On both sides of the texts together.
const TEXT_PADDING: f32 = 24.;
const INLINE_VIDEO_WIDTH: Pixels = px(320.);
const INLINE_VIDEO_HEIGHT: Pixels = px(180.);
const MIN_PLAYER_HEIGHT: f32 = 220.;
const MAX_PLAYER_HEIGHT: f32 = 520.;

/// A part of a description or comment.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum DocumentPart {
    Markdown(String),
    Media(InlineMedia),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct InlineMedia {
    pub attachment: Attachment,
    /// The size in pixels, if Jira says it.
    pub size: Option<(f32, f32)>,
}

pub(crate) enum TextPart {
    Markdown(Entity<Markdown>),
    Media(InlineMedia),
}

/// Media only say the name of their file, so those that could be several
/// attachments, or none, stay in the text.
pub(crate) fn document_parts(document: &Document, attachments: &[Attachment]) -> Vec<DocumentPart> {
    let mut parts = Vec::new();
    let push_text = |parts: &mut Vec<DocumentPart>, text: &str| {
        let text = text.trim_matches('\n');
        if !text.is_empty() {
            parts.push(DocumentPart::Markdown(text.to_string()));
        }
    };
    let mut written = 0;
    for media in &document.media {
        let mut same_name = attachments
            .iter()
            .filter(|attachment| attachment.name == media.file_name);
        let (Some(attachment), None) = (same_name.next(), same_name.next()) else {
            continue;
        };
        if attachment.kind() == AttachmentKind::Other {
            continue;
        }
        let Some(before) = document.markdown.get(written..media.range.start) else {
            continue;
        };
        push_text(&mut parts, before);
        parts.push(DocumentPart::Media(InlineMedia {
            attachment: attachment.clone(),
            size: media.size,
        }));
        written = media.range.end;
    }
    if let Some(rest) = document.markdown.get(written..) {
        push_text(&mut parts, rest);
    }
    parts
}

enum Preview {
    Waiting,
    Loading(#[allow(dead_code, reason = "dropping it cancels the request")] Task<()>),
    Ready(Arc<RenderImage>),
    /// There is none, or it can't be decoded.
    Unavailable,
}

/// Where a video was clicked: a text or the attachments, and the position in it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct MediaPlace {
    pub section: SharedString,
    pub index: usize,
}

struct Player {
    video: Entity<AttachmentVideo>,
    attachment: Attachment,
    place: MediaPlace,
    _subscription: Subscription,
}

/// The image that covers the issue.
struct ShownImage {
    image: Entity<AttachmentImage>,
    attachment: Attachment,
    _subscription: Subscription,
}

#[derive(Default)]
pub(crate) struct IssueMedia {
    /// By attachment.
    previews: HashMap<SharedString, Preview>,
    waiting_previews: VecDeque<Attachment>,
    player: Option<Player>,
    shown_image: Option<ShownImage>,
    /// Shows the image, or else the video, on the whole screen.
    full_screen: Option<FullScreen>,
}

impl IssueMedia {
    /// Images stay in the memory of the graphics card until they are dropped there.
    pub(crate) fn release(&mut self, cx: &mut App) {
        for (_, preview) in self.previews.drain() {
            drop_preview(preview, cx);
        }
        self.waiting_previews.clear();
        self.player = None;
        self.shown_image = None;
        if let Some(full_screen) = self.full_screen.take() {
            full_screen.restore_later(cx);
        }
    }

    fn preview(&self, attachment: &Attachment) -> Option<&Arc<RenderImage>> {
        match self.previews.get(&attachment.id)? {
            Preview::Ready(image) => Some(image),
            _ => None,
        }
    }

    fn is_unavailable(&self, attachment: &Attachment) -> bool {
        matches!(
            self.previews.get(&attachment.id),
            Some(Preview::Unavailable)
        )
    }
}

fn drop_preview(preview: Preview, cx: &mut App) {
    if let Preview::Ready(image) = preview {
        cx.drop_image(image, None);
    }
}

type OnProgress = Box<dyn Fn(u64) + Send>;

/// Runs a download in the background, and sends the percentage whenever it changes.
pub(crate) fn download_with_progress<T, Download>(
    size: u64,
    download: impl FnOnce(OnProgress) -> Download,
    cx: &App,
) -> (Task<Result<T>>, UnboundedReceiver<u32>)
where
    T: Send + 'static,
    Download: Future<Output = Result<T>> + Send + 'static,
{
    let (sender, receiver) = unbounded();
    let last_percent = Cell::new(0);
    let on_progress = Box::new(move |arrived| {
        let percent = percentage(arrived, size);
        if last_percent.replace(percent) != percent {
            // Nobody listens once the tab is closed.
            sender.unbounded_send(percent).ok();
        }
    });
    (cx.background_spawn(download(on_progress)), receiver)
}

fn percentage(arrived: u64, size: u64) -> u32 {
    if size == 0 {
        return 0;
    }
    (arrived.saturating_mul(100) / size).min(100) as u32
}

pub(crate) async fn open_in_tab(
    workspace: &WeakEntity<Workspace>,
    path: PathBuf,
    cx: &mut AsyncWindowContext,
) -> Result<()> {
    workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_abs_path(
                path,
                OpenOptions {
                    visible: Some(OpenVisible::None),
                    ..OpenOptions::default()
                },
                window,
                cx,
            )
        })?
        .await?;
    Ok(())
}

/// Only the first picture of an animation, scaled down to what a preview needs.
fn decode_preview(bytes: &[u8]) -> Result<RenderImage> {
    let mut decoder = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()?
        .into_decoder()?;
    let (width, height) = decoder.dimensions();
    ensure!(
        width > 0 && height > 0 && decoder.total_bytes() <= MAX_PREVIEW_MEMORY,
        "an image of {width}x{height} pixels is too large for a preview"
    );
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    if image.width().max(image.height()) > MAX_PREVIEW_LENGTH {
        image = image.thumbnail(MAX_PREVIEW_LENGTH, MAX_PREVIEW_LENGTH);
    }
    let frame = ImageFrame::from_rgba(image.into_rgba8(), Duration::ZERO)?;
    Ok(RenderImage::from_frames([frame]))
}

async fn load_preview(client: JiraClient, attachment: Attachment) -> Result<RenderImage> {
    decode_preview(&client.preview(&attachment).await?)
}

fn image_size(image: &RenderImage) -> (f32, f32) {
    let size = image.size(0);
    (size.width.0 as f32, size.height.0 as f32)
}

/// The size at which an image fits in a text. It is not left to the layout, which
/// ignores the ratio when it limits the width.
fn inline_image_size((width, height): (f32, f32), available_width: f32) -> gpui::Size<Pixels> {
    let ratio = (width / height).clamp(0.1, 20.);
    let width = width
        .min(MAX_INLINE_IMAGE_HEIGHT * ratio)
        .min(available_width);
    gpui::size(px(width), px(width / ratio))
}

fn player_height(width: Pixels) -> Pixels {
    px((f32::from(width) * 9. / 16.).clamp(MIN_PLAYER_HEIGHT, MAX_PLAYER_HEIGHT))
}

fn tile_columns(width: Pixels) -> usize {
    ((f32::from(width) / TILE_WIDTH) as usize).clamp(1, MAX_TILE_COLUMNS)
}

/// The position after moving by `by`, where the last one is followed by the first.
fn moved_position(position: usize, count: usize, by: isize) -> usize {
    (position as isize + by).rem_euclid(count.max(1) as isize) as usize
}

fn media_caption(name: &str, position: usize, count: usize) -> SharedString {
    format!("{name} · {} of {count}", position + 1).into()
}

impl FullScreenHost for IssueView {
    fn full_screen_mut(&mut self) -> &mut Option<FullScreen> {
        &mut self.media.full_screen
    }

    fn full_screen_changed(&mut self, is_full_screen: bool, cx: &mut Context<Self>) {
        // An image covers the video.
        let is_full_screen = is_full_screen && self.media.shown_image.is_none();
        if let Some(player) = &self.media.player {
            player
                .video
                .update(cx, |video, cx| video.set_full_screen(is_full_screen, cx));
        }
    }
}

impl IssueView {
    /// Drops what belongs to attachments or texts that are gone.
    pub(crate) fn update_media(&mut self, issue: &Issue, cx: &mut Context<Self>) {
        let exists = |id: &SharedString| {
            issue
                .attachments
                .iter()
                .any(|attachment| &attachment.id == id)
        };
        let previews = std::mem::take(&mut self.media.previews);
        for (id, preview) in previews {
            // The previews that failed get another chance.
            if exists(&id) && !matches!(preview, Preview::Unavailable) {
                self.media.previews.insert(id, preview);
            } else {
                drop_preview(preview, cx);
            }
        }
        self.media
            .waiting_previews
            .retain(|attachment| exists(&attachment.id));
        if self
            .media
            .shown_image
            .as_ref()
            .is_some_and(|image| !exists(&image.attachment.id))
        {
            self.media.shown_image = None;
        }

        let is_player_gone = self.media.player.as_ref().is_some_and(|player| {
            let place = &player.place;
            let is_visible = self.section_row(&place.section).is_some();
            let is_same = if place.section == ATTACHMENTS_KEY {
                exists(&player.attachment.id)
            } else {
                self.texts
                    .get(&place.section)
                    .and_then(|parts| parts.get(place.index))
                    .is_some_and(|part| {
                        matches!(part, TextPart::Media(media)
                            if media.attachment.id == player.attachment.id)
                    })
            };
            !is_visible || !is_same
        });
        if is_player_gone {
            self.media.player = None;
        }
        if self.media.shown_image.is_none() && self.media.player.is_none() {
            self.leave_full_screen_later(cx);
        }
    }

    fn remeasure_section(&self, section: &str) {
        if let Some(row) = self.section_row(section) {
            self.list_state.remeasure_items(row..row + 1);
        }
    }

    fn request_preview(&mut self, attachment: Attachment, cx: &mut Context<Self>) {
        // Texts have no height until they are parsed, so everything below them seems
        // to be visible at first. This is called again when they are drawn.
        let is_parsing = self.texts.values().flatten().any(
            |part| matches!(part, TextPart::Markdown(markdown) if markdown.read(cx).is_parsing()),
        );
        if is_parsing || self.media.previews.contains_key(&attachment.id) {
            return;
        }
        self.media
            .previews
            .insert(attachment.id.clone(), Preview::Waiting);
        self.media.waiting_previews.push_back(attachment);
        self.load_waiting_previews(cx);
    }

    fn load_waiting_previews(&mut self, cx: &mut Context<Self>) {
        let mut loading = self
            .media
            .previews
            .values()
            .filter(|preview| matches!(preview, Preview::Loading(_)))
            .count();
        while loading < MAX_CONCURRENT_PREVIEWS
            && let Some(attachment) = self.media.waiting_previews.pop_front()
        {
            loading += 1;
            let id = attachment.id.clone();
            let request =
                cx.background_spawn(load_preview(self.client.clone(), attachment.clone()));
            let task = cx.spawn(async move |this, cx| {
                let result = request.await;
                this.update(cx, |this, cx| {
                    let preview = match result {
                        Ok(image) => Preview::Ready(Arc::new(image)),
                        Err(error) => {
                            log::info!(
                                "No preview for the Jira attachment {}: {error:#}",
                                attachment.id
                            );
                            Preview::Unavailable
                        }
                    };
                    this.media.previews.insert(attachment.id.clone(), preview);
                    this.remeasure_texts_with(&attachment.id);
                    this.load_waiting_previews(cx);
                    cx.notify();
                })
                .ok();
            });
            self.media.previews.insert(id, Preview::Loading(task));
        }
    }

    /// The tiles of the attachments keep their size, but an image in a text gets its
    /// own size once it is known.
    fn remeasure_texts_with(&self, attachment_id: &str) {
        for (section, parts) in &self.texts {
            let has_it = parts.iter().any(|part| {
                matches!(part, TextPart::Media(media) if media.attachment.id == attachment_id)
            });
            if has_it {
                self.remeasure_section(section);
            }
        }
    }

    fn open_media(
        &mut self,
        attachment: Attachment,
        place: MediaPlace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match attachment.kind() {
            AttachmentKind::Video => self.play_video(attachment, place, window, cx),
            AttachmentKind::Image if !self.media.is_unavailable(&attachment) => {
                self.show_image(attachment, window, cx)
            }
            AttachmentKind::Image | AttachmentKind::Other => self.download(attachment, window, cx),
        }
    }

    // Videos

    fn play_video(
        &mut self,
        attachment: Attachment,
        place: MediaPlace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_video(cx);
        window.focus(&self.focus_handle, cx);
        let client = self.client.clone();
        let issue_url = self.client.issue_url(&self.key);
        let is_full_screen = self.media.full_screen.is_some();
        let video = cx.new(|cx| {
            let mut video = AttachmentVideo::new(client, attachment.clone(), issue_url, cx);
            video.set_full_screen(is_full_screen, cx);
            video
        });
        let subscription =
            cx.subscribe_in(&video, window, |this, _, event, window, cx| match event {
                AttachmentVideoEvent::Failed => {
                    if this.media.shown_image.is_none() {
                        this.leave_full_screen(window, cx);
                    }
                    if let Some(player) = &this.media.player {
                        this.remeasure_section(&player.place.section);
                    }
                    cx.notify();
                }
                AttachmentVideoEvent::ToggleFullScreen => this.toggle_full_screen(window, cx),
                AttachmentVideoEvent::OpenInTab => this.open_video_in_tab(window, cx),
                AttachmentVideoEvent::Close => this.close_video(cx),
            });
        let section = place.section.clone();
        self.media.player = Some(Player {
            video,
            attachment,
            place,
            _subscription: subscription,
        });
        self.remeasure_section(&section);
        cx.notify();
    }

    fn close_video(&mut self, cx: &mut Context<Self>) {
        if let Some(player) = self.media.player.take() {
            self.remeasure_section(&player.place.section);
            cx.notify();
        }
    }

    pub(crate) fn pause_video(&self, cx: &mut Context<Self>) {
        if let Some(player) = &self.media.player {
            player.video.update(cx, |video, cx| video.pause(cx));
        }
    }

    /// The tab takes over the player, so the video just goes on.
    fn open_video_in_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.leave_full_screen(window, cx);
        let Some(player) = self.media.player.take() else {
            return;
        };
        self.remeasure_section(&player.place.section);
        MediaTab::open(
            self.client.site().clone(),
            MediaContent::Video(player.video),
            self.workspace.clone(),
            window,
            cx,
        );
        cx.notify();
    }

    fn render_player(&self, player: &Player, cx: &mut Context<Self>) -> AnyElement {
        let is_elsewhere = self.media.full_screen.is_some() && self.media.shown_image.is_none();
        let video = player.video.clone();
        div()
            .w_full()
            .bg(cx.theme().colors().editor_background)
            // A message doesn't need the space of a video.
            .when(!video.read(cx).has_failed(), |this| {
                this.h(player_height(self.content_width))
            })
            .when(!is_elsewhere, |this| this.child(video))
            .into_any_element()
    }

    // Full screen and keys

    fn toggle_full_screen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.media.full_screen.is_some() {
            self.leave_full_screen(window, cx);
            return;
        }
        let can_enter = match (&self.media.shown_image, &self.media.player) {
            (Some(_), _) => true,
            (None, Some(player)) => !player.video.read(cx).has_failed(),
            (None, None) => false,
        };
        if can_enter {
            self.enter_full_screen(window, cx);
        }
    }

    /// Each step goes back to what was there before.
    pub(crate) fn cancel_media(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.media.full_screen.is_some() {
            self.leave_full_screen(window, cx);
        } else if self.media.shown_image.is_some() {
            self.close_image(window, cx);
        } else if self.media.player.is_some() && self.focus_handle.is_focused(window) {
            self.close_video(cx);
        } else {
            return false;
        }
        true
    }

    pub(crate) fn media_key_pressed(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The keys of the text fields in this tab arrive here as well.
        if !self.focus_handle.is_focused(window) {
            return;
        }
        let Some(key) = MediaKey::from_event(event) else {
            return;
        };
        let has_image = self.media.shown_image.is_some();
        let is_full_screen = self.media.full_screen.is_some();
        match (key, &self.media.player) {
            (MediaKey::Move(by), _) if is_full_screen => self.show_next_media(by, window, cx),
            (MediaKey::Move(by), _) if has_image => self.show_next_image(by, window, cx),
            (MediaKey::ToggleFullScreen, Some(_)) => self.toggle_full_screen(window, cx),
            (MediaKey::ToggleFullScreen, None) if has_image => self.toggle_full_screen(window, cx),
            (MediaKey::TogglePlayback, Some(player)) if !has_image => player
                .video
                .update(cx, |video, cx| video.toggle_playback(cx)),
            _ => return,
        }
        cx.stop_propagation();
    }

    /// The images and videos that can be shown on the whole screen.
    fn full_screen_media(&self) -> Vec<Attachment> {
        self.issue
            .iter()
            .flat_map(|issue| &issue.attachments)
            .filter(|attachment| match attachment.kind() {
                AttachmentKind::Image => self.can_show_image(attachment),
                AttachmentKind::Video => can_play_video(Path::new(attachment.name.as_ref())),
                AttachmentKind::Other => false,
            })
            .cloned()
            .collect()
    }

    fn show_next_media(&mut self, by: isize, window: &mut Window, cx: &mut Context<Self>) {
        let current = match (&self.media.shown_image, &self.media.player) {
            (Some(image), _) => &image.attachment,
            (None, Some(player)) => &player.attachment,
            (None, None) => return,
        };
        let media = self.full_screen_media();
        let position = media
            .iter()
            .position(|attachment| attachment.id == current.id)
            .unwrap_or_default();
        let Some(next) = media
            .get(moved_position(position, media.len(), by))
            .filter(|next| next.id != current.id)
            .cloned()
        else {
            return;
        };
        if next.kind() == AttachmentKind::Image {
            self.close_video(cx);
            self.show_image(next, window, cx);
            return;
        }
        self.media.shown_image = None;
        let index = self
            .issue
            .iter()
            .flat_map(|issue| &issue.attachments)
            .position(|attachment| attachment.id == next.id)
            .unwrap_or_default();
        let place = MediaPlace {
            section: ATTACHMENTS_KEY.into(),
            index,
        };
        self.play_video(next, place, window, cx);
        // Where it goes on after leaving full screen.
        if let Some(row) = self.section_row(ATTACHMENTS_KEY) {
            self.list_state.scroll_to_reveal_item(row);
        }
    }

    pub(crate) fn render_full_screen(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        self.media.full_screen.as_ref()?;
        let content = match (&self.media.shown_image, &self.media.player) {
            (Some(shown_image), _) => self.render_full_screen_image(shown_image, cx),
            (None, Some(player)) => player.video.clone().into_any_element(),
            (None, None) => return None,
        };
        Some(full_screen_layer(content, window))
    }

    fn render_full_screen_image(
        &self,
        shown_image: &ShownImage,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let media = self.full_screen_media();
        let position = media
            .iter()
            .position(|attachment| attachment.id == shown_image.attachment.id)
            .unwrap_or_default();
        let white = Color::Custom(gpui::white());
        let step_button = |id: &'static str, icon, tooltip: &'static str, by: isize| {
            IconButton::new(id, icon)
                .icon_color(white)
                .tooltip(Tooltip::text(tooltip))
                .on_click(
                    cx.listener(move |this, _, window, cx| this.show_next_media(by, window, cx)),
                )
        };
        let label = |text: SharedString| Label::new(text).size(LabelSize::Small).color(white);
        div()
            .relative()
            .size_full()
            .child(
                h_flex()
                    .size_full()
                    .justify_center()
                    .children(self.render_large_image(shown_image, cx)),
            )
            .when(media.len() > 1, |this| {
                this.child(
                    h_flex()
                        .absolute()
                        .left_4()
                        .top_0()
                        .h_full()
                        .child(step_button(
                            "previous-media",
                            IconName::ChevronLeft,
                            "Previous (Left Arrow)",
                            -1,
                        )),
                )
                .child(
                    h_flex()
                        .absolute()
                        .right_4()
                        .top_0()
                        .h_full()
                        .child(step_button(
                            "next-media",
                            IconName::ChevronRight,
                            "Next (Right Arrow)",
                            1,
                        )),
                )
            })
            .child(
                h_flex()
                    .absolute()
                    .bottom_0()
                    .left_0()
                    .w_full()
                    .justify_center()
                    .p_4()
                    .pt_12()
                    .gap_3()
                    .bg(linear_gradient(
                        180.,
                        linear_color_stop(gpui::black().opacity(0.), 0.),
                        linear_color_stop(gpui::black().opacity(0.75), 1.),
                    ))
                    .child(label(media_caption(
                        &shown_image.attachment.name,
                        position,
                        media.len(),
                    )))
                    .children(shown_image.image.read(cx).message().map(label))
                    .child(full_screen_button("image-full-screen", true).on_click(
                        cx.listener(|this, _, window, cx| this.toggle_full_screen(window, cx)),
                    )),
            )
            .into_any_element()
    }

    // Images

    /// Images without a preview open in a tab, unless they were opened before that
    /// was known.
    fn can_show_image(&self, attachment: &Attachment) -> bool {
        !self.media.is_unavailable(attachment)
            || self
                .media
                .shown_image
                .as_ref()
                .is_some_and(|image| image.attachment.id == attachment.id)
    }

    /// The images that can be shown over the issue.
    fn images(&self) -> Vec<Attachment> {
        self.issue
            .iter()
            .flat_map(|issue| &issue.attachments)
            .filter(|attachment| {
                attachment.kind() == AttachmentKind::Image && self.can_show_image(attachment)
            })
            .cloned()
            .collect()
    }

    fn show_image(&mut self, attachment: Attachment, window: &mut Window, cx: &mut Context<Self>) {
        self.pause_video(cx);
        // The keys are handled by the tab itself, so that they also work after
        // coming back from another tab.
        window.focus(&self.focus_handle, cx);
        let client = self.client.clone();
        let image = cx.new(|cx| AttachmentImage::new(client, attachment.clone(), cx));
        let subscription = cx.observe(&image, |_, _, cx| cx.notify());
        self.media.shown_image = Some(ShownImage {
            image,
            attachment,
            _subscription: subscription,
        });
        cx.notify();
    }

    /// The tab takes over the image, so it isn't loaded again.
    fn open_image_in_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.leave_full_screen(window, cx);
        let Some(shown_image) = self.media.shown_image.take() else {
            return;
        };
        cx.notify();
        // Other tabs may show what this one can't.
        if shown_image.image.read(cx).has_failed() {
            self.download(shown_image.attachment, window, cx);
            return;
        }
        MediaTab::open(
            self.client.site().clone(),
            MediaContent::Image(shown_image.image),
            self.workspace.clone(),
            window,
            cx,
        );
    }

    fn show_next_image(&mut self, by: isize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(shown_image) = &self.media.shown_image else {
            return;
        };
        let images = self.images();
        let position = images
            .iter()
            .position(|image| image.id == shown_image.attachment.id)
            .unwrap_or_default();
        if images.len() > 1
            && let Some(image) = images.get(moved_position(position, images.len(), by))
        {
            self.show_image(image.clone(), window, cx);
        }
    }

    fn close_image(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.media.shown_image = None;
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    /// The preview takes its place until it is loaded.
    fn render_large_image(
        &self,
        shown_image: &ShownImage,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let image = shown_image
            .image
            .read(cx)
            .image()
            .or_else(|| self.media.preview(&shown_image.attachment).cloned())?;
        let view = cx.weak_entity();
        Some(large_image(image, move |window, cx| {
            view.update(cx, |view, cx| view.toggle_full_screen(window, cx))
                .ok();
        }))
    }

    pub(crate) fn render_shown_image(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let shown_image = self.media.shown_image.as_ref()?;
        // It is drawn on the whole screen instead.
        if self.media.full_screen.is_some() {
            return None;
        }
        let images = self.images();
        let position = images
            .iter()
            .position(|image| image.id == shown_image.attachment.id)?;
        let message = shown_image.image.read(cx).message();
        let has_others = images.len() > 1;
        let step_button = |id: &'static str, icon, tooltip: &'static str, by: isize| {
            IconButton::new(id, icon)
                .tooltip(Tooltip::text(tooltip))
                .on_click(
                    cx.listener(move |this, _, window, cx| this.show_next_image(by, window, cx)),
                )
        };
        Some(
            v_flex()
                .id("shown-image")
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .occlude()
                .bg(cx.theme().colors().editor_background.opacity(0.96))
                .on_click(cx.listener(|this, _, window, cx| this.close_image(window, cx)))
                .child(
                    h_flex()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .p_3()
                        .gap_2()
                        .when(has_others, |this| {
                            this.child(step_button(
                                "previous-image",
                                IconName::ChevronLeft,
                                "Previous Image",
                                -1,
                            ))
                        })
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .h_full()
                                .justify_center()
                                .children(self.render_large_image(shown_image, cx)),
                        )
                        .when(has_others, |this| {
                            this.child(step_button(
                                "next-image",
                                IconName::ChevronRight,
                                "Next Image",
                                1,
                            ))
                        }),
                )
                .child(
                    h_flex()
                        .flex_none()
                        .flex_wrap()
                        .justify_center()
                        .px_3()
                        .pb_3()
                        .gap_3()
                        .child(muted(media_caption(
                            &shown_image.attachment.name,
                            position,
                            images.len(),
                        )))
                        .children(message.map(muted))
                        .child(
                            IconButton::new("open-image-in-tab", IconName::ArrowUpRight)
                                .icon_size(IconSize::Small)
                                .tooltip(Tooltip::text("Open in Tab"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_image_in_tab(window, cx)
                                })),
                        )
                        .child(full_screen_button("image-full-screen", false).on_click(
                            cx.listener(|this, _, window, cx| this.toggle_full_screen(window, cx)),
                        ))
                        .child(
                            IconButton::new("close-image", IconName::Close)
                                .icon_size(IconSize::Small)
                                .tooltip(Tooltip::text("Close (Escape)"))
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.close_image(window, cx)),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    // Tiles

    /// Fills its parent. The preview is only requested once this is really visible,
    /// because the list also lays out rows that are not.
    fn render_preview(&self, attachment: &Attachment, cx: &mut Context<Self>) -> AnyElement {
        let is_requested = self.media.previews.contains_key(&attachment.id);
        let is_video = attachment.kind() == AttachmentKind::Video;
        let progress = self.download_percent(&attachment.id).or_else(|| {
            let player = self.media.player.as_ref()?;
            (player.attachment.id == attachment.id)
                .then(|| player.video.read(cx).download_percent())?
        });
        let colors = cx.theme().colors();
        let view = cx.weak_entity();
        let requested = attachment.clone();
        h_flex()
            .relative()
            .size_full()
            .justify_center()
            .overflow_hidden()
            .rounded_md()
            .bg(colors.element_background)
            .map(|this| match self.media.preview(attachment) {
                Some(image) => this.child(
                    img(ImageSource::Render(image.clone()))
                        .size_full()
                        .rounded_md()
                        .object_fit(ObjectFit::Cover),
                ),
                None if is_video => this,
                None => this.child(small_icon(IconName::Image)),
            })
            .when(is_video, |this| {
                this.child(
                    h_flex()
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full()
                        .justify_center()
                        .child(
                            h_flex()
                                .size_10()
                                .justify_center()
                                .rounded_full()
                                .bg(gpui::black().opacity(0.6))
                                .child(
                                    Icon::new(IconName::PlayFilled)
                                        .color(Color::Custom(gpui::white())),
                                ),
                        ),
                )
            })
            .when_some(progress, |this, percent| {
                this.child(
                    div()
                        .absolute()
                        .bottom_1()
                        .left_1()
                        .px_1()
                        .rounded_sm()
                        .bg(colors.editor_background)
                        .child(muted(format!("Downloading… {percent}%"))),
                )
            })
            .when(!is_requested, |this| {
                this.child(
                    canvas(
                        move |bounds, window, cx| {
                            if window.content_mask().bounds.intersects(&bounds) {
                                cx.defer(move |cx| {
                                    view.update(cx, |view, cx| view.request_preview(requested, cx))
                                        .ok();
                                });
                            }
                        },
                        |_, _, _, _| {},
                    )
                    .absolute()
                    .size_full(),
                )
            })
            .into_any_element()
    }

    fn render_tile(
        &self,
        attachment: &Attachment,
        index: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let clicked = attachment.clone();
        let place = MediaPlace {
            section: ATTACHMENTS_KEY.into(),
            index,
        };
        v_flex()
            .id(("media-tile", index))
            .min_w_0()
            .gap_0p5()
            .cursor_pointer()
            .child(
                div()
                    .w_full()
                    .h(TILE_HEIGHT)
                    .child(self.render_preview(attachment, cx)),
            )
            .child(
                Label::new(attachment.name.clone())
                    .size(LabelSize::Small)
                    .truncate(),
            )
            .child(muted(format_file_size(attachment.size, true)))
            .tooltip(Tooltip::text(attachment.name.clone()))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.open_media(clicked.clone(), place.clone(), window, cx)
            }))
            .into_any_element()
    }

    /// The images and videos of the attachments. The video that plays takes the
    /// place of the row of tiles that it was in.
    pub(crate) fn render_tiles(&self, issue: &Issue, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut tiles: Vec<_> = issue
            .attachments
            .iter()
            .enumerate()
            .filter(|(_, attachment)| attachment.kind() != AttachmentKind::Other)
            .collect();
        let columns = tile_columns(self.content_width);
        let player = self
            .media
            .player
            .as_ref()
            .filter(|player| player.place.section == ATTACHMENTS_KEY);
        let playing_position = player.and_then(|player| {
            tiles
                .iter()
                .position(|(_, attachment)| attachment.id == player.attachment.id)
        });
        let after = match playing_position {
            Some(position) => {
                tiles.remove(position);
                tiles.split_off(position / columns * columns)
            }
            None => Vec::new(),
        };
        let grid = |tiles: Vec<(usize, &Attachment)>, cx: &mut Context<Self>| {
            (!tiles.is_empty()).then(|| {
                div()
                    .grid()
                    .grid_cols(columns as u16)
                    .w_full()
                    .p_3()
                    .gap_3()
                    .children(
                        tiles
                            .into_iter()
                            .map(|(index, attachment)| self.render_tile(attachment, index, cx)),
                    )
                    .into_any_element()
            })
        };
        let mut elements = Vec::new();
        elements.extend(grid(tiles, cx));
        if playing_position.is_some() {
            elements.extend(player.map(|player| self.render_player(player, cx)));
        }
        elements.extend(grid(after, cx));
        elements
    }

    pub(crate) fn render_inline_media(
        &self,
        media: &InlineMedia,
        place: MediaPlace,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let attachment = &media.attachment;
        if let Some(player) = &self.media.player
            && player.place == place
        {
            return self.render_player(player, cx);
        }
        let id = SharedString::from(format!("media-{}-{}", place.section, place.index));
        let is_video = attachment.kind() == AttachmentKind::Video;
        if !is_video && self.media.is_unavailable(attachment) {
            return self.render_file(id, attachment, cx);
        }
        let clicked = attachment.clone();
        let size = media
            .size
            .or_else(|| {
                self.media
                    .preview(attachment)
                    .map(|image| image_size(image))
            })
            .unwrap_or(UNKNOWN_IMAGE_SIZE);
        let available_width = (f32::from(self.content_width) - TEXT_PADDING).max(1.);
        let size = inline_image_size(size, available_width);
        div()
            .id(id)
            .max_w_full()
            .map(|this| {
                if is_video {
                    this.w(INLINE_VIDEO_WIDTH).h(INLINE_VIDEO_HEIGHT)
                } else {
                    this.w(size.width).h(size.height)
                }
            })
            .cursor_pointer()
            .child(self.render_preview(attachment, cx))
            .tooltip(Tooltip::text(attachment.name.clone()))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.open_media(clicked.clone(), place.clone(), window, cx)
            }))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        client::tests::{answer_load, fake_client, sent_urls},
        document::Media,
        store::JiraStore,
    };
    use futures::StreamExt as _;
    use gpui::{Focusable as _, ListOffset, TestAppContext, VisualTestContext};
    use pretty_assertions::assert_eq;
    use project::Project;
    use serde_json::{Value, json};
    use workspace::{AppState, MultiWorkspace};

    fn attachment(id: &str, name: &str) -> Attachment {
        Attachment {
            id: id.to_string().into(),
            name: name.to_string().into(),
            size: 10,
            mime_type: None,
        }
    }

    fn document(names: &[&str]) -> Document {
        let mut markdown = "Before".to_string();
        let mut media = Vec::new();
        for name in names {
            markdown.push_str("\n\n");
            let start = markdown.len();
            markdown.push_str(&format!("*Attachment: {name}*"));
            media.push(Media {
                range: start..markdown.len(),
                file_name: name.to_string(),
                size: None,
            });
        }
        markdown.push_str("\n\nAfter");
        Document {
            markdown,
            can_edit: false,
            media,
        }
    }

    #[test]
    fn test_document_parts() {
        let attachments = [
            attachment("1", "a.png"),
            attachment("2", "twice.png"),
            attachment("3", "twice.png"),
            attachment("4", "b.mp4"),
            attachment("5", "notes.pdf"),
        ];
        let markdown = |text: &str| DocumentPart::Markdown(text.to_string());
        let media = |attachment: &Attachment| {
            DocumentPart::Media(InlineMedia {
                attachment: attachment.clone(),
                size: None,
            })
        };
        assert_eq!(
            document_parts(&document(&["a.png", "b.mp4"]), &attachments),
            [
                markdown("Before"),
                media(&attachments[0]),
                media(&attachments[3]),
                markdown("After"),
            ]
        );
        // The text stays where the attachment is not clear.
        assert_eq!(
            document_parts(
                &document(&["twice.png", "gone.png", "a.png", "notes.pdf"]),
                &attachments
            ),
            [
                markdown("Before\n\n*Attachment: twice.png*\n\n*Attachment: gone.png*"),
                media(&attachments[0]),
                markdown("*Attachment: notes.pdf*\n\nAfter"),
            ]
        );
        assert_eq!(
            document_parts(&document(&[]), &attachments),
            [markdown("Before\n\nAfter")]
        );
    }

    #[test]
    fn test_sizes() {
        let inline = |size| {
            let size = inline_image_size(size, 600.);
            (f32::from(size.width), f32::from(size.height))
        };
        assert_eq!(inline((500., 250.)), (500., 250.));
        assert_eq!(inline((1200., 600.)), (600., 300.));
        assert_eq!(inline((960., 960.)), (480., 480.));
        assert_eq!(inline((16., 16.)), (16., 16.));
        assert_eq!(player_height(px(640.)), px(360.));
        assert_eq!(player_height(px(3000.)), px(MAX_PLAYER_HEIGHT));
        assert_eq!(tile_columns(px(0.)), 1);
        assert_eq!(tile_columns(px(650.)), 3);
        assert_eq!(tile_columns(px(5000.)), MAX_TILE_COLUMNS);
        assert_eq!(moved_position(0, 3, -1), 2);
        assert_eq!(moved_position(2, 3, 1), 0);
        assert_eq!(percentage(50, 200), 25);
        assert_eq!(percentage(300, 200), 100);
        assert_eq!(percentage(1, 0), 0);
    }

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Cursor::new(Vec::new());
        DynamicImage::new_rgba8(width, height)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .expect("the image should be written");
        bytes.into_inner()
    }

    #[test]
    fn test_decode_preview() {
        let size = |bytes: &[u8]| decode_preview(bytes).ok().map(|image| image_size(&image));
        assert_eq!(size(&png(30, 20)), Some((30., 20.)));
        assert_eq!(size(&png(2400, 600)), Some((1200., 300.)));
        assert_eq!(size(b"not an image"), None);
    }

    #[gpui::test]
    async fn test_progress_is_sent_when_it_changes(cx: &mut TestAppContext) {
        let (request, progress) = cx.update(|cx| {
            download_with_progress(
                200,
                |on_progress| async move {
                    for arrived in [1, 2, 3, 100, 200] {
                        on_progress(arrived);
                    }
                    anyhow::Ok("done")
                },
                cx,
            )
        });
        assert_eq!(progress.collect::<Vec<_>>().await, [1, 50, 100]);
        assert_eq!(request.await.ok(), Some("done"));
    }

    fn answer(url: &str, description: &Value) -> (u16, Value) {
        if url.contains("/attachment/") {
            return (200, json!({ "bytes": png(40, 20) }));
        }
        let (status, mut response) = answer_load(url);
        if response.get("editmeta").is_some() {
            response["fields"]["description"] = description.clone();
            response["fields"]["attachment"] = json!([
                { "id": 5, "filename": "a.png", "size": 12 },
                { "id": 6, "filename": "clip.webm", "size": 12 },
                { "id": 7, "filename": "b.png", "size": 12 },
                { "id": 8, "filename": "notes.txt", "size": 12 },
                { "id": 9, "filename": "clip.mp4", "size": 12 },
            ]);
        }
        (status, response)
    }

    async fn open_issue(
        description: Value,
        cx: &mut TestAppContext,
    ) -> (
        Entity<IssueView>,
        crate::client::tests::Requests,
        &mut VisualTestContext,
    ) {
        let app_state = cx.update(|cx| {
            let app_state = AppState::test(cx);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            app_state
        });
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (client, requests) = fake_client(move |url, _| answer(url, &description));
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |multi, _| multi.workspace().clone());
        let view = workspace.update_in(cx, |workspace, window, cx| {
            let store = cx.new(|cx| JiraStore::new(window, cx));
            let weak_workspace = workspace.weak_handle();
            let view = cx.new(|cx| {
                IssueView::new(
                    client,
                    store,
                    project,
                    weak_workspace,
                    "SHOP-1".into(),
                    window,
                    cx,
                )
            });
            workspace.add_item_to_active_pane(Box::new(view.clone()), None, true, window, cx);
            view
        });
        cx.run_until_parked();
        (view, requests, cx)
    }

    fn shown_image(view: &IssueView) -> Option<String> {
        let image = view.media.shown_image.as_ref()?;
        Some(image.attachment.id.to_string())
    }

    fn playing_video(view: &IssueView) -> Option<String> {
        let player = view.media.player.as_ref()?;
        Some(player.attachment.id.to_string())
    }

    fn state(view: &IssueView) -> (Option<String>, Option<String>, bool) {
        (
            shown_image(view),
            playing_video(view),
            view.media.full_screen.is_some(),
        )
    }

    fn attachment_at(view: &IssueView, index: usize) -> Attachment {
        view.issue
            .as_ref()
            .and_then(|issue| issue.attachments.get(index))
            .expect("there should be an attachment")
            .clone()
    }

    fn place(index: usize) -> MediaPlace {
        MediaPlace {
            section: ATTACHMENTS_KEY.into(),
            index,
        }
    }

    fn media_tabs(view: &Entity<IssueView>, cx: &mut VisualTestContext) -> Vec<Entity<MediaTab>> {
        let workspace = view.read_with(cx, |view, _| view.workspace.clone());
        workspace
            .read_with(cx, |workspace, cx| workspace.items_of_type(cx).collect())
            .expect("the workspace should exist")
    }

    fn paragraphs(count: usize) -> Vec<Value> {
        (0..count)
            .map(
                |_| json!({ "type": "paragraph", "content": [{ "type": "text", "text": "Text" }] }),
            )
            .collect()
    }

    fn attachment_requests(requests: &crate::client::tests::Requests) -> usize {
        sent_urls(requests)
            .iter()
            .filter(|url| url.contains("/attachment/"))
            .count()
    }

    fn open_attachment(
        view: &Entity<IssueView>,
        section: &'static str,
        index: usize,
        cx: &mut VisualTestContext,
    ) {
        view.update_in(cx, |view, window, cx| {
            let attachment = view
                .issue
                .as_ref()
                .and_then(|issue| issue.attachments.get(index))
                .expect("there should be an attachment")
                .clone();
            let place = MediaPlace {
                section: section.into(),
                index,
            };
            view.open_media(attachment, place, window, cx);
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn test_previews_wait_until_they_are_visible(cx: &mut TestAppContext) {
        let description = json!({ "type": "doc", "version": 1, "content": paragraphs(80) });
        let (view, requests, cx) = open_issue(description, cx).await;
        assert_eq!(attachment_requests(&requests), 0);

        view.update(cx, |view, cx| {
            let row = view
                .section_row(ATTACHMENTS_KEY)
                .expect("there should be attachments");
            view.list_state.scroll_to(ListOffset {
                item_ix: row,
                offset_in_item: px(0.),
            });
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(attachment_requests(&requests), 4);
        view.read_with(cx, |view, _| {
            assert!(
                view.media
                    .previews
                    .values()
                    .all(|preview| matches!(preview, Preview::Ready(_)))
            );
        });
    }

    #[gpui::test]
    async fn test_images_in_texts_keep_their_ratio(cx: &mut TestAppContext) {
        let mut content = paragraphs(1);
        content.push(json!({ "type": "mediaSingle", "content": [{
            "type": "media", "attrs": { "type": "file", "alt": "a.png" },
        }] }));
        let description = json!({ "type": "doc", "version": 1, "content": content });
        let (view, _, cx) = open_issue(description, cx).await;
        let mut row_height = |new_size: Option<(f32, f32)>| {
            view.update(cx, |view, cx| {
                for part in view.texts.values_mut().flatten() {
                    if let TextPart::Media(media) = part {
                        media.size = new_size;
                    }
                }
                cx.notify();
            });
            cx.run_until_parked();
            view.read_with(cx, |view, _| {
                let bounds = view
                    .list_state
                    .bounds_for_item(0)
                    .expect("the description should be visible");
                (f32::from(bounds.size.height), f32::from(bounds.size.width))
            })
        };
        // Jira doesn't say the size, so it is the one of the preview.
        let (height, width) = row_height(None);
        let text_height = height - 20.;
        assert_eq!(row_height(Some((200., 100.))).0, text_height + 100.);
        // Both the row and the card have a margin.
        let available = width - 2. * 16. - 2. * 12. - 2.;
        let height = row_height(Some((8000., 1000.))).0 - text_height;
        assert!(
            (height - available / 8.).abs() <= 2.,
            "{height} in {available}"
        );
    }

    #[gpui::test]
    async fn test_images_open_over_the_issue(cx: &mut TestAppContext) {
        let mut content = paragraphs(1);
        content.push(json!({ "type": "mediaSingle", "content": [{
            "type": "media",
            "attrs": { "type": "file", "alt": "a.png", "width": 200, "height": 100 },
        }] }));
        let description = json!({ "type": "doc", "version": 1, "content": content });
        let (view, _, cx) = open_issue(description, cx).await;

        open_attachment(&view, ATTACHMENTS_KEY, 0, cx);
        view.read_with(cx, |view, cx| {
            assert_eq!(shown_image(view).as_deref(), Some("5"));
            let image = view
                .media
                .shown_image
                .as_ref()
                .and_then(|shown_image| shown_image.image.read(cx).image());
            assert!(image.is_some());
        });
        cx.simulate_keystrokes("right");
        view.read_with(cx, |view, _| {
            assert_eq!(shown_image(view).as_deref(), Some("7"))
        });
        cx.dispatch_action(menu::Cancel);
        view.update_in(cx, |view, window, cx| {
            assert_eq!(shown_image(view), None);
            assert!(view.focus_handle(cx).is_focused(window));
        });
    }

    #[gpui::test]
    async fn test_video_in_an_unknown_format(cx: &mut TestAppContext) {
        let description = json!({ "type": "doc", "version": 1, "content": paragraphs(1) });
        let (view, requests, cx) = open_issue(description, cx).await;
        let loaded = attachment_requests(&requests);
        open_attachment(&view, ATTACHMENTS_KEY, 1, cx);
        view.update(cx, |view, cx| {
            let player = view
                .media
                .player
                .as_ref()
                .expect("there should be a player");
            assert!(player.video.read(cx).has_failed());
            view.close_video(cx);
            assert!(view.media.player.is_none());
        });
        assert_eq!(attachment_requests(&requests), loaded);
    }

    fn no_description() -> Value {
        json!({ "type": "doc", "version": 1, "content": paragraphs(1) })
    }

    #[gpui::test]
    #[cfg_attr(
        not(any(target_os = "macos", target_os = "windows")),
        ignore = "videos only play on macOS and Windows"
    )]
    async fn test_escape_leaves_one_step_at_a_time(cx: &mut TestAppContext) {
        let (view, _, cx) = open_issue(no_description(), cx).await;
        let id = |id: &str| Some(id.to_string());
        open_attachment(&view, ATTACHMENTS_KEY, 0, cx);
        cx.simulate_keystrokes("f");
        view.read_with(cx, |view, _| assert_eq!(state(view), (id("5"), None, true)));
        cx.dispatch_action(menu::Cancel);
        view.read_with(cx, |view, _| {
            assert_eq!(state(view), (id("5"), None, false))
        });
        cx.simulate_keystrokes("f f");
        view.read_with(cx, |view, _| {
            assert_eq!(state(view), (id("5"), None, false))
        });
        cx.dispatch_action(menu::Cancel);
        view.read_with(cx, |view, _| assert_eq!(state(view), (None, None, false)));

        // There is no player in tests, so this happens before the video fails.
        view.update_in(cx, |view, window, cx| {
            view.open_media(attachment_at(view, 4), place(4), window, cx);
            view.toggle_full_screen(window, cx);
            assert_eq!(state(view), (None, id("9"), true));
            assert!(view.cancel_media(window, cx));
            assert_eq!(state(view), (None, id("9"), false));
            assert!(view.cancel_media(window, cx));
            assert_eq!(state(view), (None, None, false));
            assert!(!view.cancel_media(window, cx));
        });
    }

    #[gpui::test]
    #[cfg_attr(
        not(any(target_os = "macos", target_os = "windows")),
        ignore = "videos only play on macOS and Windows"
    )]
    async fn test_full_screen_goes_through_images_and_videos(cx: &mut TestAppContext) {
        let (view, _, cx) = open_issue(no_description(), cx).await;
        let id = |id: &str| Some(id.to_string());
        open_attachment(&view, ATTACHMENTS_KEY, 0, cx);
        view.update_in(cx, |view, window, cx| {
            view.show_next_image(-1, window, cx);
            assert_eq!(state(view), (id("7"), None, false));
            view.toggle_full_screen(window, cx);
            // The video that can't be played is left out.
            view.show_next_media(1, window, cx);
            assert_eq!(state(view), (None, id("9"), true));
            view.show_next_media(1, window, cx);
            assert_eq!(state(view), (id("5"), None, true));
            view.show_next_media(-1, window, cx);
            assert_eq!(state(view), (None, id("9"), true));
        });
        // The video fails, first as a stream and then as a file.
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(state(view), (None, id("9"), false))
        });
    }

    #[gpui::test]
    async fn test_full_screen_ends_with_the_focus(cx: &mut TestAppContext) {
        let (view, _, cx) = open_issue(no_description(), cx).await;
        cx.update(|window, _| window.activate_window());
        open_attachment(&view, ATTACHMENTS_KEY, 0, cx);
        cx.simulate_keystrokes("f");
        view.read_with(cx, |view, _| assert!(view.media.full_screen.is_some()));
        // Such as a dialog that opens.
        let _other = cx.update(|window, cx| {
            let other = cx.focus_handle();
            other.focus(window, cx);
            other
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| assert!(view.media.full_screen.is_none()));
    }

    #[gpui::test]
    async fn test_typing_is_not_taken_for_a_command(cx: &mut TestAppContext) {
        let (view, _, cx) = open_issue(no_description(), cx).await;
        open_attachment(&view, ATTACHMENTS_KEY, 0, cx);
        let editor = view.read_with(cx, |view, _| view.new_comment.clone());
        view.update_in(cx, |_, window, cx| {
            editor.focus_handle(cx).focus(window, cx);
        });
        cx.simulate_input("f right");
        view.read_with(cx, |view, cx| {
            assert_eq!(state(view), (Some("5".to_string()), None, false));
            assert_eq!(editor.read(cx).text(cx), "f right");
        });
    }

    #[gpui::test]
    async fn test_images_move_to_a_tab_without_another_download(cx: &mut TestAppContext) {
        let (view, requests, cx) = open_issue(no_description(), cx).await;
        for _ in 0..2 {
            open_attachment(&view, ATTACHMENTS_KEY, 0, cx);
            let loaded = attachment_requests(&requests);
            view.update_in(cx, |view, window, cx| view.open_image_in_tab(window, cx));
            cx.run_until_parked();
            assert_eq!(attachment_requests(&requests), loaded);
            view.read_with(cx, |view, _| assert_eq!(shown_image(view), None));

            let tabs = media_tabs(&view, cx);
            assert_eq!(tabs.len(), 1);
            let workspace = view.read_with(cx, |view, _| view.workspace.clone());
            workspace
                .update_in(cx, |workspace, window, cx| {
                    let active = workspace.active_item(cx).map(|item| item.item_id());
                    assert_eq!(active, tabs.first().map(|tab| tab.entity_id()));
                    // Back to the issue, to open the same image again.
                    workspace.activate_item(&view, true, true, window, cx);
                })
                .expect("the workspace should exist");
        }
    }

    #[gpui::test]
    #[cfg_attr(
        not(any(target_os = "macos", target_os = "windows")),
        ignore = "videos only play on macOS and Windows"
    )]
    async fn test_videos_move_to_a_tab_as_they_are(cx: &mut TestAppContext) {
        let (view, _, cx) = open_issue(no_description(), cx).await;
        let video = view.update_in(cx, |view, window, cx| {
            view.open_media(attachment_at(view, 4), place(4), window, cx);
            let player = view
                .media
                .player
                .as_ref()
                .expect("there should be a player");
            let video = player.video.clone();
            assert!(video.read(cx).is_loading());
            view.open_video_in_tab(window, cx);
            assert_eq!(playing_video(view), None);
            video
        });
        let tabs = media_tabs(&view, cx);
        assert_eq!(tabs.len(), 1);
        let tab = tabs.first().expect("there should be a tab");
        assert!(tab.read_with(cx, |tab, _| tab.shows_video(&video)));
    }
}
