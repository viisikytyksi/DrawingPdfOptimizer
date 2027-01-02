//! Size estimation (`--estimate`): per-image binarize / colour deltas
//! extrapolated from a sample when there are many candidates.

use std::fs;
use std::path::Path;

use lopdf::{Document, Object};
use rayon::prelude::*;

use crate::pdf_ops::{self, ImageRef};
use crate::pipeline::Options;
use crate::{Args, OutcomeKind, PhaseTotals, binarize_pipeline, composite_smask};
use crate::{color, decode, pagesize};

/// `std::io::Write` sink that only counts bytes, so measuring `lossless_bytes`
/// allocates 0 bytes instead of materialising the whole saved PDF.
struct CountingWriter(u64);

impl std::io::Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len() as u64;
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub struct EstimateResult {
    pub input: String,
    pub bytes_before: u64,
    pub lossless_bytes: u64,
    pub color_bytes: u64,
    pub auto_bytes: u64,
    pub binarize_bytes: u64,
    pub total_images: usize,
    pub candidate_images: usize,
    pub sampled: bool,
    pub auto_binarized: usize,
    pub auto_color: usize,
    pub auto_kept: usize,
}

/// Pick the images to estimate from `candidates`.
///
/// Returns `(selected, sampled)`. When there are at most `SAMPLE_LIMIT`
/// candidates all are used; otherwise the 10 largest by raw length plus up
/// to 10 evenly spaced picks from the remainder are used.
pub fn select_sample_indices(candidates: &[ImageRef]) -> (Vec<ImageRef>, bool) {
    const SAMPLE_LIMIT: usize = 20;
    if candidates.len() <= SAMPLE_LIMIT {
        return (candidates.to_vec(), false);
    }
    let mut by_size: Vec<usize> = (0..candidates.len()).collect();
    by_size.sort_by(|&a, &b| candidates[b].raw_len.cmp(&candidates[a].raw_len));
    let mut chosen: Vec<usize> = by_size.iter().take(10).copied().collect();
    let top_set: std::collections::HashSet<usize> = chosen.iter().copied().collect();
    let remaining: Vec<usize> = (0..candidates.len()).filter(|i| !top_set.contains(i)).collect();
    if !remaining.is_empty() {
        for k in 0..10 {
            let idx = (k * remaining.len()) / 10;
            let pick = remaining[idx.min(remaining.len() - 1)];
            if !chosen.contains(&pick) {
                chosen.push(pick);
            }
        }
    }
    chosen.sort_unstable();
    (
        chosen.into_iter().map(|i| candidates[i].clone()).collect(),
        true,
    )
}

pub fn estimate_file(
    path: &Path,
    args: &Args,
    progress: &(dyn Fn(usize, usize) + Sync),
) -> Result<EstimateResult, String> {
    let bytes_before = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let mut doc = Document::load(path).map_err(|e| format!("PDFを開けません: {e}"))?;
    if !args.keep_metadata {
        pdf_ops::strip_metadata(&mut doc);
    }
    if args.page_size != pagesize::PageSizeTarget::None {
        let _ = pagesize::unify_page_sizes(&mut doc, args.page_size)?;
    }
    pdf_ops::sweep_unreferenced(&mut doc);
    doc.compress();
    let mut counting = CountingWriter(0);
    doc.save_to(&mut counting)
        .map_err(|e| format!("PDFを保存できません: {e}"))?;
    let lossless_bytes = counting.0;

    let images = pdf_ops::collect_images(&doc)?;
    let opts = Options {
        dpi: args.dpi,
        auto_contrast: args.auto_contrast,
        contrast: args.contrast,
        sharpen: args.sharpen,
        denoise: args.denoise,
        resize_filter: args.resize_filter,
        ..Default::default()
    };
    let mut candidates: Vec<ImageRef> = Vec::new();
    let mut total_images = 0usize;
    for image in images {
        total_images += 1;
        if !args.include_small
            && image.width.max(image.height) < opts.min_long_side
            && (image.width as u64 * image.height as u64) < opts.min_pixels
        {
            continue;
        }
        let (max_width, max_height) = crate::pipeline::a3_pixel_box(image.width, image.height, opts.dpi);
        if image.one_bit && image.width <= max_width && image.height <= max_height {
            continue;
        }
        candidates.push(image);
    }
    let (selected, sampled) = select_sample_indices(&candidates);

    let totals = PhaseTotals::default();
    let completed = std::sync::atomic::AtomicUsize::new(0);
    let total = selected.len();
    progress(0, total);
    let thread_pool = rayon::ThreadPoolBuilder::new()
        .num_threads(crate::hw::select_worker_count(args.jobs, selected.len()))
        .build()
        .map_err(|e| e.to_string())?;
    // Per-image estimate: (bin_delta, col_delta, auto_delta, auto_kind) where kind 0=bin,1=color,2=kept
    let results: Vec<Option<(i64, i64, i64, u8)>> = thread_pool.install(|| {
        selected
            .par_iter()
            .map(|image| {
                let res = estimate_one(image, &doc, &opts, &totals, args);
                let done = completed.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                progress(done, total);
                res
            })
            .collect()
    });
    let mut sum_bin: i64 = 0;
    let mut sum_col: i64 = 0;
    let mut sum_auto: i64 = 0;
    let mut auto_binarized = 0usize;
    let mut auto_color = 0usize;
    let mut auto_kept = 0usize;
    let mut sampled_raw: usize = 0;
    for (image, r) in selected.iter().zip(results.iter()) {
        sampled_raw += image.raw_len;
        if let Some((b, c, a, kind)) = r {
            sum_bin += *b;
            sum_col += *c;
            sum_auto += *a;
            match kind {
                0 => auto_binarized += 1,
                1 => auto_color += 1,
                _ => auto_kept += 1,
            }
        }
    }
    let total_candidate_raw: usize = candidates.iter().map(|c| c.raw_len).sum();
    let (binarize_bytes, color_bytes, auto_bytes) = if sampled {
        let scale = total_candidate_raw as f64 / sampled_raw.max(1) as f64;
        let est = |sum: i64| -> u64 {
            (lossless_bytes as i64 + (sum as f64 * scale).round() as i64).max(1024) as u64
        };
        (est(sum_bin), est(sum_col), est(sum_auto))
    } else {
        let est = |sum: i64| -> u64 { (lossless_bytes as i64 + sum).max(1024) as u64 };
        (est(sum_bin), est(sum_col), est(sum_auto))
    };
    if sampled && !selected.is_empty() {
        let factor = candidates.len() as f64 / selected.len() as f64;
        auto_binarized = (auto_binarized as f64 * factor).round() as usize;
        auto_color = (auto_color as f64 * factor).round() as usize;
        auto_kept = (auto_kept as f64 * factor).round() as usize;
    }
    Ok(EstimateResult {
        input: path.display().to_string(),
        bytes_before,
        lossless_bytes,
        color_bytes,
        auto_bytes,
        binarize_bytes,
        total_images,
        candidate_images: candidates.len(),
        sampled,
        auto_binarized,
        auto_color,
        auto_kept,
    })
}

