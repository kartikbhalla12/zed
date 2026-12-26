use crate::media_view::render_error;
use anyhow::{Context as _, Result};
use collections::HashMap;
use gpui::{
    AnyElement, App, Bounds, Context, IntoElement, ListAlignment, ListState, Pixels, Render,
    RenderImage, SharedString, Task, Window, actions, canvas, img, list,
};
use std::{path::Path, sync::Arc, time::Duration};
use ui::{Tooltip, prelude::*};

#[cfg_attr(target_os = "macos", path = "pdf_mac.rs")]
#[cfg_attr(target_os = "windows", path = "pdf_windows.rs")]
mod system;

use system::{draw_page, read_page_sizes};

actions!(
    pdf_viewer,
    [
        /// Zooms in on the PDF.
        ZoomIn,
        /// Zooms out of the PDF.
        ZoomOut,
        /// Fits the PDF's pages to the width of the tab.
        ResetZoom,
    ]
);

const MIN_ZOOM: f32 = 0.25;
const MAX_ZOOM: f32 = 4.0;
const ZOOM_STEP: f32 = 1.2;
const PAGE_MARGIN: Pixels = px(16.);
/// Wider pages than this are hard to read, however large the tab is.
const MAX_FIT_WIDTH: Pixels = px(960.);
const MAX_CACHED_PAGES: usize = 12;
/// Limits the memory of one page, which also limits how sharp it is when zoomed.
const MAX_PIXELS_PER_SIDE: f64 = 6000.;

/// The size of a page in points, after rotating it.
#[derive(Clone, Copy, Debug, PartialEq)]
struct PageSize {
    width: f64,
    height: f64,
}

enum Document {
    Loading,
    Loaded(Arc<[PageSize]>),
    Failed(SharedString),
}

struct CachedPage {
    pixel_width: usize,
    image: Option<Arc<RenderImage>>,
    failed: bool,
    _render_task: Task<()>,
}

pub(crate) struct PdfView {
    abs_path: Arc<Path>,
    document: Document,
    list_state: ListState,
    zoom: f32,
    available_width: Pixels,
    pages: HashMap<usize, CachedPage>,
    _load_task: Task<()>,
}

impl PdfView {
    pub(crate) fn new(abs_path: Arc<Path>, cx: &mut Context<Self>) -> Self {
        let sizes = cx.background_spawn({
            let abs_path = abs_path.clone();
            async move { read_page_sizes(&abs_path) }
        });
        let load_task = cx.spawn(async move |this, cx| {
            let sizes = sizes.await;
            this.update(cx, |this, cx| {
                this.document = match sizes {
                    Ok(sizes) => {
                        this.list_state.reset(sizes.len());
                        Document::Loaded(sizes.into())
                    }
                    Err(error) => Document::Failed(error.to_string().into()),
                };
                cx.notify();
            })
            .ok();
        });
        cx.on_release(|this, cx| {
            for (_, page) in this.pages.drain() {
                if let Some(image) = page.image {
                    cx.drop_image(image, None);
                }
            }
        })
        .detach();
        Self {
            abs_path,
            document: Document::Loading,
            list_state: ListState::new(0, ListAlignment::Top, px(400.)),
            zoom: 1.,
            available_width: Pixels::ZERO,
            pages: HashMap::default(),
            _load_task: load_task,
        }
    }

    pub(crate) fn zoom_in(&mut self, cx: &mut Context<Self>) {
        self.set_zoom(self.zoom * ZOOM_STEP, cx);
    }

    pub(crate) fn zoom_out(&mut self, cx: &mut Context<Self>) {
        self.set_zoom(self.zoom / ZOOM_STEP, cx);
    }

    pub(crate) fn reset_zoom(&mut self, cx: &mut Context<Self>) {
        self.set_zoom(1., cx);
    }

    fn set_zoom(&mut self, zoom: f32, cx: &mut Context<Self>) {
        self.zoom = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        self.list_state.remeasure();
        cx.notify();
    }

    fn page_width(&self) -> Pixels {
        (self.available_width - PAGE_MARGIN * 2.)
            .min(MAX_FIT_WIDTH)
            .max(px(100.))
            * self.zoom
    }

