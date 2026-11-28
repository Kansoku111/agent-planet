//! Images returned by `read`.
//!
//! An image block stays in the conversation and rides every later request, so an
//! image a provider would refuse must never get in. As in dsh's attachment
//! store, a picture is brought down to about 2048×2048 pixels.

use std::fs::File;
use std::io::{Cursor, Read};
use std::path::Path;

use ad_core::{CancellationToken, ContentBlock, ToolOutput};
use base64::Engine as _;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader};
use serde_json::json;

use crate::{ABORTED, Failure};

/// Largest file read at all.
const MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;
/// Largest source decoded; a small file can declare an enormous picture.
const MAX_SOURCE_PIXELS: u64 = 64_000_000;
const MAX_PIXELS: u64 = 2048 * 2048;
/// Anthropic refuses a side longer than 8000 px.
const MAX_SIDE: u32 = 8000;
/// Anthropic refuses more than 5 MB per image; this stays under it even if
/// counted after base64.
const MAX_BYTES: usize = 3_750_000;

fn sniff(head: &[u8]) -> Option<ImageFormat> {
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(ImageFormat::Png)
    } else if head.starts_with(b"\xff\xd8\xff") {
        Some(ImageFormat::Jpeg)
    } else if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        Some(ImageFormat::Gif)
    } else if head.len() >= 12 && head.starts_with(b"RIFF") && &head[8..12] == b"WEBP" {
        Some(ImageFormat::WebP)
    } else {
        None
    }
}

/// Decided by the file's signature, so a misnamed image is still shown.
pub(crate) fn looks_like_image(path: &Path) -> bool {
    let mut head = Vec::with_capacity(12);
    File::open(path)
        .and_then(|file| file.take(12).read_to_end(&mut head))
        .is_ok_and(|_| sniff(&head).is_some())
}

struct Prepared {
    media_type: &'static str,
    data: Vec<u8>,
    width: u32,
    height: u32,
    original: Option<(u32, u32)>,
}

pub(crate) fn read(
    file: File,
    shown: &str,
    cancel: &CancellationToken,
) -> Result<ToolOutput, Failure> {
    let mut data = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut data)
        .map_err(|error| format!("cannot read \"{shown}\": {error}"))?;
    if data.len() as u64 > MAX_FILE_BYTES {
        return Err(format!(
            "cannot read \"{shown}\": the image is larger than {MAX_FILE_BYTES} bytes; downscale it and read the smaller copy"
        ));
    }
    let image = prepare(data, shown, cancel)?;
    let Prepared {
        media_type,
        data,
        width,
        height,
        original,
    } = image;

    let scaled = original.map_or(String::new(), |(from_width, from_height)| {
        let x = format!("{:.2}", f64::from(from_width) / f64::from(width));
        let y = format!("{:.2}", f64::from(from_height) / f64::from(height));
        let advice = if x == y {
            format!("multiply coordinates by {x}")
        } else {
            format!("multiply x coordinates by {x} and y coordinates by {y}")
        };
        format!(" (downscaled from {from_width}x{from_height} px; {advice} to locate features in the original file)")
    });
    let text = format!(
        "<path>{shown}</path>\n<type>image</type>\n<content>\n{media_type} image, {width}x{height} px, {} bytes{scaled}\n</content>",
        data.len()
    );
    Ok(ToolOutput {
        content: vec![
            ContentBlock::text(text),
            ContentBlock::Image {
                media_type: media_type.into(),
                data: base64::engine::general_purpose::STANDARD.encode(&data),
            },
        ],
        is_error: false,
        details: Some(json!({ "path": shown })),
    })
}

fn media_type(format: ImageFormat) -> &'static str {
    match format {
        ImageFormat::Jpeg => "image/jpeg",
        ImageFormat::WebP => "image/webp",
        _ => "image/png",
    }
}

fn prepare(data: Vec<u8>, shown: &str, cancel: &CancellationToken) -> Result<Prepared, Failure> {
    let corrupt = |_| {
        format!(
            "cannot read \"{shown}\": the bytes do not decode as a supported PNG/JPEG/WebP/GIF image; the file may be truncated or corrupt"
        )
    };
    let format =
        sniff(&data).ok_or_else(|| format!("cannot read \"{shown}\": not a supported image"))?;
    let mut decoder = ImageReader::with_format(Cursor::new(&data), format)
        .into_decoder()
        .map_err(corrupt)?;
    let (width, height) = decoder.dimensions();
    if u64::from(width) * u64::from(height) > MAX_SOURCE_PIXELS {
        return Err(format!(
            "cannot read \"{shown}\": the image exceeds the {MAX_SOURCE_PIXELS}-pixel decoded-size limit; downscale the image and read the smaller copy"
        ));
    }
    let orientation = decoder.orientation().map_err(corrupt)?;
    // Decoding everything also proves the file is not truncated.
    let mut picture = DynamicImage::from_decoder(decoder).map_err(corrupt)?;
    if cancel.is_cancelled() {
        return Err(ABORTED.into());
    }

    let fits = u64::from(width) * u64::from(height) <= MAX_PIXELS
        && width.max(height) <= MAX_SIDE
        && data.len() <= MAX_BYTES;
    let upright = orientation == image::metadata::Orientation::NoTransforms;
    // Some providers refuse animated GIFs, so a GIF is always sent as the PNG
    // of its first frame.
    if fits && upright && format != ImageFormat::Gif {
        return Ok(Prepared {
            media_type: media_type(format),
            data,
            width,
            height,
            original: None,
        });
    }

    picture.apply_orientation(orientation);
    let (width, height) = (picture.width(), picture.height());
    let area = f64::from(width) * f64::from(height);
    let mut scale = (MAX_PIXELS as f64 / area)
        .sqrt()
        .min(f64::from(MAX_SIDE) / f64::from(width.max(height)))
        .min(1.0);
    loop {
        if cancel.is_cancelled() {
            return Err(ABORTED.into());
        }
        let side = |length: u32| ((f64::from(length) * scale).floor() as u32).max(1);
        let (new_width, new_height) = (side(width), side(height));
        let resized = if (new_width, new_height) == (width, height) {
            picture.clone()
        } else {
            picture.resize_exact(new_width, new_height, FilterType::Triangle)
        };
        let (kind, encoded) = encode(&resized, format).map_err(corrupt)?;
        if encoded.len() <= MAX_BYTES || new_width.max(new_height) <= 64 {
            return Ok(Prepared {
                media_type: kind,
                data: encoded,
                width: new_width,
                height: new_height,
                original: ((new_width, new_height) != (width, height)).then_some((width, height)),
            });
        }
        scale *= 0.8;
    }
}

/// Photographs stay JPEG. Everything else becomes PNG unless an opaque picture
/// is too large that way.
fn encode(
    picture: &DynamicImage,
    source: ImageFormat,
) -> image::ImageResult<(&'static str, Vec<u8>)> {
    let jpeg = |picture: &DynamicImage| {
        let mut out = Vec::new();
        picture
            .to_rgb8()
            .write_with_encoder(JpegEncoder::new_with_quality(&mut out, 85))?;
        image::ImageResult::Ok(("image/jpeg", out))
    };
    if source == ImageFormat::Jpeg {
        return jpeg(picture);
    }
    let mut out = Vec::new();
    let encoder = PngEncoder::new(&mut out);
    if picture.color().has_alpha() {
        picture.to_rgba8().write_with_encoder(encoder)?;
    } else {
        picture.to_rgb8().write_with_encoder(encoder)?;
        if out.len() > MAX_BYTES {
            return jpeg(picture);
        }
    }
    Ok(("image/png", out))
}
