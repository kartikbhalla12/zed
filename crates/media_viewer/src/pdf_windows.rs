use super::{PageSize, drawn_size};
use anyhow::{Context as _, Result};
use std::path::Path;
use windows::{
    Data::Pdf::{PdfDocument, PdfPageRenderOptions},
    Graphics::Imaging::{
        BitmapAlphaMode, BitmapDecoder, BitmapEncoder, BitmapPixelFormat, BitmapTransform,
        ColorManagementMode, ExifOrientationMode,
    },
    Storage::{
        FileAccessMode,
        Streams::{FileRandomAccessStream, InMemoryRandomAccessStream},
    },
    UI::Color,
    Win32::Foundation::ERROR_WRONG_PASSWORD,
    core::HSTRING,
};

/// Windows measures pages in units of 1/96 inch, and PDFs in points of 1/72 inch.
const POINTS_PER_UNIT: f64 = 72. / 96.;

/// Every call opens the document again, like on the Mac. Only the parts that are needed are read.
fn open_document(path: &Path) -> Result<PdfDocument> {
    let file = FileRandomAccessStream::OpenAsync(&HSTRING::from(path), FileAccessMode::Read)
        .and_then(|file| file.join())
        .context("the file could not be read")?;
    PdfDocument::LoadFromStreamAsync(&file)
        .and_then(|document| document.join())
        .map_err(|error| {
            if error.code() == ERROR_WRONG_PASSWORD.to_hresult() {
                anyhow::anyhow!("the PDF is protected with a password")
            } else {
                anyhow::anyhow!("the file is not a PDF, or is damaged")
            }
        })
}

/// Windows has already turned the page.
fn page_size(document: &PdfDocument, index: u32) -> Result<PageSize> {
    let size = document
        .GetPage(index)
        .and_then(|page| page.Size())
        .with_context(|| format!("page {} is damaged", index + 1))?;
    // The sizes have few digits, so 200 points would come out as 200.00002.
    let points = |units: f32| {
        let points = f64::from(units) * POINTS_PER_UNIT;
        ((points * 1000.).round() / 1000.).max(1.)
    };
    Ok(PageSize {
        width: points(size.Width),
        height: points(size.Height),
    })
}

pub(super) fn read_page_sizes(path: &Path) -> Result<Vec<PageSize>> {
    let document = open_document(path)?;
    let page_count = document.PageCount()?;
    anyhow::ensure!(page_count > 0, "the PDF has no pages");
    (0..page_count)
        .map(|index| page_size(&document, index))
        .collect()
}

/// Draws a page as blue, green, red and alpha bytes, from the top row down.
pub(super) fn draw_page(
    path: &Path,
    index: usize,
    pixel_width: usize,
) -> Result<(usize, usize, Vec<u8>)> {
    let document = open_document(path)?;
    let index = u32::try_from(index)?;
    let (width, height) = drawn_size(page_size(&document, index)?, pixel_width);
    let page = document.GetPage(index).context("the page is damaged")?;

    let options = PdfPageRenderOptions::new()?;
    options.SetDestinationWidth(width.try_into()?)?;
    options.SetDestinationHeight(height.try_into()?)?;
    options.SetBackgroundColor(Color {
        A: 255,
        R: 255,
        G: 255,
        B: 255,
    })?;
    // Windows only hands over image files, and this kind takes no time to pack and unpack.
    options.SetBitmapEncoderId(BitmapEncoder::BmpEncoderId()?)?;
    let image = InMemoryRandomAccessStream::new()?;
    page.RenderWithOptionsToStreamAsync(&image, &options)?
        .join()?;

    let decoder = BitmapDecoder::CreateAsync(&image)?.join()?;
    let pixels = decoder
        .GetPixelDataTransformedAsync(
            BitmapPixelFormat::Bgra8,
            BitmapAlphaMode::Premultiplied,
            &BitmapTransform::new()?,
            ExifOrientationMode::IgnoreExifOrientation,
            ColorManagementMode::DoNotColorManage,
        )?
        .join()?
        .DetachPixelData()?
        .to_vec();
    Ok((
        decoder.PixelWidth()? as usize,
        decoder.PixelHeight()? as usize,
        pixels,
    ))
}
