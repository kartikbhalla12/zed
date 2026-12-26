use super::{Status, content_type, finite_seconds};
use anyhow::{Context as _, Result};
use gpui::{App, IntoElement, ObjectFit, SharedString, Styled as _, Window, surface};
use objc2::{AnyThread as _, MainThreadMarker, class, msg_send, rc::Retained, runtime::AnyObject};
use objc2_av_foundation::{
    AVMediaTypeVideo, AVPlayer, AVPlayerItem, AVPlayerItemStatus, AVPlayerItemVideoOutput,
    AVURLAsset, AVVideoComposition,
};
use objc2_core_foundation::{CFRetained, CGAffineTransform};
use objc2_core_media::{CMTime, kCMTimeZero};
use objc2_core_video::{
    CVPixelBuffer, kCVPixelBufferMetalCompatibilityKey, kCVPixelBufferPixelFormatTypeKey,
    kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
};
use objc2_foundation::{NSDictionary, NSNumber, NSString, NSURL};
use std::path::Path;

/// Precise enough to land on any frame.
const TIME_SCALE: i32 = 600;

pub(super) type Frame = CFRetained<CVPixelBuffer>;

pub(super) fn render_frame(frame: Frame) -> impl IntoElement {
    surface(frame).object_fit(ObjectFit::Contain).size_full()
}

/// Nothing keeps a frame but the view.
pub(super) fn retire_frame(_: Frame, _: Option<&mut Window>, _: &mut App) {}

pub(super) struct Player {
    player: Retained<AVPlayer>,
    item: Retained<AVPlayerItem>,
    output: Retained<AVPlayerItemVideoOutput>,
}

impl Player {
    pub(super) fn from_path(path: &Path) -> Result<Self> {
        let path = path.to_str().context("the path is not valid text")?;
        Self::new(&NSURL::fileURLWithPath(&NSString::from_str(path)), None)
    }

    /// The errors never hold the address, because it can give access to the video.
    pub(super) fn from_url(url: &str, name: &Path) -> Result<Self> {
        anyhow::ensure!(
            url.starts_with("https://"),
            "the address of the video is not encrypted"
        );
        let url = NSURL::URLWithString(&NSString::from_str(url))
            .context("the address of the video is not valid")?;
        Self::new(&url, content_type(name))
    }

    /// Without a content type, the player goes by the end of the address and by what
    /// the server says, and refuses a video when neither tells it the format.
    fn new(url: &NSURL, content_type: Option<&str>) -> Result<Self> {
        let main_thread = MainThreadMarker::new().context("not on the main thread")?;

        // SAFETY: These are constant strings of CoreVideo, which are the same
        // type as Foundation's strings.
        let (format_key, metal_key): (&NSString, &NSString) = unsafe {
            (
                &*(kCVPixelBufferPixelFormatTypeKey as *const _ as *const NSString),
                &*(kCVPixelBufferMetalCompatibilityKey as *const _ as *const NSString),
            )
        };
        // The only format that gpui can draw.
        let format = NSNumber::new_u32(kCVPixelFormatType_420YpCbCr8BiPlanarFullRange);
        let metal = NSNumber::new_bool(true);
        let attributes: Retained<NSDictionary<NSString, AnyObject>> =
            NSDictionary::from_slices(&[format_key, metal_key], &[&*format, &*metal]);

        // SAFETY: This is the main thread, and the attributes have the types
        // that CoreVideo documents for these keys.
        unsafe {
            let output = AVPlayerItemVideoOutput::initWithPixelBufferAttributes(
                AVPlayerItemVideoOutput::alloc(),
                Some(&attributes),
            );
            let item = match content_type {
                Some(content_type) => {
                    // The value of `AVURLAssetOverrideMIMETypeKey`. The constant itself is
                    // missing on macOS 13, where using it would keep Kade from starting.
                    let key = NSString::from_str("AVURLAssetOutOfBandMIMETypeKey");
                    let content_type = NSString::from_str(content_type);
                    let options: Retained<NSDictionary<NSString, AnyObject>> =
                        NSDictionary::from_slices(&[&*key], &[&*content_type]);
                    let asset = AVURLAsset::URLAssetWithURL_options(url, Some(&options));
                    AVPlayerItem::playerItemWithAsset(&asset, main_thread)
                }
                None => AVPlayerItem::playerItemWithURL(url, main_thread),
            };
            item.addOutput(&output);
            let player = AVPlayer::playerWithPlayerItem(Some(&item), main_thread);
            Ok(Self {
                player,
                item,
                output,
            })
        }
    }

