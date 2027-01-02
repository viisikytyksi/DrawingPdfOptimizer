//! Colour / monochrome auto-classification and colour JPEG compression.
//!
//! A scanned drawing is usually either a monochrome (greyscale / 1-bit)
//! sheet or a genuinely coloured image. Colour images are kept as JPEG
//! (downscaled to an A4 box at the colour DPI), while monochrome images
//! go through the 1-bit pipeline. This module decides which bucket an
//! RGB raster belongs to, and performs the JPEG encoding for the colour
//! bucket.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageClass {
    Monochrome,
    Markup,
    Color,
}

/// Compute the hue of an RGB colour in degrees, in the range `[0, 360)`.
///
/// Returns `0.0` for achromatic colours (`max == min`), where hue is
/// undefined; callers only use this for chromatic pixels.
fn hue_degrees(r: u8, g: u8, b: u8) -> f64 {
    let r = r as f64;
    let g = g as f64;
    let b = b as f64;
    let max_c = r.max(g).max(b);
    let min_c = r.min(g).min(b);
    if max_c == min_c {
        return 0.0;
    }
    let chroma = max_c - min_c;
    let hue = if max_c == r {
        60.0 * (((g - b) / chroma) % 6.0)
    } else if max_c == g {
        60.0 * ((b - r) / chroma + 2.0)
    } else {
        60.0 * ((r - g) / chroma + 4.0)
    };
    if hue < 0.0 {
        hue + 360.0
    } else {
        hue
    }
}

/// Classify an RGB raster as monochrome or colour.
///
/// Samples up to ~65,536 pixels evenly across the image and applies:
///
/// 1. Achromatic rule: fewer than 2% chromatic pixels (`chroma > 20`)
///    means the image is effectively greyscale.
/// 2. Single-hue rule: if at least 90% of chromatic pixels fall in a
///    5-bin (50°) circular hue window *and* the image looks like a
///    document (top-3 luminance bins hold >= 60% of pixels, or the
///    average chroma of chromatic pixels is `< 65`), it is a tinted
///    scan (blueprint, yellowed paper, single-colour drawing) rather
///    than a photo, so it is treated as monochrome.
pub fn classify_rgb(rgb: &[u8], width: u32, height: u32) -> ImageClass {
    if width == 0 || height == 0 {
        return ImageClass::Monochrome;
    }
    let total_pixels = width as usize * height as usize;
    if rgb.len() < total_pixels.saturating_mul(3) {
        return ImageClass::Monochrome;
    }

    let step = (total_pixels / 131_072).max(1);

    let mut sampled_count: usize = 0;
    let mut chromatic_count: usize = 0;
    let mut white_bg_count: usize = 0;
    let mut vivid_count: usize = 0;
    let mut hue_hist = [0usize; 36];
    let mut lum_hist = [0usize; 16];
    let mut chroma_sum: f64 = 0.0;

    for idx in (0..total_pixels).step_by(step) {
        let off = idx * 3;
        if off + 2 >= rgb.len() {
            continue;
        }
        let r = rgb[off];
        let g = rgb[off + 1];
        let b = rgb[off + 2];
        sampled_count += 1;

        let max_c = r.max(g).max(b);
        let min_c = r.min(g).min(b);
        let chroma = max_c - min_c;

        // Luminance histogram (16 bins) over *all* sampled pixels.
        let luma = (77 * r as u32 + 150 * g as u32 + 29 * b as u32) >> 8;
        let lum_bin = ((luma as usize) / 16).min(15);
        lum_hist[lum_bin] += 1;

        if luma >= 190 && chroma <= 28 {
            white_bg_count += 1;
        }
        if chroma > 40 {
            vivid_count += 1;
        }

        if chroma > 20 {
            chromatic_count += 1;
            let hue = hue_degrees(r, g, b);
            let bin = ((hue / 10.0) as usize).min(35);
            hue_hist[bin] += 1;
            chroma_sum += chroma as f64;
        }
    }

    if sampled_count == 0 {
        return ImageClass::Monochrome;
    }

    // Rule 0 (few-color markup drawing): predominantly white paper with vivid
    // red/blue/green/orange pen or stamp annotations (even if <2% of total area).
    let white_bg_ratio = white_bg_count as f64 / sampled_count as f64;
    let vivid_ratio = vivid_count as f64 / sampled_count as f64;
    if white_bg_ratio >= 0.65 && vivid_count >= 12 && (0.0002..=0.18).contains(&vivid_ratio) {
        return ImageClass::Markup;
    }

    // Rule 1 (achromatic): < 2% chromatic pixels.
    let chromatic_ratio = chromatic_count as f64 / sampled_count as f64;
    if chromatic_ratio < 0.02 {
        return ImageClass::Monochrome;
    }

    // Rule 2 (single-hue tinted scan).
    // Maximum sum of any 5 consecutive circular hue bins.
    let mut max_5bin_sum: usize = 0;
    for start in 0..36 {
        let mut sum = 0usize;
        for k in 0..5 {
            sum += hue_hist[(start + k) % 36];
        }
        if sum > max_5bin_sum {
            max_5bin_sum = sum;
        }
    }

    let dominant_hue_ratio = if chromatic_count > 0 {
        max_5bin_sum as f64 / chromatic_count as f64
    } else {
        0.0
    };

    let mut sorted_lum = lum_hist;
    sorted_lum.sort_unstable_by(|a, b| b.cmp(a));
    let top3: usize = sorted_lum.iter().take(3).sum();
    let top3_ratio = top3 as f64 / sampled_count as f64;

    let avg_chroma = if chromatic_count > 0 {
        chroma_sum / chromatic_count as f64
    } else {
        0.0
    };

    if dominant_hue_ratio >= 0.90 && (top3_ratio >= 0.60 || avg_chroma < 65.0) {
        return ImageClass::Monochrome;
    }

    ImageClass::Color
}