    fn set_available_width(&mut self, width: Pixels, cx: &mut Context<Self>) {
        if self.available_width != width {
            self.available_width = width;
            self.list_state.remeasure();
            cx.notify();
        }
    }

    fn ensure_page_rendered(
        &mut self,
        index: usize,
        pixel_width: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .pages
            .get(&index)
            .is_some_and(|page| page.pixel_width == pixel_width)
        {
            return;
        }
        let rendered = cx.background_spawn({
            let abs_path = self.abs_path.clone();
            async move { render_page(&abs_path, index, pixel_width) }
        });
        let task = cx.spawn_in(window, async move |this, cx| {
            let rendered = rendered.await;
            this.update_in(cx, |this, window, cx| {
                let Some(page) = this.pages.get_mut(&index) else {
                    return;
                };
                let old_image = match rendered {
                    Ok(image) => page.image.replace(image),
                    Err(error) => {
                        log::error!("failed to draw page {} of a PDF: {error:#}", index + 1);
                        page.failed = true;
                        None
                    }
                };
                if let Some(old_image) = old_image {
                    cx.drop_image(old_image, Some(window));
                }
                cx.notify();
            })
            .ok();
        });
        // The old image stays visible, stretched, until the sharp one is ready.
        let old_image = self.pages.remove(&index).and_then(|page| page.image);
        self.pages.insert(
            index,
            CachedPage {
                pixel_width,
                image: old_image,
                failed: false,
                _render_task: task,
            },
        );
        while self.pages.len() > MAX_CACHED_PAGES {
            let Some(farthest) = self
                .pages
                .keys()
                .copied()
                .max_by_key(|cached| cached.abs_diff(index))
            else {
                break;
            };
            if let Some(image) = self.pages.remove(&farthest).and_then(|page| page.image) {
                cx.drop_image(image, Some(window));
            }
        }
    }

    fn render_page_item(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Document::Loaded(sizes) = &self.document else {
            return gpui::Empty.into_any_element();
        };
        let Some(size) = sizes.get(index).copied() else {
            return gpui::Empty.into_any_element();
        };
        let width = self.page_width();
        let height = width * (size.height / size.width) as f32;
        let pixel_width = (f32::from(width) * window.scale_factor()).round().max(1.) as usize;
        self.ensure_page_rendered(index, pixel_width, window, cx);
        let page = self.pages.get(&index);

        h_flex()
            .w_full()
            .justify_center()
            .pt(PAGE_MARGIN)
            .child(div().w(width).h(height).bg(gpui::white()).map(|this| {
                match page {
                    Some(CachedPage {
                        image: Some(image), ..
                    }) => this.child(img(image.clone()).size_full()),
                    Some(CachedPage { failed: true, .. }) => this
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(gpui::black())
                        .child(format!("Page {} could not be drawn", index + 1)),
                    _ => this,
                }
            }))
            .into_any_element()
    }

    fn render_controls(&self, page_count: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let page = (self.list_state.logical_scroll_top().item_ix + 1).min(page_count);
        h_flex()
            .flex_none()
            .w_full()
            .px_2()
            .py_1()
            .gap_1()
            .justify_end()
            .child(
                Label::new(format!("Page {page} of {page_count}"))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(
                IconButton::new("pdf-zoom-out", IconName::Dash)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::for_action_title("Zoom Out", &ZoomOut))
                    .on_click(cx.listener(|this, _, _, cx| this.zoom_out(cx))),
            )
            .child(
                Button::new("pdf-reset-zoom", format!("{}%", (self.zoom * 100.).round()))
                    .label_size(LabelSize::Small)
                    .tooltip(Tooltip::for_action_title("Fit to Width", &ResetZoom))
                    .on_click(cx.listener(|this, _, _, cx| this.reset_zoom(cx))),
            )
            .child(
                IconButton::new("pdf-zoom-in", IconName::Plus)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::for_action_title("Zoom In", &ZoomIn))
                    .on_click(cx.listener(|this, _, _, cx| this.zoom_in(cx))),
            )
    }
}

