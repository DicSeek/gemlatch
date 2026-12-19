use std::io::{self, Cursor};
use std::path::Path;

use image::{DynamicImage, ImageFormat, ImageReader, RgbaImage, imageops};
use serde_json::json;

const MAX_SCREENSHOT_DIMENSION: u32 = 4096;
const MAX_DECODED_BYTES: u64 = 64 * 1024 * 1024;

fn read_screenshot(path: &Path) -> Result<RgbaImage, Box<dyn std::error::Error>> {
    let bytes = gemlatch::budgets::read_file(path, gemlatch::budgets::REPORT_BYTES)?;
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SCREENSHOT_DIMENSION);
    limits.max_image_height = Some(MAX_SCREENSHOT_DIMENSION);
    limits.max_alloc = Some(MAX_DECODED_BYTES);
    reader.limits(limits);
    Ok(reader.decode()?.into_rgba8())
}

pub(super) fn compare(
    reference: &Path,
    actual: &Path,
    output: &Path,
    opacity: Option<u8>,
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let reference = read_screenshot(reference)?;
    let actual = read_screenshot(actual)?;
    let same_size = reference.dimensions() == actual.dimensions();
    let changed_pixels = same_size.then(|| {
        reference
            .pixels()
            .zip(actual.pixels())
            .filter(|(reference, actual)| reference != actual)
            .count()
    });
    let comparison = if let Some(opacity) = opacity {
        if !same_size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "overlay requires screenshots with the same dimensions",
            )
            .into());
        }
        let mut comparison = reference.clone();
        let mut foreground = actual.clone();
        for pixel in foreground.pixels_mut() {
            pixel[3] = (u16::from(pixel[3]) * u16::from(opacity) / 100) as u8;
        }
        imageops::overlay(&mut comparison, &foreground, 0, 0);
        comparison
    } else {
        let mut comparison = RgbaImage::new(
            reference.width() + actual.width(),
            reference.height().max(actual.height()),
        );
        imageops::replace(&mut comparison, &reference, 0, 0);
        imageops::replace(&mut comparison, &actual, i64::from(reference.width()), 0);
        comparison
    };
    let parent = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut rendered = tempfile::NamedTempFile::new_in(parent)?;
    DynamicImage::ImageRgba8(comparison).write_to(rendered.as_file_mut(), ImageFormat::Png)?;
    rendered.persist_noclobber(output)?;
    Ok(json!({
        "output": output,
        "layout": if opacity.is_some() { "overlay" } else { "side_by_side" },
        "reference_dimensions": reference.dimensions(),
        "actual_dimensions": actual.dimensions(),
        "changed_pixels": changed_pixels,
        "changed_fraction": changed_pixels.map(|count| {
            count as f64 / f64::from(reference.width() * reference.height())
        }),
    }))
}
