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

pub(super) async fn review(
    port: u16,
    task_id: &str,
    allowlist: &Path,
    presets: &[String],
    images: [&Path; 3],
    native_only: bool,
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    use gemlatch::exec::AllowlistExecutor;
    use gemlatch::local_http::{get_json, post_json};
    use gemlatch::sandbox::SandboxPath;
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    let [reference, actual, output] = images;
    gemlatch::runtime_state::validate_task_id(task_id)?;
    let task_path = format!("/local/tasks/{task_id}");
    let timeout = Duration::from_secs(5);
    let health = get_json::<serde_json::Value>(port, "/health", timeout).await?;
    if !native_only && health["read_image"] != true {
        return Err("the gateway must enable read_image for visual review".into());
    }
    let snapshot = get_json::<serde_json::Value>(port, &task_path, timeout).await?;
    if snapshot["activity"] == "terminal" {
        return Err("the original task has ended".into());
    }
    let root = snapshot["task"]["execution_root"]
        .as_str()
        .ok_or("the task has no bound execution workspace")?;
    if [reference, actual, output]
        .iter()
        .any(|path| path.is_absolute())
    {
        return Err("image paths must be relative to the task workspace".into());
    }
    let sandbox = SandboxPath::new(root)?;
    let reference_path = sandbox.resolve_existing(reference)?;
    let actual_path = sandbox.resolve_for_write(actual)?;
    let comparison_path = sandbox.resolve_for_write(output)?;
    if actual_path == comparison_path || actual_path.exists() || comparison_path.exists() {
        return Err("capture and comparison require distinct new output paths".into());
    }
    let executor = AllowlistExecutor::load(root, allowlist)?;
    for preset in presets {
        executor.validate(preset, &[])?;
    }
    let mut steps = Vec::with_capacity(presets.len());
    for preset in presets {
        let result = executor
            .execute(preset, &[], None, CancellationToken::new())
            .await?;
        if !result.passed() {
            return Err(format!("preset {preset} failed: {}", result.render()).into());
        }
        steps.push(json!({"preset": preset, "elapsed_ms": result.elapsed_ms}));
    }
    let actual_path = sandbox.resolve_existing(actual)?;
    let comparison_path = sandbox.resolve_for_write(output)?;
    let comparison = compare(&reference_path, &actual_path, &comparison_path, None)?;
    let images = json!({"reference": reference, "actual": actual, "comparison": output});
    if native_only {
        return Ok(json!({
            "task_id": task_id,
            "steps": steps,
            "images": images,
            "comparison": comparison,
            "native_attachments": [reference_path, actual_path, comparison_path],
        }));
    }
    let instruction = format!(
        "Visual acceptance for the current task. Use read_image on these workspace-relative paths: {images}. Verify that all three returned images expose visible pixels. If only metadata is visible, report that visual review requires native PNG attachments. Compare the running UI against the reference, fix any differences, and report the visual verdict and any remaining differences in the final task report."
    );
    let receipt = post_json::<serde_json::Value>(
        port,
        &format!("{task_path}/instructions"),
        &json!(instruction),
        timeout,
    )
    .await
    .map_err(|error| {
        format!(
            "comparison saved at {}; could not queue review: {error}",
            comparison_path.display()
        )
    })?;
    Ok(
        json!({"task_id": task_id, "steps": steps, "images": images, "comparison": comparison, "instruction": receipt}),
    )
}