/// Pixel box for an A4 sheet at `dpi`, matched to the orientation of
/// `w` x `h` (landscape when `w >= h`, portrait otherwise).
///
/// A4 = 297 mm x 210 mm = 11.6929 in x 8.2677 in.
pub fn a4_pixel_box(w: u32, h: u32, dpi: u32) -> (u32, u32) {
    let short = (8.2677 * dpi as f64).round() as u32;
    let long = (11.6929 * dpi as f64).round() as u32;
    if w >= h {
        (long, short)
    } else {
        (short, long)
    }
}

/// Downscale (never upscale) an RGB raster to fit the A4 pixel box at
/// `dpi` and encode it as JPEG at `quality` (clamped to 50..=95).
///
/// Returns `(jpeg_bytes, new_width, new_height)`.
pub fn compress_color_jpeg(
    rgb: &[u8],
    width: u32,
    height: u32,
    dpi: u32,
    quality: u8,
) -> Result<(Vec<u8>, u32, u32), String> {
    if width == 0 || height == 0 {
        return Err("compress_color_jpeg: zero dimension".to_string());
    }
    if rgb.len()
        < (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(3)
    {
        return Err("compress_color_jpeg: rgb buffer too short".to_string());
    }

    let (max_w, max_h) = a4_pixel_box(width, height, dpi);
    if max_w == 0 || max_h == 0 {
        return Err("compress_color_jpeg: dpi produces an empty A4 box".to_string());
    }

    let (new_w, new_h) = if width <= max_w && height <= max_h {
        (width, height)
    } else {
        let scale = (max_w as f64 / width as f64).min(max_h as f64 / height as f64);
        let nw = ((width as f64 * scale).round() as u32).max(1).min(max_w);
        let nh = ((height as f64 * scale).round() as u32).max(1).min(max_h);
        (nw, nh)
    };

    let mut out: Vec<u8> = Vec::new();
    let mut encoder =
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality.clamp(50, 95));
    if new_w == width && new_h == height {
        let expected_len = (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(3);
        encoder
            .encode(&rgb[..expected_len], width, height, image::ExtendedColorType::Rgb8)
            .map_err(|e| format!("compress_color_jpeg: JPEG encode failed: {e}"))?;
    } else {
        let src_ref = fast_image_resize::images::ImageRef::new(width, height, rgb, fast_image_resize::PixelType::U8x3)
            .map_err(|e| format!("compress_color_jpeg: invalid source buffer: {e}"))?;
        let mut dst_img = fast_image_resize::images::Image::new(new_w, new_h, fast_image_resize::PixelType::U8x3);
        let mut resizer = fast_image_resize::Resizer::new();
        resizer
            .resize(&src_ref, &mut dst_img, &fast_image_resize::ResizeOptions::new().resize_alg(fast_image_resize::ResizeAlg::Convolution(fast_image_resize::FilterType::Bilinear)))
            .map_err(|e| format!("compress_color_jpeg: resize failed: {e}"))?;
        encoder
            .encode(dst_img.buffer(), new_w, new_h, image::ExtendedColorType::Rgb8)
            .map_err(|e| format!("compress_color_jpeg: JPEG encode failed: {e}"))?;
    }
    Ok((out, new_w, new_h))
}

/// Classify a decoded image: grayscale (no `rgb`) is Monochrome, otherwise
/// delegate to [`classify_rgb`]. Takes a borrowed slice so callers need not clone.
pub fn classify_image(rgb: Option<&[u8]>, width: u32, height: u32) -> ImageClass {
    match rgb {
        None => ImageClass::Monochrome,
        Some(rgb) => classify_rgb(rgb, width, height),
    }
}

/// Downscale (never upscale) a grayscale raster to fit the A4 pixel box at
/// `dpi` and encode it as JPEG at `quality` (clamped to 50..=95).
///
/// Returns `(jpeg_bytes, new_width, new_height)`.
pub fn compress_gray_jpeg(
    gray: &[u8],
    width: u32,
    height: u32,
    dpi: u32,
    quality: u8,
) -> Result<(Vec<u8>, u32, u32), String> {
    if width == 0 || height == 0 {
        return Err("compress_gray_jpeg: zero dimension".to_string());
    }
    if gray.len() < (width as usize).saturating_mul(height as usize) {
        return Err("compress_gray_jpeg: gray buffer too short".to_string());
    }
    let (max_w, max_h) = a4_pixel_box(width, height, dpi);
    if max_w == 0 || max_h == 0 {
        return Err("compress_gray_jpeg: dpi produces an empty A4 box".to_string());
    }
    let (new_w, new_h) = if width <= max_w && height <= max_h {
        (width, height)
    } else {
        let scale = (max_w as f64 / width as f64).min(max_h as f64 / height as f64);
        let nw = ((width as f64 * scale).round() as u32).max(1).min(max_w);
        let nh = ((height as f64 * scale).round() as u32).max(1).min(max_h);
        (nw, nh)
    };
    let mut out: Vec<u8> = Vec::new();
    let mut encoder =
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality.clamp(50, 95));
    if new_w == width && new_h == height {
        let expected_len = (width as usize).saturating_mul(height as usize);
        encoder
            .encode(&gray[..expected_len], width, height, image::ExtendedColorType::L8)
            .map_err(|e| format!("compress_gray_jpeg: JPEG encode failed: {e}"))?;
    } else {
        let src_ref = fast_image_resize::images::ImageRef::new(width, height, gray, fast_image_resize::PixelType::U8)
            .map_err(|e| format!("compress_gray_jpeg: invalid source buffer: {e}"))?;
        let mut dst_img = fast_image_resize::images::Image::new(new_w, new_h, fast_image_resize::PixelType::U8);
        let mut resizer = fast_image_resize::Resizer::new();
        resizer
            .resize(&src_ref, &mut dst_img, &fast_image_resize::ResizeOptions::new().resize_alg(fast_image_resize::ResizeAlg::Convolution(fast_image_resize::FilterType::Bilinear)))
            .map_err(|e| format!("compress_gray_jpeg: resize failed: {e}"))?;
        encoder
            .encode(dst_img.buffer(), new_w, new_h, image::ExtendedColorType::L8)
            .map_err(|e| format!("compress_gray_jpeg: JPEG encode failed: {e}"))?;
    }
    Ok((out, new_w, new_h))
}

