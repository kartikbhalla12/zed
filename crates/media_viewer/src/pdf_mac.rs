use super::{PageSize, drawn_size};
use anyhow::{Context as _, Result};
use objc2_core_foundation::{CFRetained, CFURL, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGColorSpace, CGContext, CGImageAlphaInfo, CGImageByteOrderInfo,
    CGPDFBox, CGPDFDocument, CGPDFPage,
};
use std::path::Path;

/// Every call opens the document again, because a document cannot be used from
/// several threads and reading one is cheap.
fn open_document(path: &Path) -> Result<CFRetained<CGPDFDocument>> {
    let url = CFURL::from_file_path(path).context("the path is not valid")?;
    let document =
        CGPDFDocument::with_url(Some(&url)).context("the file is not a PDF, or is damaged")?;
    anyhow::ensure!(
        CGPDFDocument::is_unlocked(Some(&document)),
        "the PDF is protected with a password"
    );
    Ok(document)
}

fn page_size(page: &CGPDFPage) -> PageSize {
    let bounds = CGPDFPage::box_rect(Some(page), CGPDFBox::CropBox).size;
    let is_sideways = CGPDFPage::rotation_angle(Some(page)).rem_euclid(180) == 90;
    let (width, height) = if is_sideways {
        (bounds.height, bounds.width)
    } else {
        (bounds.width, bounds.height)
    };
    PageSize {
        width: width.max(1.),
        height: height.max(1.),
    }
}

pub(super) fn read_page_sizes(path: &Path) -> Result<Vec<PageSize>> {
    let document = open_document(path)?;
    let page_count = CGPDFDocument::number_of_pages(Some(&document));
    anyhow::ensure!(page_count > 0, "the PDF has no pages");
    // Pages are counted from one.
    (1..=page_count)
        .map(|number| {
            let page = CGPDFDocument::page(Some(&document), number)
                .with_context(|| format!("page {number} is damaged"))?;
            Ok(page_size(&page))
        })
        .collect()
}

/// Draws a page as blue, green, red and alpha bytes, from the top row down.
pub(super) fn draw_page(
    path: &Path,
    index: usize,
    pixel_width: usize,
) -> Result<(usize, usize, Vec<u8>)> {
    let document = open_document(path)?;
    let page = CGPDFDocument::page(Some(&document), index + 1).context("the page is damaged")?;
    let size = page_size(&page);
    let (width, height) = drawn_size(size, pixel_width);
    let bytes_per_row = width * 4;
    let mut pixels = vec![0u8; bytes_per_row * height];
    let color_space = CGColorSpace::new_device_rgb().context("no color space")?;
    let bitmap_info =
        CGImageAlphaInfo::PremultipliedFirst.0 | CGImageByteOrderInfo::Order32Little.0;
    // SAFETY: The buffer holds `height` rows of `bytes_per_row` bytes, and the
    // context is dropped before it is read or moved.
    let context = unsafe {
        CGBitmapContextCreate(
            pixels.as_mut_ptr().cast(),
            width,
            height,
            8,
            bytes_per_row,
            Some(&color_space),
            bitmap_info,
        )
    }
    .context("could not create the page's image")?;
    let context_ref = Some(&*context);
    CGContext::set_rgb_fill_color(context_ref, 1., 1., 1., 1.);
    CGContext::fill_rect(
        context_ref,
        CGRect::new(
            CGPoint::new(0., 0.),
            CGSize::new(width as f64, height as f64),
        ),
    );
    CGContext::scale_ctm(
        context_ref,
        width as f64 / size.width,
        height as f64 / size.height,
    );
    // Moves and rotates the page into place. It never enlarges, hence the scale above.
    let transform = CGPDFPage::drawing_transform(
        Some(&page),
        CGPDFBox::CropBox,
        CGRect::new(CGPoint::new(0., 0.), CGSize::new(size.width, size.height)),
        0,
        true,
    );
    CGContext::concat_ctm(context_ref, transform);
    CGContext::draw_pdf_page(context_ref, Some(&page));
    drop(context);
    Ok((width, height, pixels))
}
