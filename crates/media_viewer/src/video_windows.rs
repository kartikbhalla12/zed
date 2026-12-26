use super::{Status, content_type, finite_seconds};
use anyhow::{Context as _, Result};
use gpui::{App, IntoElement, ObjectFit, RenderImage, SharedString, Styled as _, StyledImage as _};
use gpui::{Window, img};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    time::Duration,
};
use util::ResultExt as _;
use windows::{
    Foundation::{TimeSpan, TypedEventHandler, Uri},
    Graphics::DirectX::Direct3D11::IDirect3DSurface,
    Media::{
        Core::MediaSource,
        Playback::{
            MediaPlaybackSession, MediaPlayer, MediaPlayerError, MediaPlayerFailedEventArgs,
        },
    },
    Storage::{FileAccessMode, Streams::FileRandomAccessStream},
    Win32::{
        Foundation::HMODULE,
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP},
            Direct3D11::{
                D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
                D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
                D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
                ID3D11Texture2D,
            },
            Dxgi::{
                Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
                IDXGISurface,
            },
        },
        System::WinRT::Direct3D11::CreateDirect3D11SurfaceFromDXGISurface,
        UI::WindowsAndMessaging::SetCursor,
    },
    core::{HSTRING, Interface as _},
};

const TICKS_PER_SECOND: f64 = 10_000_000.;
/// Every picture goes through the memory, so larger ones are made smaller first.
const MAX_FRAME_SIDE: u32 = 2560;

pub(super) type Frame = Arc<RenderImage>;

pub(super) fn render_frame(frame: Frame) -> impl IntoElement {
    img(frame).object_fit(ObjectFit::Contain).size_full()
}

/// gpui keeps every image that it has drawn until it is told not to.
pub(super) fn retire_frame(frame: Frame, window: Option<&mut Window>, cx: &mut App) {
    cx.drop_image(frame, window);
}

/// Windows shows it again by itself once the mouse is moved.
pub(super) fn hide_mouse_pointer() {
    // SAFETY: This only changes the pointer of this thread's windows.
    unsafe { SetCursor(None) };
}

struct Failure {
    message: SharedString,
    code: String,
}

/// What the events report, which arrive on threads of Windows.
#[derive(Default)]
struct Reports {
    is_open: bool,
    failure: Option<Failure>,
    new_frame: Option<Frame>,
}

#[derive(Default)]
struct Shared {
    reports: Mutex<Reports>,
    /// Also true while the video is still loading.
    should_play: AtomicBool,
}

impl Shared {
    fn reports(&self) -> MutexGuard<'_, Reports> {
        self.reports.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn fail(&self, message: &'static str, code: String) {
        self.should_play.store(false, SeqCst);
        self.reports().failure.get_or_insert(Failure {
            message: message.into(),
            code,
        });
    }
}

enum Location {
    File(PathBuf),
    Address(Uri),
}

pub(super) struct Player {
    player: MediaPlayer,
    session: MediaPlaybackSession,
    shared: Arc<Shared>,
}

impl Player {
    pub(super) fn from_path(path: &Path) -> Result<Self> {
        Self::new(Location::File(path.to_path_buf()), content_type(path))
    }

    /// The errors never hold the address, because it can give access to the video.
    pub(super) fn from_url(url: &str, name: &Path) -> Result<Self> {
        anyhow::ensure!(
            url.starts_with("https://"),
            "the address of the video is not encrypted"
        );
        let url = Uri::CreateUri(&HSTRING::from(url))
            .ok()
            .context("the address of the video is not valid")?;
        Self::new(Location::Address(url), content_type(name))
    }