/// 12-colour (4-bit) drawing-markup palette: crisp white background, black/gray
/// CAD lines, and vivid red/blue/green/orange/purple/cyan handwritten annotations.
pub const MARKUP_PALETTE: [[u8; 3]; 12] = [
    [255, 255, 255], // 0: White (paper background)
    [0, 0, 0],       // 1: Black (CAD lines / black text)
    [96, 96, 96],    // 2: Dark gray (fine lines / anti-alias)
    [176, 176, 176], // 3: Light gray (light hatch / subtle anti-alias)
    [210, 25, 25],   // 4: Red (red pen / red stamp)
    [238, 135, 135], // 5: Light red / pink (anti-aliased red edge)
    [20, 80, 205],   // 6: Blue (blue pen)
    [120, 170, 240], // 7: Light blue (anti-aliased blue edge)
    [20, 145, 55],   // 8: Green (green pen)
    [230, 155, 15],  // 9: Orange / yellow (highlighter / orange pen)
    [140, 45, 180],  // 10: Purple
    [0, 155, 190],   // 11: Cyan
];

pub fn markup_palette_bytes() -> Vec<u8> {
    let mut out = Vec::with_capacity(MARKUP_PALETTE.len() * 3);
    for rgb in MARKUP_PALETTE {
        out.extend_from_slice(&rgb);
    }
    out
}