impl Render for PdfView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page_count = match &self.document {
            Document::Loading => {
                return h_flex()
                    .size_full()
                    .justify_center()
                    .child(Label::new("Loading…").color(Color::Muted))
                    .into_any_element();
            }
            Document::Failed(error) => {
                return render_error(
                    "Could not open this PDF",
                    error.clone(),
                    self.abs_path.clone(),
                );
            }
            Document::Loaded(sizes) => sizes.len(),
        };
        let this = cx.entity();
        let content_width = (self.page_width() + PAGE_MARGIN * 2.).max(self.available_width);
        v_flex()
            .size_full()
            .child(self.render_controls(page_count, cx))
            .child(
                div()
                    .id("pdf-pages")
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_x_scroll()
                    .child(
                        canvas(
                            move |bounds: Bounds<Pixels>, _, cx: &mut App| {
                                this.update(cx, |this, cx| {
                                    this.set_available_width(bounds.size.width, cx)
                                });
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .size_full(),
                    )
                    .when(self.available_width > Pixels::ZERO, |container| {
                        container.child(
                            list(
                                self.list_state.clone(),
                                cx.processor(|this, index, window, cx| {
                                    this.render_page_item(index, window, cx)
                                }),
                            )
                            .w(content_width)
                            .h_full(),
                        )
                    }),
            )
            .into_any_element()
    }
}

/// How large to draw a page that should have this width.
fn drawn_size(size: PageSize, pixel_width: usize) -> (usize, usize) {
    let scale = (pixel_width as f64 / size.width)
        .min(MAX_PIXELS_PER_SIDE / size.width)
        .min(MAX_PIXELS_PER_SIDE / size.height);
    (
        (size.width * scale).round().max(1.) as usize,
        (size.height * scale).round().max(1.) as usize,
    )
}

fn render_page(path: &Path, index: usize, pixel_width: usize) -> Result<Arc<RenderImage>> {
    let (width, height, pixels) = draw_page(path, index, pixel_width)?;
    let frame = gpui::ImageFrame::from_bgra(
        width.try_into()?,
        height.try_into()?,
        pixels,
        Duration::ZERO,
    )
    .context("the page has an invalid size")?;
    Ok(Arc::new(RenderImage::from_frames([frame])))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One page of 200 by 100 points whose left half is red.
    fn sample_pdf(rotation: u32) -> Vec<u8> {
        let content = "1 0 0 rg 0 0 100 100 re f";
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Rotate {rotation} \
                 /Contents 4 0 R /Resources << >> >>"
            ),
            format!(
                "<< /Length {} >>\nstream\n{content}\nendstream",
                content.len()
            ),
        ];
        let mut pdf = "%PDF-1.4\n".to_string();
        let mut offsets = Vec::new();
        for (index, object) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.push_str(&format!("{} 0 obj\n{object}\nendobj\n", index + 1));
        }
        let xref = pdf.len();
        pdf.push_str("xref\n0 5\n0000000000 65535 f \n");
        for offset in offsets {
            pdf.push_str(&format!("{offset:010} 00000 n \n"));
        }
        pdf.push_str(&format!(
            "trailer << /Size 5 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n"
        ));
        pdf.into_bytes()
    }

    #[test]
    fn test_draws_pages() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("sample file.pdf");
        std::fs::write(&path, sample_pdf(0))?;
        assert_eq!(
            read_page_sizes(&path)?,
            [PageSize {
                width: 200.,
                height: 100.
            }]
        );
        let (width, height, pixels) = draw_page(&path, 0, 400)?;
        assert_eq!((width, height), (400, 200));
        let pixel = |x: usize, y: usize| pixels[(y * width + x) * 4..][..4].to_vec();
        let (left, right) = (pixel(50, 100), pixel(350, 100));
        assert!(left[2] > 200 && left[0] < 80, "should be red: {left:?}");
        assert_eq!(right, [255, 255, 255, 255]);

        // Turned clockwise, the left half ends up at the top.
        std::fs::write(&path, sample_pdf(90))?;
        let (width, height, pixels) = draw_page(&path, 0, 100)?;
        assert_eq!((width, height), (100, 200));
        let pixel = |x: usize, y: usize| pixels[(y * width + x) * 4..][..4].to_vec();
        assert!(pixel(50, 40)[0] < 80);
        assert_eq!(pixel(50, 160), [255, 255, 255, 255]);

        std::fs::write(&path, "not a PDF")?;
        assert!(read_page_sizes(&path).is_err());
        Ok(())
    }
}
