/*
 * color emoji fonts provide PNGs, not outlines; decode each requested image into memory once.
 * Memoize visible tiles only so repeated frames share the same decoded bitmap.
 */

use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, LazyLock, Mutex};

use fontconfig::Fontconfig;
use kanade_runtime::{Bitmap, MOST_PIXELS, MutexExt, font_file_bytes, request_frame};
use rustybuzz::ttf_parser::{GlyphId, RasterImageFormat};
use rustybuzz::{Face, UnicodeBuffer};

// the size asked of the font, which gives its nearest; the tile scales it to its cell
const PIXELS: u16 = 128;

// CELL (48.0) at 2x scale: keeps GPU textures mipmap-free and shrinks cached bitmaps
const TARGET_SIDE: u32 = 96;

// what each emoji's font holds, by emoji: none for one the font has no png of, and for all when
// there is no emoji font, so they show as letters
const PICTURES_LIMIT: usize = 96;

type Pictures = HashMap<&'static str, Option<Arc<Bitmap>>>;

static PICTURES: LazyLock<Mutex<Pictures>> = LazyLock::new(Mutex::default);

pub fn clear_cache() {
    *PICTURES.locked() = HashMap::new();
}

fn remember(key: &'static str, picture: Option<Arc<Bitmap>>) {
    let mut pictures = PICTURES.locked();
    if pictures.len() >= PICTURES_LIMIT && !pictures.contains_key(key) {
        pictures.clear();
    }
    pictures.insert(key, picture);
}

// one worker owns rasterization; visible requests wait in a bounded queue
const QUEUE: usize = 64;

static PENDING: LazyLock<Mutex<HashSet<&'static str>>> = LazyLock::new(Mutex::default);
static REQUESTS: LazyLock<Option<SyncSender<&'static str>>> = LazyLock::new(|| {
    let (send, receive) = mpsc::sync_channel::<&'static str>(QUEUE);

    std::thread::Builder::new()
        .name("emoji-pictures".into())
        .spawn(move || {
            while let Ok(key) = receive.recv() {
                let picture = std::panic::catch_unwind(|| drawn(key)).unwrap_or(None);

                remember(key, picture);
                PENDING.locked().remove(key);
                request_frame();
            }
        })
        .ok()?;

    Some(send)
});

// the font, read and parsed once: a tile drawn is a glyph looked up in it, so parsing it again for
// each would cost more than the drawing
static FACE: LazyLock<Option<Face<'static>>> = LazyLock::new(|| {
    let (bytes, index) = font()?;

    Face::from_slice(bytes, index)
});

pub enum TilePicture {
    Ready(Arc<Bitmap>),
    Pending,
    Missing,
}

// `emoji`'s picture, decoded the first time it is asked for
pub fn picture(emoji: &str) -> TilePicture {
    // a string not of the table's own is not one this memo can hold
    let Some(key) = emojis::get(emoji).map(|emoji| emoji.as_str()) else {
        return TilePicture::Missing;
    };

    if let Some(known) = PICTURES.locked().get(key) {
        return match known {
            Some(bitmap) => TilePicture::Ready(Arc::clone(bitmap)),
            None => TilePicture::Missing,
        };
    }

    if FACE.is_none() {
        remember(key, None);
        return TilePicture::Missing;
    }

    if !PENDING.locked().insert(key) {
        return TilePicture::Pending;
    }

    let Some(requests) = REQUESTS.as_ref() else {
        PENDING.locked().remove(key);
        remember(key, None);
        return TilePicture::Missing;
    };

    match requests.try_send(key) {
        Ok(()) => TilePicture::Pending,
        Err(TrySendError::Full(_)) => {
            PENDING.locked().remove(key);
            TilePicture::Pending
        }
        Err(TrySendError::Disconnected(_)) => {
            PENDING.locked().remove(key);
            remember(key, None);
            TilePicture::Missing
        }
    }
}