#[inline]
fn quantize_markup_pixel(r: u8, g: u8, b: u8) -> u8 {
    let max_c = r.max(g).max(b);
    let min_c = r.min(g).min(b);
    let chroma = max_c - min_c;
    let luma = (77 * r as u32 + 150 * g as u32 + 29 * b as u32) >> 8;

    if chroma >= 30 {
        let hue = hue_degrees(r, g, b);
        if !(22.0..335.0).contains(&hue) {
            if luma >= 155 && chroma < 110 { 5 } else { 4 }
        } else if hue < 75.0 {
            if luma >= 225 && chroma < 45 { 0 } else { 9 }
        } else if hue < 160.0 {
            8
        } else if hue < 205.0 {
            11
        } else if hue < 265.0 {
            if luma >= 165 && chroma < 110 { 7 } else { 6 }
        } else if hue >= 310.0 && luma >= 155 {
            5
        } else {
            10
        }
    } else if luma >= 210 {
        0
    } else if luma >= 150 {
        3
    } else if luma >= 90 {
        2
    } else {
        1
    }
}

/// Quantize a few-colour markup drawing into a crisp 4-bit `/Indexed /DeviceRGB`
/// image compressed with `/FlateDecode` + PNG Up predictor (`/Predictor 12`).
///
/// Downscales (never upscales) to fit the A3 pixel box at `dpi` so fine CAD
/// lines and handwritten red/blue annotations remain razor-sharp.
/// Returns `(flate_bytes, new_width, new_height)`.
pub fn compress_markup_indexed(
    rgb: &[u8],
    width: u32,
    height: u32,
    dpi: u32,
) -> Result<(Vec<u8>, u32, u32), String> {
    use std::io::Write;

    if width == 0 || height == 0 {
        return Err("compress_markup_indexed: zero dimension".to_string());
    }
    let expected_len = (width as usize)
        .saturating_mul(height as usize)
        .saturating_mul(3);
    if rgb.len() < expected_len {
        return Err("compress_markup_indexed: rgb buffer too short".to_string());
    }

    let (max_w, max_h) = crate::pipeline::a3_pixel_box(width, height, dpi);
    if max_w == 0 || max_h == 0 {
        return Err("compress_markup_indexed: dpi produces an empty A3 box".to_string());
    }

    let (new_w, new_h) = if width <= max_w && height <= max_h {
        (width, height)
    } else {
        let scale = (max_w as f64 / width as f64).min(max_h as f64 / height as f64);
        let nw = ((width as f64 * scale).round() as u32).max(1).min(max_w);
        let nh = ((height as f64 * scale).round() as u32).max(1).min(max_h);
        (nw, nh)
    };

    let resized_storage: Option<Vec<u8>> = if new_w == width && new_h == height {
        None
    } else {
        let src_ref = fast_image_resize::images::ImageRef::new(
            width,
            height,
            &rgb[..expected_len],
            fast_image_resize::PixelType::U8x3,
        )
        .map_err(|e| format!("compress_markup_indexed: invalid source buffer: {e}"))?;
        let mut dst_img =
            fast_image_resize::images::Image::new(new_w, new_h, fast_image_resize::PixelType::U8x3);
        let mut resizer = fast_image_resize::Resizer::new();
        resizer
            .resize(
                &src_ref,
                &mut dst_img,
                &fast_image_resize::ResizeOptions::new().resize_alg(
                    fast_image_resize::ResizeAlg::Convolution(
                        fast_image_resize::FilterType::Bilinear,
                    ),
                ),
            )
            .map_err(|e| format!("compress_markup_indexed: resize failed: {e}"))?;
        Some(dst_img.into_vec())
    };
    let pixels: &[u8] = match &resized_storage {
        Some(v) => v.as_slice(),
        None => &rgb[..expected_len],
    };

    let w = new_w as usize;
    let h = new_h as usize;
    let row_bytes = (w + 1) / 2;
    let mut prev_row = vec![0u8; row_bytes];
    let mut curr_row = vec![0u8; row_bytes];
    let mut filtered_row = vec![0u8; row_bytes + 1];

    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    for y in 0..h {
        let row_rgb = &pixels[y * w * 3..(y + 1) * w * 3];
        for bx in 0..row_bytes {
            let x0 = bx * 2;
            let o0 = x0 * 3;
            let hi = quantize_markup_pixel(row_rgb[o0], row_rgb[o0 + 1], row_rgb[o0 + 2]);
            let lo = if x0 + 1 < w {
                let o1 = (x0 + 1) * 3;
                quantize_markup_pixel(row_rgb[o1], row_rgb[o1 + 1], row_rgb[o1 + 2])
            } else {
                0
            };
            curr_row[bx] = (hi << 4) | (lo & 0x0f);
        }
        // PNG Up predictor (filter byte 2): diffs against previous packed row.
        filtered_row[0] = 2;
        for bx in 0..row_bytes {
            filtered_row[bx + 1] = curr_row[bx].wrapping_sub(prev_row[bx]);
        }
        encoder
            .write_all(&filtered_row)
            .map_err(|e| format!("compress_markup_indexed: flate write failed: {e}"))?;
        std::mem::swap(&mut prev_row, &mut curr_row);
    }
    let flate_bytes = encoder
        .finish()
        .map_err(|e| format!("compress_markup_indexed: flate finish failed: {e}"))?;
    Ok((flate_bytes, new_w, new_h))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid_rgb(w: u32, h: u32, pixel: (u8, u8, u8)) -> Vec<u8> {
        let mut v = Vec::with_capacity((w * h * 3) as usize);
        for _ in 0..w * h {
            v.extend_from_slice(&[pixel.0, pixel.1, pixel.2]);
        }
        v
    }

    #[test]
    fn gray_pixels_are_monochrome() {
        // Pure greyscale ramp: r == g == b everywhere.
        let mut rgb = Vec::new();
        for y in 0..20u32 {
            for x in 0..20u32 {
                let v = ((x * 7 + y * 11) % 256) as u8;
                rgb.extend_from_slice(&[v, v, v]);
            }
        }
        assert_eq!(classify_rgb(&rgb, 20, 20), ImageClass::Monochrome);

        // Solid mid-grey.
        assert_eq!(
            classify_rgb(&solid_rgb(10, 10, (128, 128, 128)), 10, 10),
            ImageClass::Monochrome
        );
        // Black / white only.
        assert_eq!(
            classify_rgb(&solid_rgb(10, 10, (0, 0, 0)), 10, 10),
            ImageClass::Monochrome
        );
    }

    #[test]
    fn degenerate_inputs_are_monochrome() {
        assert_eq!(classify_rgb(&[], 0, 0), ImageClass::Monochrome);
        assert_eq!(classify_rgb(&[], 10, 10), ImageClass::Monochrome);
        assert_eq!(classify_rgb(&[1, 2, 3], 0, 10), ImageClass::Monochrome);
        assert_eq!(classify_rgb(&[1, 2, 3], 10, 0), ImageClass::Monochrome);
        // Short buffer: 10x10 needs 300 bytes.
        assert_eq!(classify_rgb(&vec![128; 10], 10, 10), ImageClass::Monochrome);
    }

    #[test]
    fn colorful_multi_hue_is_color() {
        // Cycle through six well-separated hues.
        let palette: [(u8, u8, u8); 6] = [
            (255, 0, 0),   // red, hue 0
            (255, 255, 0), // yellow, hue 60
            (0, 255, 0),   // green, hue 120
            (0, 255, 255), // cyan, hue 180
            (0, 0, 255),   // blue, hue 240
            (255, 0, 255), // magenta, hue 300
        ];
        let (w, h) = (60u32, 60u32);
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for i in 0..w * h {
            let p = palette[(i as usize) % palette.len()];
            rgb.extend_from_slice(&[p.0, p.1, p.2]);
        }
        assert_eq!(classify_rgb(&rgb, w, h), ImageClass::Color);
    }

    #[test]
    fn blueprint_single_hue_is_monochrome() {
        // Light-blue paper with dark-blue lines: both hues are blue
        // (within a 50-degree window) and the image is document-like
        // (two dominant luminance levels).
        let (w, h) = (100u32, 100u32);
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h {
            for x in 0..w {
                let pixel = if x % 10 == 0 || y % 10 == 0 {
                    (0, 0, 139) // dark blue lines
                } else {
                    (200, 220, 240) // light-blue paper
                };
                rgb.extend_from_slice(&[pixel.0, pixel.1, pixel.2]);
            }
        }
        assert_eq!(classify_rgb(&rgb, w, h), ImageClass::Monochrome);
    }

    #[test]
    fn yellowed_paper_scan_is_monochrome() {
        // Warm beige background with dark gray lines: the only
        // chromatic hue is the paper tint, with low average chroma
        // and a dominant luminance bin.
        let (w, h) = (100u32, 100u32);
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h {
            for x in 0..w {
                let pixel = if x % 10 == 0 || y % 10 == 0 {
                    (70, 70, 70) // dark gray lines
                } else {
                    (238, 228, 195) // warm beige paper
                };
                rgb.extend_from_slice(&[pixel.0, pixel.1, pixel.2]);
            }
        }
        assert_eq!(classify_rgb(&rgb, w, h), ImageClass::Monochrome);
    }

    #[test]
    fn a4_pixel_box_at_150dpi() {
        // Landscape: long side first.
        assert_eq!(a4_pixel_box(2000, 1000, 150), (1754, 1240));
        // Portrait: short side first.
        assert_eq!(a4_pixel_box(1000, 2000, 150), (1240, 1754));
        // Square counts as landscape (w >= h).
        assert_eq!(a4_pixel_box(1000, 1000, 150), (1754, 1240));
    }

    #[test]
    fn compress_downscales_large_image() {
        // 4000x3000 at 150 dpi: A4 landscape box is 1754x1240, so the
        // image must shrink while preserving aspect ratio.
        let (w, h) = (4000u32, 3000u32);
        let rgb = solid_rgb(w, h, (200, 100, 50));
        let (jpeg, new_w, new_h) = compress_color_jpeg(&rgb, w, h, 150, 85).expect("encode");
        assert!(new_w <= 1754 && new_h <= 1240, "got {new_w}x{new_h}");
        assert!(new_w < w && new_h < h);
        // Aspect ratio preserved (within rounding).
        let ratio = new_w as f64 / new_h as f64;
        assert!((ratio - w as f64 / h as f64).abs() < 0.01, "ratio {ratio}");
        assert_eq!(&jpeg[..2], &[0xFF, 0xD8], "JPEG SOI marker");
    }

    #[test]
    fn compress_never_upscales_small_image() {
        let (w, h) = (100u32, 80u32);
        let rgb = solid_rgb(w, h, (10, 200, 30));
        let (jpeg, new_w, new_h) = compress_color_jpeg(&rgb, w, h, 150, 90).expect("encode");
        assert_eq!((new_w, new_h), (w, h));
        assert_eq!(&jpeg[..2], &[0xFF, 0xD8], "JPEG SOI marker");
    }

    #[test]
    fn compress_produces_valid_jpeg_header() {
        let rgb = solid_rgb(64, 48, (255, 128, 0));
        let (jpeg, new_w, new_h) = compress_color_jpeg(&rgb, 64, 48, 300, 75).expect("encode");
        assert_eq!((new_w, new_h), (64, 48));
        assert!(jpeg.len() > 2);
        assert_eq!(jpeg[0], 0xFF);
        assert_eq!(jpeg[1], 0xD8);
    }

    #[test]
    fn compress_gray_downscales_large_image() {
        let (w, h) = (4000u32, 3000u32);
        let gray = vec![128u8; (w * h) as usize];
        let (jpeg, new_w, new_h) = compress_gray_jpeg(&gray, w, h, 150, 85).expect("encode");
        assert!(new_w <= 1754 && new_h <= 1240);
        assert!(new_w < w && new_h < h);
        assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
    }

    #[test]
    fn compress_rejects_short_buffer() {
        assert!(compress_color_jpeg(&[0u8; 10], 10, 10, 150, 80).is_err());
        assert!(compress_color_jpeg(&[], 0, 0, 150, 80).is_err());
    }

    #[test]
    fn white_paper_with_red_and_blue_markup_is_markup() {
        let (w, h) = (200u32, 200u32);
        let mut rgb = solid_rgb(w, h, (250, 250, 250));
        // Black CAD lines + small red and blue pen strokes (~0.5% vivid area).
        for x in 10..190 {
            let off = (50 * w + x) as usize * 3;
            rgb[off..off + 3].copy_from_slice(&[20, 20, 20]);
        }
        for x in 20..80 {
            let off = (80 * w + x) as usize * 3;
            rgb[off..off + 3].copy_from_slice(&[220, 25, 25]); // red
        }
        for x in 100..160 {
            let off = (120 * w + x) as usize * 3;
            rgb[off..off + 3].copy_from_slice(&[20, 70, 215]); // blue
        }
        assert_eq!(classify_rgb(&rgb, w, h), ImageClass::Markup);
    }

    #[test]
    fn compress_markup_indexed_roundtrips_and_shrinks() {
        let (w, h) = (201u32, 100u32); // odd width tests 4-bit row padding
        let mut rgb = solid_rgb(w, h, (252, 252, 252));
        for x in 0..w {
            let off = (20 * w + x) as usize * 3;
            rgb[off..off + 3].copy_from_slice(&[215, 20, 20]); // red
            let off2 = (40 * w + x) as usize * 3;
            rgb[off2..off2 + 3].copy_from_slice(&[20, 80, 210]); // blue
            let off3 = (60 * w + x) as usize * 3;
            rgb[off3..off3 + 3].copy_from_slice(&[10, 10, 10]); // black
        }
        let (flate, nw, nh) = compress_markup_indexed(&rgb, w, h, 300).expect("markup encode");
        assert_eq!((nw, nh), (w, h));
        // Vastly smaller than raw 201*100*3 = 60,300 bytes.
        assert!(flate.len() < 1000, "expected compact flate, got {}", flate.len());
    }
}