    fn new(location: Location, content_type: Option<&'static str>) -> Result<Self> {
        // Windows would answer at any time, but these tests decide when something happens.
        anyhow::ensure!(
            !cfg!(feature = "test-support"),
            "videos don't play in the tests of other crates"
        );
        let player = MediaPlayer::new()?;
        player.SetIsVideoFrameServerEnabled(true)?;
        player.SetAutoPlay(false)?;
        // Otherwise the media keys control the video, and not the music that is playing.
        player.CommandManager()?.SetIsEnabled(false)?;
        let session = player.PlaybackSession()?;
        let shared = Arc::new(Shared::default());

        player.MediaOpened(&TypedEventHandler::<MediaPlayer, _>::new({
            let shared = shared.clone();
            move |player, _| {
                let Some(player) = player.as_ref() else {
                    return Ok(());
                };
                if player.PlaybackSession()?.NaturalVideoWidth()? == 0 {
                    shared.fail(UNSUPPORTED, "no picture".into());
                    return player.Pause();
                }
                shared.reports().is_open = true;
                if shared.should_play.load(SeqCst) {
                    player.Play()?;
                }
                Ok(())
            }
        }))?;
        player.MediaEnded(&TypedEventHandler::<MediaPlayer, _>::new({
            let shared = shared.clone();
            move |_, _| {
                shared.should_play.store(false, SeqCst);
                Ok(())
            }
        }))?;
        player.MediaFailed(&TypedEventHandler::new({
            let shared = shared.clone();
            move |_, details: windows::core::Ref<MediaPlayerFailedEventArgs>| {
                let Some(details) = details.as_ref() else {
                    return Ok(());
                };
                // Not the message of Windows, which can hold the address.
                let error = details.Error()?;
                let message = match error {
                    MediaPlayerError::NetworkError => "the video could not be loaded",
                    MediaPlayerError::DecodingError | MediaPlayerError::SourceNotSupported => {
                        UNSUPPORTED
                    }
                    _ => "Windows could not play it",
                };
                let code = details.ExtendedErrorCode().unwrap_or_default();
                shared.fail(message, format!("{} {:#010x}", error.0, code.0));
                Ok(())
            }
        }))?;
        player.VideoFrameAvailable(&TypedEventHandler::<MediaPlayer, _>::new({
            let shared = shared.clone();
            let copier = Mutex::new(None);
            move |player, _| {
                let Some(player) = player.as_ref() else {
                    return Ok(());
                };
                let mut copier = copier.lock().unwrap_or_else(PoisonError::into_inner);
                match copy_frame(player, &mut copier) {
                    Ok(frame) => shared.reports().new_frame = Some(frame),
                    Err(error) => {
                        // The graphics card can be gone after sleep, so start over with it.
                        *copier = None;
                        log::warn!("Could not copy a picture of a video: {error:#}");
                    }
                }
                Ok(())
            }
        }))?;

        // Opening waits for the disk or the network.
        std::thread::Builder::new()
            .name("open video".into())
            .spawn({
                let player = player.clone();
                let shared = shared.clone();
                move || {
                    let opened = open(&location, content_type)
                        .and_then(|source| Ok(player.SetSource(&source)?));
                    if let Err(error) = opened {
                        let code = error
                            .downcast_ref::<windows::core::Error>()
                            .map(|error| format!("{:#010x}", error.code().0))
                            .unwrap_or_default();
                        shared.fail("the video could not be loaded", code);
                    }
                }
            })?;
        Ok(Self {
            player,
            session,
            shared,
        })
    }

    pub(super) fn is_playing(&self) -> bool {
        self.shared.should_play.load(SeqCst)
    }

    pub(super) fn play(&self) {
        self.shared.should_play.store(true, SeqCst);
        // Before that, the video starts by itself once it is open.
        if self.status() == Status::Ready {
            self.player.Play().log_err();
        }
    }

    pub(super) fn pause(&self) {
        self.shared.should_play.store(false, SeqCst);
        self.player.Pause().log_err();
    }

    pub(super) fn set_muted(&self, is_muted: bool) {
        self.player.SetIsMuted(is_muted).log_err();
    }

    pub(super) fn status(&self) -> Status {
        let reports = self.shared.reports();
        if reports.failure.is_some() {
            Status::Failed
        } else if reports.is_open {
            Status::Ready
        } else {
            Status::Loading
        }
    }

    pub(super) fn error(&self) -> SharedString {
        self.shared
            .reports()
            .failure
            .as_ref()
            .map_or(UNSUPPORTED.into(), |failure| failure.message.clone())
    }

    /// Leaves out everything that can hold the address.
    pub(super) fn error_code(&self) -> String {
        self.shared
            .reports()
            .failure
            .as_ref()
            .map_or("no reason given".into(), |failure| {
                format!("{} ({})", failure.message, failure.code)
            })
    }

    pub(super) fn position(&self) -> f64 {
        seconds(self.session.Position())
    }

    pub(super) fn duration(&self) -> f64 {
        seconds(self.session.NaturalDuration())
    }

    pub(super) fn seek(&self, seconds: f64) {
        self.session
            .SetPosition(TimeSpan {
                Duration: (seconds * TICKS_PER_SECOND) as i64,
            })
            .log_err();
    }

    /// Windows already turns videos the way they were filmed.
    pub(super) fn apply_rotation(&self) -> bool {
        false
    }