    pub(super) fn is_playing(&self) -> bool {
        // SAFETY: The player is only used on the main thread, here and below.
        unsafe { self.player.rate() != 0. }
    }

    pub(super) fn play(&self) {
        unsafe { self.player.play() };
    }

    pub(super) fn pause(&self) {
        unsafe { self.player.pause() };
    }

    pub(super) fn set_muted(&self, is_muted: bool) {
        unsafe { self.player.setMuted(is_muted) };
    }

    pub(super) fn status(&self) -> Status {
        match unsafe { self.item.status() } {
            AVPlayerItemStatus::Failed => Status::Failed,
            AVPlayerItemStatus::ReadyToPlay => Status::Ready,
            _ => Status::Loading,
        }
    }

    pub(super) fn error(&self) -> SharedString {
        unsafe { self.item.error() }
            .map(|error| error.localizedDescription().to_string())
            .unwrap_or_else(|| "the format is not supported".to_string())
            .into()
    }

    /// Leaves out the description, which can hold the address.
    pub(super) fn error_code(&self) -> String {
        unsafe { self.item.error() }
            .map(|error| format!("{} {}", error.domain(), error.code()))
            .unwrap_or_else(|| "no reason given".to_string())
    }

    pub(super) fn position(&self) -> f64 {
        finite_seconds(unsafe { self.player.currentTime().seconds() })
    }

    pub(super) fn duration(&self) -> f64 {
        finite_seconds(unsafe { self.item.duration().seconds() })
    }

    pub(super) fn seek(&self, seconds: f64) {
        unsafe {
            self.player.seekToTime_toleranceBefore_toleranceAfter(
                CMTime::with_seconds(seconds, TIME_SCALE),
                kCMTimeZero,
                kCMTimeZero,
            );
        }
    }

    /// Phones save upright videos sideways, with a note to turn them. The output
    /// ignores that note unless the video goes through a composition. Returns
    /// whether the video had to be turned.
    #[allow(deprecated, reason = "the tracks are loaded once the item is ready")]
    pub(super) fn apply_rotation(&self) -> bool {
        unsafe {
            let asset = self.item.asset();
            let Some(video) = AVMediaTypeVideo else {
                return false;
            };
            let is_turned = asset
                .tracksWithMediaType(video)
                .firstObject()
                .is_some_and(|track| {
                    let CGAffineTransform { a, b, c, d, .. } = track.preferredTransform();
                    (a, b, c, d) != (1., 0., 0., 1.)
                });
            if is_turned {
                let composition = AVVideoComposition::videoCompositionWithPropertiesOfAsset(&asset);
                self.item.setVideoComposition(Some(&composition));
                // A paused video is only drawn again after seeking.
                self.seek(self.position());
            }
            is_turned
        }
    }

    pub(super) fn has_new_frame(&self) -> bool {
        unsafe {
            self.output
                .hasNewPixelBufferForItemTime(self.player.currentTime())
        }
    }

    pub(super) fn take_new_frame(&self) -> Option<Frame> {
        unsafe {
            let time = self.player.currentTime();
            if !self.output.hasNewPixelBufferForItemTime(time) {
                return None;
            }
            self.output
                .copyPixelBufferForItemTime_itemTimeForDisplay(time, std::ptr::null_mut())
                .map(Into::into)
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        unsafe { self.player.pause() };
    }
}

/// macOS shows it again by itself once the mouse is moved.
pub(super) fn hide_mouse_pointer() {
    if MainThreadMarker::new().is_some() {
        // SAFETY: This is the main thread, and the method takes a boolean.
        unsafe {
            let _: () = msg_send![class!(NSCursor), setHiddenUntilMouseMoves: true];
        }
    }
}