// what the emoji font holds for `emoji`, shaped as the Surface would draw it
fn drawn(emoji: &str) -> Option<Arc<Bitmap>> {
    let face = FACE.as_ref()?;

    // shaped, since a flag or a family is one glyph made of several characters
    let mut buffer = UnicodeBuffer::new();
    buffer.push_str(emoji);

    let shaped = rustybuzz::shape(face, &[], buffer);

    let [glyph] = shaped.glyph_infos() else {
        return None;
    };

    let id = GlyphId(u16::try_from(glyph.glyph_id).ok()?);

    let image = face
        .glyph_raster_image(id, PIXELS)
        .filter(|image| image.format == RasterImageFormat::PNG)?;

    let (width, height, pixels) = decode_png(image.data)?;
    let (width, height, pixels) = downscale(width, height, pixels, TARGET_SIDE);

    Some(Arc::new(Bitmap::from_rgba(width, height, pixels)))
}

fn decode_png(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::normalize_to_color8());

    let mut reader = decoder.read_info().ok()?;
    let info = reader.info();
    let (width, height) = (info.width, info.height);
    let pixels = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|count| usize::try_from(count).ok())
        .filter(|&count| count <= MOST_PIXELS)?;

    let size = reader.output_buffer_size()?;
    if size > MOST_PIXELS * 4 {
        return None;
    }

    let mut into = vec![0; size];
    let frame = reader.next_frame(&mut into).ok()?;
    into.truncate(frame.buffer_size());

    let rgba = match frame.color_type {
        png::ColorType::Rgba => into,
        png::ColorType::Rgb => into
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|&[r, g, b]| [r, g, b, 255])
            .collect(),
        png::ColorType::GrayscaleAlpha => into
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|&[gray, alpha]| [gray, gray, gray, alpha])
            .collect(),
        png::ColorType::Grayscale => into
            .iter()
            .flat_map(|&gray| [gray, gray, gray, 255])
            .collect(),
        png::ColorType::Indexed => return None,
    };

    if rgba.len() != pixels * 4 {
        return None;
    }

    Some((width, height, rgba))
}

// area-box downscale in premultiplied RGBA8, preserving aspect ratio and never upscaling
fn downscale(width: u32, height: u32, pixels: Vec<u8>, max_side: u32) -> (u32, u32, Vec<u8>) {
    if width == 0
        || height == 0
        || max_side == 0
        || (width <= max_side && height <= max_side)
        || pixels.len()
            != (width as usize)
                .saturating_mul(height as usize)
                .saturating_mul(4)
    {
        return (width, height, pixels);
    }

    let (new_width, new_height) = if width >= height {
        let h = ((u64::from(height) * u64::from(max_side) + u64::from(width) / 2)
            / u64::from(width))
        .max(1) as u32;
        (max_side, h)
    } else {
        let w = ((u64::from(width) * u64::from(max_side) + u64::from(height) / 2)
            / u64::from(height))
        .max(1) as u32;
        (w, max_side)
    };

    let scale_x = width as f32 / new_width as f32;
    let scale_y = height as f32 / new_height as f32;
    let mut out = Vec::with_capacity((new_width * new_height * 4) as usize);

    for dy in 0..new_height {
        let y0 = dy as f32 * scale_y;
        let y1 = (dy + 1) as f32 * scale_y;
        let sy_start = (y0.floor() as u32).min(height - 1);
        let sy_end = (y1.ceil() as u32).min(height);

        for dx in 0..new_width {
            let x0 = dx as f32 * scale_x;
            let x1 = (dx + 1) as f32 * scale_x;
            let sx_start = (x0.floor() as u32).min(width - 1);
            let sx_end = (x1.ceil() as u32).min(width);

            let mut sum_r = 0.0f32;
            let mut sum_g = 0.0f32;
            let mut sum_b = 0.0f32;
            let mut sum_a = 0.0f32;
            let mut sum_w = 0.0f32;

            for sy in sy_start..sy_end {
                let wy = (y1.min((sy + 1) as f32) - y0.max(sy as f32)).max(0.0);
                for sx in sx_start..sx_end {
                    let wx = (x1.min((sx + 1) as f32) - x0.max(sx as f32)).max(0.0);
                    let w = wx * wy;
                    let idx = ((sy * width + sx) * 4) as usize;
                    let a = f32::from(pixels[idx + 3]);
                    let pa = w * (a / 255.0);

                    sum_r += f32::from(pixels[idx]) * pa;
                    sum_g += f32::from(pixels[idx + 1]) * pa;
                    sum_b += f32::from(pixels[idx + 2]) * pa;
                    sum_a += a * w;
                    sum_w += w;
                }
            }

            if sum_w > 0.0 && sum_a > 0.0 {
                let out_a = (sum_a / sum_w).round().clamp(0.0, 255.0) as u8;
                let out_r = ((sum_r * 255.0) / sum_a).round().clamp(0.0, 255.0) as u8;
                let out_g = ((sum_g * 255.0) / sum_a).round().clamp(0.0, 255.0) as u8;
                let out_b = ((sum_b * 255.0) / sum_a).round().clamp(0.0, 255.0) as u8;
                out.extend_from_slice(&[out_r, out_g, out_b, out_a]);
            } else {
                out.extend_from_slice(&[0, 0, 0, 0]);
            }
        }
    }

    (new_width, new_height, out)
}