    pub(super) fn has_new_frame(&self) -> bool {
        self.shared.reports().new_frame.is_some()
    }

    pub(super) fn take_new_frame(&self) -> Option<Frame> {
        self.shared.reports().new_frame.take()
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        // Closing waits for the threads that decode, which would hold up the window.
        let player = self.player.clone();
        std::thread::Builder::new()
            .name("close video".into())
            .spawn(move || {
                player.Pause().log_err();
                player.Close().log_err();
            })
            .log_err();
    }
}

const UNSUPPORTED: &str = "Windows has no decoder for this format. Videos from iPhones often need \
                           \"HEVC Video Extensions\" from the Microsoft Store";

fn seconds(time: windows::core::Result<TimeSpan>) -> f64 {
    finite_seconds(time.map_or(0., |time| time.Duration as f64 / TICKS_PER_SECOND))
}

fn open(location: &Location, content_type: Option<&str>) -> Result<MediaSource> {
    let path = match location {
        Location::File(path) => path,
        // Windows only finds out the format from the server here. If that fails, the Jira panel
        // downloads the video and plays the file.
        Location::Address(address) => return Ok(MediaSource::CreateFromUri(address)?),
    };
    let file =
        FileRandomAccessStream::OpenAsync(&HSTRING::from(path.as_path()), FileAccessMode::Read)?
            .join()?;
    let content_type = HSTRING::from(content_type.unwrap_or_default());
    Ok(MediaSource::CreateFromStream(&file, &content_type)?)
}

/// Copies pictures from the graphics card.
struct FrameCopier {
    context: ID3D11DeviceContext,
    width: u32,
    height: u32,
    target: ID3D11Texture2D,
    readable: ID3D11Texture2D,
}

impl FrameCopier {
    fn new(width: u32, height: u32) -> Result<Self> {
        let (device, context) = create_device()?;
        let mut description = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let target = create_texture(&device, &description)?;
        description.Usage = D3D11_USAGE_STAGING;
        description.BindFlags = 0;
        description.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        let readable = create_texture(&device, &description)?;
        Ok(Self {
            context,
            width,
            height,
            target,
            readable,
        })
    }

    fn copy(&self, player: &MediaPlayer) -> Result<Vec<u8>> {
        // SAFETY: The surface belongs to a texture of a device that allows this.
        let surface: IDirect3DSurface = unsafe {
            CreateDirect3D11SurfaceFromDXGISurface(&self.target.cast::<IDXGISurface>()?)?
        }
        .cast()?;
        player.CopyFrameToVideoSurface(&surface)?;
        let row_length = self.width as usize * 4;
        let row_count = self.height as usize;
        let mut pixels = Vec::with_capacity(row_length * row_count);
        // SAFETY: Both textures have the same size and format. The rows are only read while the
        // texture is mapped, and each is at least `row_length` bytes long.
        unsafe {
            self.context.CopyResource(&self.readable, &self.target);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&self.readable, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            for row in 0..row_count {
                let start = mapped
                    .pData
                    .cast::<u8>()
                    .add(row * mapped.RowPitch as usize);
                pixels.extend_from_slice(std::slice::from_raw_parts(start, row_length));
            }
            self.context.Unmap(&self.readable, 0);
        }
        Ok(pixels)
    }
}

fn create_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let create = |driver| -> windows::core::Result<_> {
        let (mut device, mut context) = (None, None);
        // SAFETY: Both results outlive the call.
        unsafe {
            D3D11CreateDevice(
                None,
                driver,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
        }
        Ok((device, context))
    };
    let (device, context) =
        create(D3D_DRIVER_TYPE_HARDWARE).or_else(|_| create(D3D_DRIVER_TYPE_WARP))?;
    let device = device.context("no graphics device")?;
    let context = context.context("no graphics device")?;
    // The media player uses the device from its own threads.
    // SAFETY: Nothing else uses the device yet.
    let _was_protected = unsafe {
        context
            .cast::<ID3D11Multithread>()?
            .SetMultithreadProtected(true)
    };
    Ok((device, context))
}

fn create_texture(
    device: &ID3D11Device,
    description: &D3D11_TEXTURE2D_DESC,
) -> Result<ID3D11Texture2D> {
    let mut texture = None;
    // SAFETY: The description and the result outlive the call.
    unsafe { device.CreateTexture2D(description, None, Some(&mut texture))? };
    texture.context("no texture")
}