fn estimate_one(
    image: &ImageRef,
    doc: &Document,
    opts: &Options,
    totals: &PhaseTotals,
    args: &Args,
) -> Option<(i64, i64, i64, u8)> {
    let image_stream = doc.get_object(image.id).ok()?;
    let Object::Stream(image_stream) = image_stream else {
        return None;
    };
    let mut decoded = decode::decode_with_doc(doc, &image_stream.dict, &image_stream.content).ok()?;
    // Classify and compute the colour delta from borrowed slices (no clones).
    let class = color::classify_image(decoded.rgb.as_deref(), decoded.width, decoded.height);
    let mut col_delta: i64 = 0;
    let mut col_ok = false;
    if !image.has_smask {
        if let Some(rgb) = decoded.rgb.as_deref() {
            if let Ok((jpeg, _, _)) =
                color::compress_color_jpeg(rgb, decoded.width, decoded.height, args.color_dpi, args.jpeg_quality)
            {
                if jpeg.len() * 100 < image.raw_len * 95 {
                    col_delta = jpeg.len() as i64 - image.raw_len as i64;
                    col_ok = true;
                }
            }
        } else if let Some(gray) = decoded.gray.as_deref() {
            if let Ok((jpeg, _, _)) =
                color::compress_gray_jpeg(gray, decoded.width, decoded.height, args.color_dpi, args.jpeg_quality)
            {
                if jpeg.len() * 100 < image.raw_len * 95 {
                    col_delta = jpeg.len() as i64 - image.raw_len as i64;
                    col_ok = true;
                }
            }
        }
    }
    let mut markup_delta: i64 = 0;
    let mut markup_ok = false;
    if !image.has_smask && class == color::ImageClass::Markup {
        if let Some(rgb) = decoded.rgb.as_deref() {
            if let Ok((flate, _, _)) =
                color::compress_markup_indexed(rgb, decoded.width, decoded.height, opts.dpi)
            {
                if flate.len() < image.raw_len {
                    markup_delta = flate.len() as i64 - image.raw_len as i64;
                    markup_ok = true;
                }
            }
        }
    }
    // bin_delta: need binarized g4 length. Composite SMask first (as binarize does).
    // Consume `decoded` by move (no clone).
    composite_smask(doc, &image_stream.dict, &mut decoded, totals);
    let bin_delta = match binarize_pipeline(decoded, opts, totals) {
        Ok(OutcomeKind::Binarized { g4, .. }) => g4.len() as i64 - image.raw_len as i64,
        _ => 0,
    };
    let (auto_delta, kind) = match class {
        color::ImageClass::Monochrome => (bin_delta, 0u8),
        color::ImageClass::Markup => {
            if markup_ok {
                (markup_delta, 1u8)
            } else {
                (0, 2u8)
            }
        }
        color::ImageClass::Color => {
            if col_ok {
                (col_delta, 1u8)
            } else {
                (0, 2u8)
            }
        }
    };
    Some((bin_delta, col_delta, auto_delta, kind))
}