// the font fontconfig picks for emoji, and which of the file's fonts it is
fn font() -> Option<(&'static [u8], u32)> {
    let found = Fontconfig::new()?.find("emoji", None).ok()?;

    // fontconfig keeps a variable font's named style in the upper half, the file only knows the lower
    let index = found.index.unwrap_or(0) as u32 & 0xffff;

    match font_file_bytes(&found.path) {
        Ok(bytes) => Some((bytes, index)),
        Err(error) => {
            eprintln!("kanade: failed to read {}: {error}", found.path.display());
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downscale_preserves_aspect_ratio_clamps_to_target_and_skips_smaller() {
        // wider than tall: 192x96 -> 96x48
        let wide = vec![200u8; 192 * 96 * 4];
        let (w, h, out) = downscale(192, 96, wide, TARGET_SIDE);
        assert_eq!((w, h), (96, 48));
        assert_eq!(out.len(), 96 * 48 * 4);

        // taller than wide: 128x192 -> 64x96
        let tall = vec![150u8; 128 * 192 * 4];
        let (w, h, out) = downscale(128, 192, tall, TARGET_SIDE);
        assert_eq!((w, h), (64, 96));
        assert_eq!(out.len(), 64 * 96 * 4);

        // typical 136x128 emoji strike -> 96x90
        let strike = vec![255u8; 136 * 128 * 4];
        let (w, h, out) = downscale(136, 128, strike, TARGET_SIDE);
        assert_eq!((w, h), (96, 90));
        assert_eq!(out.len(), 96 * 90 * 4);

        // smaller or equal images are not upscaled
        let small = vec![42u8; 64 * 48 * 4];
        let (w, h, out) = downscale(64, 48, small.clone(), TARGET_SIDE);
        assert_eq!((w, h), (64, 48));
        assert_eq!(out, small);

        // premultiplied alpha weighting avoids dark fringes from transparent neighbors
        let mut edge = vec![0u8; 4 * 2 * 4];
        // left 2x2 is solid red, right 2x2 is transparent black
        for y in 0..2 {
            for x in 0..2 {
                let idx = (y * 4 + x) * 4;
                edge[idx..idx + 4].copy_from_slice(&[200, 40, 20, 255]);
            }
        }
        let (w, h, out) = downscale(4, 2, edge, 2);
        assert_eq!((w, h), (2, 1));
        assert_eq!(&out[0..4], &[200, 40, 20, 255]);
        assert_eq!(&out[4..8], &[0, 0, 0, 0]);
    }
}