fn copy_frame(player: &MediaPlayer, copier: &mut Option<FrameCopier>) -> Result<Frame> {
    let session = player.PlaybackSession()?;
    let (width, height) = frame_size(session.NaturalVideoWidth()?, session.NaturalVideoHeight()?);
    let copier = match copier {
        Some(copier) if (copier.width, copier.height) == (width, height) => copier,
        _ => copier.insert(FrameCopier::new(width, height)?),
    };
    let frame = gpui::ImageFrame::from_bgra(width, height, copier.copy(player)?, Duration::ZERO)
        .context("the picture has an invalid size")?;
    Ok(Arc::new(RenderImage::from_frames([frame])))
}

fn frame_size(width: u32, height: u32) -> (u32, u32) {
    let scale = (f64::from(MAX_FRAME_SIDE) / f64::from(width.max(height).max(1))).min(1.);
    let scaled = |side: u32| ((f64::from(side) * scale).round() as u32).max(1);
    (scaled(width), scaled(height))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn wait_until(condition: impl Fn() -> bool) {
        let started_at = Instant::now();
        while !condition() {
            assert!(started_at.elapsed() < Duration::from_secs(20), "timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Two seconds of red, and then two seconds of blue.
    fn write_sample(folder: &Path) -> Result<PathBuf> {
        use windows::{
            Media::{
                Editing::{MediaClip, MediaComposition, MediaTrimmingPreference},
                MediaProperties::{MediaEncodingProfile, VideoEncodingQuality},
                Transcoding::TranscodeFailureReason,
            },
            Storage::{CreationCollisionOption, StorageFolder},
            UI::Color,
        };
        let composition = MediaComposition::new()?;
        for (red, blue) in [(200, 0), (0, 200)] {
            composition.Clips()?.Append(&MediaClip::CreateFromColor(
                Color {
                    A: 255,
                    R: red,
                    G: 0,
                    B: blue,
                },
                TimeSpan {
                    Duration: 2 * TICKS_PER_SECOND as i64,
                },
            )?)?;
        }
        let file = StorageFolder::GetFolderFromPathAsync(&HSTRING::from(folder))?
            .join()?
            .CreateFileAsync(
                &HSTRING::from("sample clip.mp4"),
                CreationCollisionOption::ReplaceExisting,
            )?
            .join()?;
        let reason = composition
            .RenderToFileWithProfileAsync(
                &file,
                MediaTrimmingPreference::Precise,
                &MediaEncodingProfile::CreateMp4(VideoEncodingQuality::Vga)?,
            )?
            .join()?;
        assert_eq!(reason, TranscodeFailureReason::None);
        Ok(folder.join("sample clip.mp4"))
    }

    #[test]
    fn test_plays_and_seeks() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let player = Player::from_path(&write_sample(folder.path())?)?;
        player.set_muted(true);
        wait_until(|| player.status() == Status::Ready && player.has_new_frame());
        assert!(!player.is_playing());
        assert!((player.duration() - 4.).abs() < 0.2);

        let center = |frame: Frame| {
            let size = frame.size(0);
            assert_eq!((size.width.0, size.height.0), (640, 480));
            let bytes = frame.as_bytes(0).expect("there should be a picture");
            let start = (240 * 640 + 320) * 4;
            (bytes[start], bytes[start + 2])
        };
        let (blue, red) = center(player.take_new_frame().context("no picture")?);
        assert!(red > 150 && blue < 80, "should be red: {red} {blue}");

        // A paused video also shows where it was moved to.
        player.seek(3.);
        wait_until(|| player.has_new_frame());
        let (blue, red) = center(player.take_new_frame().context("no picture")?);
        assert!(blue > 150 && red < 80, "should be blue: {red} {blue}");
        assert!((player.position() - 3.).abs() < 0.1);

        player.play();
        assert!(player.is_playing());
        wait_until(|| !player.is_playing());
        assert!(player.position() > 3.8);
        Ok(())
    }

    #[test]
    fn test_reports_files_that_are_not_videos() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("clip.mp4");
        std::fs::write(&path, "not a video")?;
        for path in [path, folder.path().join("missing.mp4")] {
            let player = Player::from_path(&path)?;
            wait_until(|| player.status() == Status::Failed);
            assert!(!player.error().is_empty());
        }
        Ok(())
    }

    #[test]
    fn test_large_videos_are_made_smaller() {
        assert_eq!(frame_size(1920, 1080), (1920, 1080));
        assert_eq!(frame_size(3840, 2160), (2560, 1440));
        assert_eq!(frame_size(2160, 3840), (1440, 2560));
    }
}
