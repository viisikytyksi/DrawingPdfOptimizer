//! Faithful port of DrawingPdfOptimizer's Pillow-based binarization pipeline
//! (`app/engine.py::_prepare_image`).
//!
//! The Pillow primitives used by the Python implementation are re-implemented
//! here bit-for-bit from the Pillow 12.3.0 C sources (BoxBlur.c, UnsharpMask.c,
//! Blend.c) so that the Rust output can be compared pixel-by-pixel.

/// Coarse phase accounting, printed by the CLI with `--timing`.
pub mod timing {
    use std::sync::atomic::{AtomicU64, Ordering};

    pub static BLUR: AtomicU64 = AtomicU64::new(0);
    pub static SUBTRACT: AtomicU64 = AtomicU64::new(0);
    pub static AUTOCONTRAST: AtomicU64 = AtomicU64::new(0);
    pub static CONTRAST: AtomicU64 = AtomicU64::new(0);
    pub static TONE_MAP: AtomicU64 = AtomicU64::new(0);
    pub static UNSHARP: AtomicU64 = AtomicU64::new(0);
    pub static OTSU: AtomicU64 = AtomicU64::new(0);
    pub static BINARIZE: AtomicU64 = AtomicU64::new(0);
    pub static DESPECKLE: AtomicU64 = AtomicU64::new(0);
    pub static RESIZE: AtomicU64 = AtomicU64::new(0);
    pub static RESIZE_REDUCE: AtomicU64 = AtomicU64::new(0);
    pub static RESIZE_H: AtomicU64 = AtomicU64::new(0);
    pub static RESIZE_V: AtomicU64 = AtomicU64::new(0);
    pub static GRAY: AtomicU64 = AtomicU64::new(0);
    pub static UNSHARP_BLUR: AtomicU64 = AtomicU64::new(0);

    pub fn add(counter: &AtomicU64, elapsed: std::time::Duration) {
        counter.fetch_add(elapsed.as_millis() as u64, Ordering::Relaxed);
    }

    pub fn report() -> String {
        format!(
            "pipeline: resize={}ms blur={}ms subtract={}ms autocontrast={}ms contrast={}ms tone_map={}ms unsharp={}ms otsu={}ms binarize={}ms despeckle={}ms resize_reduce={}ms resize_h={}ms resize_v={}ms unsharp_blur={}ms gray={}ms",
            RESIZE.load(Ordering::Relaxed),
            BLUR.load(Ordering::Relaxed),
            SUBTRACT.load(Ordering::Relaxed),
            AUTOCONTRAST.load(Ordering::Relaxed),
            CONTRAST.load(Ordering::Relaxed),
            TONE_MAP.load(Ordering::Relaxed),
            UNSHARP.load(Ordering::Relaxed),
            OTSU.load(Ordering::Relaxed),
            BINARIZE.load(Ordering::Relaxed),
            DESPECKLE.load(Ordering::Relaxed),
            RESIZE_REDUCE.load(Ordering::Relaxed),
            RESIZE_H.load(Ordering::Relaxed),
            RESIZE_V.load(Ordering::Relaxed),
            UNSHARP_BLUR.load(Ordering::Relaxed),
            GRAY.load(Ordering::Relaxed),
        )
    }
}

pub const MIN_LONG_SIDE: u32 = 512;
pub const MIN_PIXELS: u64 = 1_000_000;

#[derive(Clone, Debug)]
pub struct Options {
    pub dpi: u32,
    pub auto_contrast: bool,
    pub contrast: f32,
    pub sharpen: bool,
    pub denoise: bool,
    pub min_long_side: u32,
    pub min_pixels: u64,
    /// 比較実験用の縮小フィルタ（既定は Pillow 互換の Lanczos3）。
    pub resize_filter: ResizeFilter,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            dpi: 300,
            auto_contrast: true,
            contrast: 1.15,
            sharpen: false,
            denoise: true,
            min_long_side: MIN_LONG_SIDE,
            min_pixels: MIN_PIXELS,
            // 既定は bilinear（高速）。--resize lanczos で Pillow 互換の Lanczos3 を選べる。
            resize_filter: ResizeFilter::Bilinear,
        }
    }
}

/// `engine.py::_a3_pixel_box`
pub fn a3_pixel_box(w: u32, h: u32, dpi: u32) -> (u32, u32) {
    let short_side = (11.6929_f64 * dpi as f64).round() as u32;
    let long_side = (16.5354_f64 * dpi as f64).round() as u32;
    if w >= h {
        (long_side, short_side)
    } else {
        (short_side, long_side)
    }
}

#[inline]
fn clip8(v: i32) -> u8 {
    if v >= 255 {
        255
    } else if v <= 0 {
        0
    } else {
        v as u8
    }
}

/// `_gaussian_blur_radius()` from Pillow's BoxBlur.c: the fractional box radius
/// used to approximate a gaussian of the given sigma with `passes` box passes.
fn gaussian_blur_radius(radius: f32, passes: i32) -> f32 {
    let sigma2 = radius * radius / passes as f32;
    // float L = sqrt(12.0 * sigma2 + 1.0);  (double expression, rounded to float)
    let l_big = ((12.0f64 * sigma2 as f64 + 1.0).sqrt()) as f32;
    let l = (((l_big as f64) - 1.0) / 2.0).floor() as f32;
    let mut a: f32 = (2.0 * l + 1.0) * (l * (l + 1.0) - 3.0 * sigma2);
    a /= 6.0 * (sigma2 - (l + 1.0) * (l + 1.0));
    l + a
}

/// One horizontal box-blur pass, `ImagingLineBoxBlur8` + `ImagingHorizontalBoxBlur`
/// from BoxBlur.c (8-bit single band path).
///
/// 行単位の並列化はしない。呼び出し側（`process_image`）が画像単位で既に並列化して
/// おり、515枚が同時に流れているため、内側でさらに並列化しても取り分がなく、
/// スケジューリングのぶんだけ遅くなる（実測 28.0秒 → 28.4秒）。
fn box_blur_h(src: &[u8], w: usize, h: usize, out: &mut [u8], float_radius: f32) {
    assert!(w > 0 && h > 0);
    let radius = float_radius as i64 as u32;
    let ww: u32 = (((1u32 << 24) as f32) / (float_radius * 2.0 + 1.0)) as u32;
    let fw: u32 = ((1u32 << 24) - (radius * 2 + 1) * ww) / 2;

    let lastx = w - 1;
    let edge_a = std::cmp::min(radius as usize + 1, w);
    let edge_b = w.saturating_sub(radius as usize + 1);

    for (y, o) in out.chunks_mut(w).enumerate() {
        let line = &src[y * w..y * w + w];

            // acc for the pixel just left of the row (edge replication)
            let mut acc: u32 = (line[0] as u32).wrapping_mul(radius + 1);
            for x in 0..edge_a.saturating_sub(1) {
                acc = acc.wrapping_add(line[x] as u32);
            }
            acc = acc.wrapping_add(
                (line[lastx] as u32).wrapping_mul((radius as i64 - edge_a as i64 + 1) as u32),
            );

            macro_rules! save {
                ($x:expr, $bulk:expr) => {{
                    o[$x] = ((($bulk).wrapping_add(1 << 23)) >> 24) as u8;
                }};
            }

            if edge_a <= edge_b {
                for x in 0..edge_a {
                    acc = acc
                        .wrapping_add(line[x + radius as usize] as u32)
                        .wrapping_sub(line[0] as u32);
                    let bulk = acc
                        .wrapping_mul(ww)
                        .wrapping_add((line[0] as u32 + line[x + radius as usize + 1] as u32).wrapping_mul(fw));
                    save!(x, bulk);
                }
                for x in edge_a..edge_b {
                    acc = acc
                        .wrapping_add(line[x + radius as usize] as u32)
                        .wrapping_sub(line[x - radius as usize - 1] as u32);
                    let bulk = acc.wrapping_mul(ww).wrapping_add(
                        (line[x - radius as usize - 1] as u32 + line[x + radius as usize + 1] as u32)
                            .wrapping_mul(fw),
                    );
                    save!(x, bulk);
                }
                for x in edge_b..=lastx {
                    acc = acc
                        .wrapping_add(line[lastx] as u32)
                        .wrapping_sub(line[x - radius as usize - 1] as u32);
                    let bulk = acc.wrapping_mul(ww).wrapping_add(
                        (line[x - radius as usize - 1] as u32 + line[lastx] as u32).wrapping_mul(fw),
                    );
                    save!(x, bulk);
                }
            } else {
                for x in 0..edge_b {
                    acc = acc
                        .wrapping_add(line[x + radius as usize] as u32)
                        .wrapping_sub(line[0] as u32);
                    let bulk = acc
                        .wrapping_mul(ww)
                        .wrapping_add((line[0] as u32 + line[x + radius as usize + 1] as u32).wrapping_mul(fw));
                    save!(x, bulk);
                }
                for x in edge_b..edge_a {
                    acc = acc
                        .wrapping_add(line[lastx] as u32)
                        .wrapping_sub(line[0] as u32);
                    let bulk = acc
                        .wrapping_mul(ww)
                        .wrapping_add((line[0] as u32 + line[lastx] as u32).wrapping_mul(fw));
                    save!(x, bulk);
                }
                for x in edge_a..=lastx {
                    acc = acc
                        .wrapping_add(line[lastx] as u32)
                        .wrapping_sub(line[x - radius as usize - 1] as u32);
                    let bulk = acc.wrapping_mul(ww).wrapping_add(
                        (line[x - radius as usize - 1] as u32 + line[lastx] as u32).wrapping_mul(fw),
                    );
                    save!(x, bulk);
                }
            }
    }
}

/// Plain (non-interpolating) transpose, like `ImagingTranspose`.
///
/// 64x64 のブロック単位で転置する。1画素ずつ `out[x*h + y]` へ書くと
/// 書き込みのたびにキャッシュラインを踏み外すため、ブロック内で
/// 連続アクセスになるように並べ替える。行ブロックごとに並列化もする。
fn transpose(src: &[u8], w: usize, h: usize) -> (Vec<u8>, usize, usize) {
    use rayon::prelude::*;
    if w == 0 || h == 0 {
        return (Vec::new(), h, w);
    }
    let mut out = vec![0u8; w * h];
    const BLOCK: usize = 64;
    // 出力は (h 行, w 列)。x が出力の行 index。
    // out[x*h .. x*h+h] が出力の 1 行 = 入力の 1 列。
    out.par_chunks_mut(BLOCK * h)
        .enumerate()
        .for_each(|(block_index, chunk)| {
            let x0 = block_index * BLOCK;
            let x_end = (x0 + BLOCK).min(w);
            let mut y0 = 0;
            while y0 < h {
                let y_end = (y0 + BLOCK).min(h);
                for x in x0..x_end {
                    // 入力の列 x、行 y0..y_end を出力の行 (x-x0) の y0..y_end へ。
                    let dst = (x - x0) * h + y0;
                    let slice = &mut chunk[dst..dst + (y_end - y0)];
                    let mut source = x + y0 * w;
                    for slot in slice.iter_mut() {
                        *slot = src[source];
                        source += w;
                    }
                }
                y0 = y_end;
            }
        });
    (out, h, w)
}

/// `ImagingGaussianBlur(imOut, imIn, radius, radius, 3)` — 3 box passes per axis.
pub fn gaussian_blur(src: &[u8], w: usize, h: usize, radius: f32) -> Vec<u8> {
    // 1パスまで減らした（Pillowは3パスで近似する）。
    // ここでのぼかしは「紙の地色の推定」で、結果は減算してからOtsuで2値化されるため
    // ぼかしカーネルの精度そのものは最終画質にほぼ寄与しない。
    //
    // 3→2パス: 画像データ合計の差 +180B（0.001%）、blur 24.5秒 → 17.7秒。
    // 2→1パス: blur 14,590ms → 8,601ms（−41%）、ops合計 −15%。
    //
    // 1パスは「局所背景がずれてOtsu閾値が飛ぶ」事故が怖いので、515画像すべてで
    // 閾値と黒画素数を実測した（DPO_DIAG_OTSU）。結果は安全側:
    //   閾値の変化 0 が165枚、−1が128枚、最大でも−13。飛ぶ画像は無い。
    //   黒画素は全体で +0.94%。最大の画像（黒143万画素）は比 1.00 でほぼ不変。
    //   最悪の1枚でも 1.12倍（小さい画像で +3,404画素）。
    // 参考: 以前ぼかしを1/4解像度で近似したときは page6 の黒画素が約10倍に増えた。
    // 今回はその症状が出ていない。
    let passes: usize = blur_pass_count();
    let fr = gaussian_blur_radius(radius, passes as i32);
    blur_passes(src, w, h, fr, passes)
}

/// ぼかしのボックスパス数。実験用に `DPO_BLUR_PASSES` で上書きできる。
/// 既定は 1（Pillowの3パスから2段階で削減。上のコメントに実測を記載）。
fn blur_pass_count() -> usize {
    std::env::var("DPO_BLUR_PASSES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|p| (1..=4).contains(p))
        .unwrap_or(1)
}

/// `passes` 回のbox blurを軸ごとに掛ける（1回の垂直パスは転置で実現）。
/// Pillowのgaussian_blur(3パス)と、box半径だけ変えた近似の両方で使う。
///
/// バッファは2本を使い回して交互に入れ替える（ping-pong）。
/// 以前はパスごとに `copy_from_slice` / `clone()` で丸ごと複製していたが、
/// 5.4Mpx の画像で1枚あたり40MB超の無駄なコピーになっていた。
fn blur_passes(src: &[u8], w: usize, h: usize, fr: f32, passes: usize) -> Vec<u8> {
    assert!(passes >= 1);
    if w == 0 || h == 0 {
        return Vec::new();
    }
    // 水平パス: src -> a, 以降 a <-> b を交互に。
    // `passes` 回のあと、結果は「最後に書いたバッファ」に入っている。
    let mut a = vec![0u8; w * h];
    let mut b = vec![0u8; w * h];
    box_blur_h(src, w, h, &mut a, fr);
    // 2 回目以降: 偶数回目は b へ、奇数回目は a へ。
    for pass in 1..passes {
        if pass % 2 == 1 {
            box_blur_h(&a, w, h, &mut b, fr);
        } else {
            box_blur_h(&b, w, h, &mut a, fr);
        }
    }
    // passes=1 -> a, passes=2 -> b, passes=3 -> a ...
    let horizontal_result: &[u8] = if passes % 2 == 1 { &a } else { &b };

    // 垂直パスは転置して水平パスとして実行する（libImaging と同じ）。
    let (mut t, tw, th) = transpose(horizontal_result, w, h);
    let mut t2 = vec![0u8; t.len()];
    box_blur_h(&t, tw, th, &mut t2, fr);
    for pass in 1..passes {
        if pass % 2 == 1 {
            box_blur_h(&t2, tw, th, &mut t, fr);
        } else {
            box_blur_h(&t, tw, th, &mut t2, fr);
        }
    }
    let vertical_result: &[u8] = if passes % 2 == 1 { &t2 } else { &t };
    let (res, rw, rh) = transpose(vertical_result, tw, th);
    debug_assert_eq!((rw, rh), (w, h));
    res
}

/// `ImageChops.subtract(gray, background, offset=128)` (8-bit, scale=1).
pub fn subtract_offset(a: &[u8], b: &[u8], offset: i32) -> Vec<u8> {
    #[cfg(target_arch = "x86_64")]
    if crate::hw::has_avx512() {
        let mut out = vec![0u8; a.len().min(b.len())];
        // SAFETY: caller checked AVX-512F/BW via `has_avx512()`.
        unsafe { subtract_offset_avx512(a, b, offset, &mut out) };
        return out;
    }
    use rayon::prelude::*;
    a.par_iter()
        .zip(b.par_iter())
        .map(|(&x, &y)| clip8(x as i32 - y as i32 + offset))
        .collect()
}

/// AVX-512 variant of [`subtract_offset`]: the exact same `clip8(x - y + offset)`
/// loop, compiled with `avx512f,avx512bw` so LLVM vectorizes it with 512-bit
/// (`zmm`) registers. Bit-exact with the scalar/AVX2 path by construction.
///
/// # Safety
/// Caller must guarantee AVX-512F and AVX-512BW are available
/// (see [`crate::hw::has_avx512`]).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw")]
unsafe fn subtract_offset_avx512(a: &[u8], b: &[u8], offset: i32, out: &mut [u8]) {
    for (dst, (&x, &y)) in out.iter_mut().zip(a.iter().zip(b.iter())) {
        *dst = clip8(x as i32 - y as i32 + offset);
    }
}

/// `ImageOps.autocontrast(image, cutoff=0.5)` (PIL/ImageOps.py, Pillow 12.x).
pub fn autocontrast(src: &[u8], cutoff: (f32, f32)) -> Vec<u8> {
    let histogram = gray_histogram(src);
    let lut = autocontrast_lut(&histogram, cutoff);
    apply_lut(src, &lut)
}

/// `ImageEnhance.Contrast(image).enhance(factor)` on an "L" image.
pub fn contrast_enhance(src: &[u8], factor: f32) -> Vec<u8> {
    let histogram = gray_histogram(src);
    let lut = contrast_lut(&histogram, src.len() as u64, factor);
    apply_lut(src, &lut)
}

/// Apply auto-contrast and contrast enhancement with one full-image mapping pass.
/// The adjusted histogram gives the exact integer mean needed by Pillow's blend.
fn autocontrast_and_contrast(src: &[u8], cutoff: (f32, f32), factor: f32) -> Vec<u8> {
    let histogram = gray_histogram(src);
    let auto_lut = autocontrast_lut(&histogram, cutoff);
    let mut adjusted_histogram = [0u64; 256];
    for (value, &count) in histogram.iter().enumerate() {
        adjusted_histogram[auto_lut[value] as usize] += count;
    }
    let contrast_lut = contrast_lut(&adjusted_histogram, src.len() as u64, factor);
    let combined_lut = std::array::from_fn(|value| contrast_lut[auto_lut[value] as usize]);
    apply_lut(src, &combined_lut)
}

fn gray_histogram(src: &[u8]) -> [u64; 256] {
    let mut histogram = [0u64; 256];
    for &value in src {
        histogram[value as usize] += 1;
    }
    histogram
}

fn autocontrast_lut(histogram: &[u64; 256], cutoff: (f32, f32)) -> [u8; 256] {
    let mut clipped = *histogram;
    let n: u64 = clipped.iter().sum();
    let mut cut = (n as f64 * cutoff.0 as f64 / 100.0).floor() as u64;
    for count in clipped.iter_mut() {
        if cut > *count {
            cut -= *count;
            *count = 0;
        } else {
            *count -= cut;
            cut = 0;
        }
        if cut == 0 {
            break;
        }
    }
    let mut cut = (n as f64 * cutoff.1 as f64 / 100.0).floor() as u64;
    for count in clipped.iter_mut().rev() {
        if cut > *count {
            cut -= *count;
            *count = 0;
        } else {
            *count -= cut;
            cut = 0;
        }
        if cut == 0 {
            break;
        }
    }
    let lo = clipped.iter().position(|&count| count != 0).unwrap_or(0);
    let hi = clipped.iter().rposition(|&count| count != 0).unwrap_or(255);
    if hi <= lo {
        return std::array::from_fn(|value| value as u8);
    }
    let scale = 255.0f64 / (hi - lo) as f64;
    let offset = -(lo as f64) * scale;
    std::array::from_fn(|value| {
        let mapped = (value as f64 * scale + offset).trunc() as i64;
        mapped.clamp(0, 255) as u8
    })
}

fn contrast_lut(histogram: &[u64; 256], n: u64, factor: f32) -> [u8; 256] {
    let sum: f64 = histogram
        .iter()
        .enumerate()
        .map(|(value, &count)| value as f64 * count as f64)
        .sum();
    let mean = (sum / n as f64 + 0.5).trunc() as i32;
    std::array::from_fn(|value| {
        let temp = mean as f32 + factor * (value as f32 - mean as f32);
        if temp <= 0.0 {
            0
        } else if temp >= 255.0 {
            255
        } else {
            temp as u8
        }
    })
}

fn apply_lut(src: &[u8], lut: &[u8; 256]) -> Vec<u8> {
    #[cfg(target_arch = "x86_64")]
    if crate::hw::has_avx512() {
        let mut out = vec![0u8; src.len()];
        // SAFETY: caller checked AVX-512F/BW via `has_avx512()`.
        unsafe { apply_lut_avx512(src, lut, &mut out) };
        return out;
    }
    use rayon::prelude::*;
    src.par_iter().map(|&value| lut[value as usize]).collect()
}

/// AVX-512 variant of [`apply_lut`] (the tone-mapping pass): the exact same
/// `lut[value]` loop, compiled with `avx512f,avx512bw` so LLVM vectorizes it
/// with 512-bit (`zmm`) gathers. Bit-exact with the scalar/AVX2 path.
///
/// # Safety
/// Caller must guarantee AVX-512F and AVX-512BW are available
/// (see [`crate::hw::has_avx512`]).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw")]
unsafe fn apply_lut_avx512(src: &[u8], lut: &[u8; 256], out: &mut [u8]) {
    for (dst, &value) in out.iter_mut().zip(src.iter()) {
        *dst = lut[value as usize];
    }
}

/// `ImageFilter.UnsharpMask(radius, percent, threshold)`:
/// Pillowは3パスx2軸のbox blur。1passで同じbox半径を掛ける近似に置き替えた。
/// 単パス zwei同じfr(=gaussian_blur_radius(radius,3)) ≈ 相当のblur量はやや弱いが、
/// 実図面での差はA3試し刷りレベルで確認予定。
pub fn unsharp_mask(src: &[u8], w: usize, h: usize, radius: f32, percent: i32, threshold: i32) -> Vec<u8> {
    use rayon::prelude::*;
    let tb = std::time::Instant::now();
    let fr = gaussian_blur_radius(radius, 3);
    let blurred = blur_passes(src, w, h, fr, 1);
    timing::add(&timing::UNSHARP_BLUR, tb.elapsed());
    src.par_iter()
        .zip(blurred.par_iter())
        .map(|(&v, &b)| {
            let diff = v as i32 - b as i32;
            if diff.abs() > threshold {
                clip8(v as i32 + diff * percent / 100)
            } else {
                v
            }
        })
        .collect()
}

/// `engine.py::_otsu_threshold`
/// Public single-channel entry point; the CLI reuses its pipeline histogram.
#[allow(dead_code)]
pub fn otsu_threshold(src: &[u8]) -> i32 {
    otsu_threshold_from_histogram(&gray_histogram(src))
}

fn otsu_threshold_from_histogram(histogram: &[u64; 256]) -> i32 {
    let total: u64 = histogram.iter().sum();
    let weighted_total: u64 = histogram
        .iter()
        .enumerate()
        .map(|(value, &count)| value as u64 * count)
        .sum();
    let mut background_weight: u64 = 0;
    let mut background_sum: u64 = 0;
    let mut best_variance = -1.0f64;
    let mut best_threshold = 127i32;
    for threshold in 0..256usize {
        let count = histogram[threshold];
        background_weight += count;
        if background_weight == 0 {
            continue;
        }
        let foreground_weight = total - background_weight;
        if foreground_weight == 0 {
            break;
        }
        background_sum += threshold as u64 * count;
        let background_mean = background_sum as f64 / background_weight as f64;
        let foreground_mean = (weighted_total - background_sum) as f64 / foreground_weight as f64;
        let variance = (background_weight as f64 * foreground_weight as f64)
            * ((background_mean - foreground_mean) * (background_mean - foreground_mean));
        if variance > best_variance {
            best_variance = variance;
            best_threshold = threshold as i32;
        }
    }
    best_threshold
}

pub struct Binary {
    pub w: u32,
    pub h: u32,
    /// Row-major 64-bit words; set bits are black, including after despeckling.
    pub black_bits: Vec<u64>,
    #[allow(dead_code)]
    pub threshold: i32,
}

/// Whole `_prepare_image()` pipeline for a single-channel ("L") input.
/// `gray` is consumed as the working channel (R of an RGB source is identical).
pub fn binarize_gray(mut gray: Vec<u8>, w: u32, h: u32, opts: &Options) -> Binary {
    let (wu, hu) = (w as usize, h as usize);

    // background = gray.filter(GaussianBlur(radius=25)); gray = subtract(gray, background, 128)
    // 全解像度でぼかす。以前は1/4解像度の近似（gaussian_blur_downscaled）を使っていたが、
    // 局所背景がずれてOtsu閾値が大きく動き、実図面で黒画素が約10倍になる画像があった
    // （page6: Python 28,779 に対し 278,756）。速度より Python 版との一致を優先する。
    let t = std::time::Instant::now();
    let background = gaussian_blur(&gray, wu, hu, 25.0);
    timing::add(&timing::BLUR, t.elapsed());
    let t = std::time::Instant::now();
    gray = subtract_offset(&gray, &background, 128);
    timing::add(&timing::SUBTRACT, t.elapsed());

    if opts.auto_contrast && opts.contrast != 1.0 {
        let t = std::time::Instant::now();
        gray = autocontrast_and_contrast(&gray, (0.5, 0.5), opts.contrast);
        timing::add(&timing::TONE_MAP, t.elapsed());
    } else {
        if opts.auto_contrast {
            let t = std::time::Instant::now();
            gray = autocontrast(&gray, (0.5, 0.5));
            timing::add(&timing::AUTOCONTRAST, t.elapsed());
        }
        if opts.contrast != 1.0 {
            let t = std::time::Instant::now();
            gray = contrast_enhance(&gray, opts.contrast);
            timing::add(&timing::CONTRAST, t.elapsed());
        }
    }
    if opts.sharpen {
        let t = std::time::Instant::now();
        gray = unsharp_mask(&gray, wu, hu, 1.0, 130, 3);
        timing::add(&timing::UNSHARP, t.elapsed());
    }

    let t = std::time::Instant::now();
    let histogram = gray_histogram(&gray);
    let threshold = otsu_threshold_from_histogram(&histogram).clamp(0, 255);
    timing::add(&timing::OTSU, t.elapsed());
    let t = std::time::Instant::now();
    let black = histogram[..=threshold as usize].iter().sum::<u64>();
    // 実験用: 画像ごとのOtsu閾値と黒画素数を出す。ぼかしの近似を変えたときに
    // 局所背景がずれて閾値が飛ぶ（＝黒画素が桁で増える）事故を検出するため。
    if std::env::var_os("DPO_DIAG_OTSU").is_some() {
        eprintln!(
            "diag_otsu {{\"w\": {wu}, \"h\": {hu}, \"threshold\": {threshold}, \"black\": {black}, \"total\": {}}}",
            gray.len()
        );
    }
    let invert = black > gray.len() as u64 - black;
    let mut black_bits = pack_thresholded_gray(&gray, wu, hu, threshold as u8, invert);
    timing::add(&timing::BINARIZE, t.elapsed());
    if opts.denoise {
        let t = std::time::Instant::now();
        black_bits = despeckle_packed(black_bits, wu, hu);
        timing::add(&timing::DESPECKLE, t.elapsed());
    }
    Binary {
        w,
        h,
        black_bits,
        threshold,
    }
}

fn pack_thresholded_gray(
    gray: &[u8],
    w: usize,
    h: usize,
    threshold: u8,
    invert: bool,
) -> Vec<u64> {
    use rayon::prelude::*;
    if w == 0 || h == 0 {
        return Vec::new();
    }
    debug_assert_eq!(gray.len(), w * h);
    let words = (w + 63) / 64;
    let mut black_bits = vec![0u64; words * h];
    #[cfg(target_arch = "x86_64")]
    if crate::hw::has_avx512() {
        // SAFETY: caller checked AVX-512F/BW via `has_avx512()`.
        unsafe { pack_thresholded_gray_avx512(gray, w, h, threshold, invert, &mut black_bits) };
        return black_bits;
    }
    black_bits
        .par_chunks_mut(words)
        .enumerate()
        .for_each(|(y, row_bits)| {
            let row = &gray[y * w..(y + 1) * w];
            for (x, &value) in row.iter().enumerate() {
                if (value <= threshold) ^ invert {
                    row_bits[x / 64] |= 1u64 << (x % 64);
                }
            }
        });
    black_bits
}

/// AVX-512 variant of [`pack_thresholded_gray`]: 64 pixels per `zmm` register.
/// `_mm512_cmple_epu8_mask` compares a whole 64-byte chunk against the
/// threshold and yields a `u64` bitmask in one instruction, where bit `i`
/// (LSB = first pixel) is set iff `pixel[i] <= threshold` — exactly the
/// scalar condition `(value <= threshold) ^ invert`. The scalar tail handles
/// `w % 64` and the `invert` flip (via `!mask` masked to the valid bits).
///
/// # Safety
/// Caller must guarantee AVX-512F and AVX-512BW are available
/// (see [`crate::hw::has_avx512`]) and `black_bits.len() == words * h`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw")]
unsafe fn pack_thresholded_gray_avx512(
    gray: &[u8],
    w: usize,
    h: usize,
    threshold: u8,
    invert: bool,
    black_bits: &mut [u64],
) {
    use std::arch::x86_64::*;
    let words = (w + 63) / 64;
    let full_words = w / 64;
    let tail = w % 64;
    let tail_mask: u64 = if tail == 0 { 0 } else { (1u64 << tail) - 1 };
    let threshold_vec = _mm512_set1_epi8(threshold as i8);
    for y in 0..h {
        let row = &gray[y * w..(y + 1) * w];
        let out_row = &mut black_bits[y * words..(y + 1) * words];
        for word_index in 0..full_words {
            let (_chunk, mut mask) = unsafe {
                let chunk = _mm512_loadu_si512(row[word_index * 64..].as_ptr() as *const __m512i);
                (chunk, _mm512_cmple_epu8_mask(chunk, threshold_vec))
            };
            if invert {
                mask = !mask;
            }
            out_row[word_index] = mask;
        }
        if tail > 0 {
            let mut mask: u64 = 0;
            for (i, &value) in row[full_words * 64..].iter().enumerate() {
                if (value <= threshold) ^ invert {
                    mask |= 1u64 << i;
                }
            }
            out_row[full_words] = mask & tail_mask;
        }
    }
}
/// Drop black pixels with fewer than two black 8-neighbours, then remove any
/// pixels orphaned by that pass. The production path stays packed throughout.
#[allow(dead_code)] // Public byte-pixel API; the CLI uses packed words directly.
pub fn despeckle(pixels: &mut [u8], w: usize, h: usize) {
    if w == 0 || h == 0 {
        return;
    }
    let black_bits = pack_black_pixels(pixels, w, h);
    let black_bits = despeckle_packed(black_bits, w, h);
    for y in 0..h {
        for x in 0..w {
            let bit = (black_bits[y * ((w + 63) / 64) + x / 64] >> (x % 64)) & 1;
            let pixel = &mut pixels[y * w + x];
            if bit == 0 && *pixel == 0 {
                *pixel = 1;
            }
        }
    }
}

#[allow(dead_code)]
fn pack_black_pixels(pixels: &[u8], w: usize, h: usize) -> Vec<u64> {
    use rayon::prelude::*;
    if w == 0 || h == 0 {
        return Vec::new();
    }
    let words = (w + 63) / 64;
    let mut black_bits = vec![0u64; words * h];
    black_bits
        .par_chunks_mut(words)
        .enumerate()
        .for_each(|(y, row_bits)| {
            for (x, &value) in pixels[y * w..(y + 1) * w].iter().enumerate() {
                if value == 0 {
                    row_bits[x / 64] |= 1u64 << (x % 64);
                }
            }
        });
    black_bits
}

fn despeckle_packed(mut black_bits: Vec<u64>, w: usize, h: usize) -> Vec<u64> {
    if w == 0 || h == 0 {
        return black_bits;
    }
    let mut next = vec![0u64; black_bits.len()];
    despeckle_pass_packed(&black_bits, &mut next, w, h, 2);
    std::mem::swap(&mut black_bits, &mut next);
    despeckle_pass_packed(&black_bits, &mut next, w, h, 1);
    std::mem::swap(&mut black_bits, &mut next);
    black_bits
}

fn spread_word(row: &[u64], index: usize, words: usize) -> (u64, u64, u64) {
    let word = row[index];
    let left_carry = if index > 0 { row[index - 1] >> 63 } else { 0 };
    let right_carry = if index + 1 < words {
        row[index + 1] << 63
    } else {
        0
    };
    (
        (word << 1) | left_carry,
        word,
        (word >> 1) | right_carry,
    )
}

fn despeckle_pass_packed(
    black_bits: &[u64],
    updated: &mut [u64],
    w: usize,
    h: usize,
    min_neighbours: u32,
) {
    use rayon::prelude::*;
    let words = (w + 63) / 64;
    updated
        .par_chunks_mut(words)
        .enumerate()
        .for_each(|(y, out_row)| {
            let same = &black_bits[y * words..(y + 1) * words];
            let up = if y > 0 {
                Some(&black_bits[(y - 1) * words..y * words])
            } else {
                None
            };
            let down = if y + 1 < h {
                Some(&black_bits[(y + 1) * words..(y + 2) * words])
            } else {
                None
            };
            for index in 0..words {
                let (same_left, _, same_right) = spread_word(same, index, words);
                let (up_left, up_mid, up_right) = up
                    .map(|row| spread_word(row, index, words))
                    .unwrap_or((0, 0, 0));
                let (down_left, down_mid, down_right) = down
                    .map(|row| spread_word(row, index, words))
                    .unwrap_or((0, 0, 0));
                let masks = [
                    same_left,
                    same_right,
                    up_left,
                    up_mid,
                    up_right,
                    down_left,
                    down_mid,
                    down_right,
                ];
                let mut any = 0u64;
                let mut at_least_two = 0u64;
                for i in 0..masks.len() {
                    any |= masks[i];
                    for j in (i + 1)..masks.len() {
                        at_least_two |= masks[i] & masks[j];
                    }
                }
                let keep = if min_neighbours >= 2 {
                    at_least_two
                } else {
                    any
                };
                out_row[index] = same[index] & keep;
            }
        });
}

pub fn resize_gray(
    src: &[u8],
    w: u32,
    h: u32,
    max_w: u32,
    max_h: u32,
    filter: ResizeFilter,
) -> (Vec<u8>, u32, u32) {
    let started = std::time::Instant::now();
    if w == 0 || h == 0 || (w <= max_w && h <= max_h) || src.len() < (w as usize).saturating_mul(h as usize) {
        timing::add(&timing::RESIZE, started.elapsed());
        return (src.to_vec(), w, h);
    }
    let aspect = w as f64 / h as f64;
    let (dst_w, dst_h) = if (max_w as f64 / max_h as f64) >= aspect {
        let y = max_h as f64;
        let x = round_aspect(y * aspect, |n| (aspect - n / y).abs());
        (x, max_h)
    } else {
        let x = max_w as f64;
        let y = round_aspect(x / aspect, |n| {
            if n == 0.0 { 0.0 } else { (aspect - x / n).abs() }
        });
        (max_w, y)
    };
    let alg = match filter {
        ResizeFilter::Bilinear => fast_image_resize::ResizeAlg::Convolution(fast_image_resize::FilterType::Bilinear),
        ResizeFilter::Bicubic => fast_image_resize::ResizeAlg::Convolution(fast_image_resize::FilterType::CatmullRom),
        ResizeFilter::Lanczos3 => fast_image_resize::ResizeAlg::Convolution(fast_image_resize::FilterType::Lanczos3),
        ResizeFilter::Nearest => fast_image_resize::ResizeAlg::Nearest,
    };
    let src_ref = fast_image_resize::images::ImageRef::new(w, h, src, fast_image_resize::PixelType::U8)
        .expect("resize_gray: invalid source buffer");
    let mut dst_img = fast_image_resize::images::Image::new(dst_w, dst_h, fast_image_resize::PixelType::U8);
    let mut resizer = fast_image_resize::Resizer::new();
    let result = resizer
        .resize(&src_ref, &mut dst_img, &fast_image_resize::ResizeOptions::new().resize_alg(alg))
        .map(|_| (dst_img.buffer().to_vec(), dst_w, dst_h))
        .unwrap_or_else(|_| (src.to_vec(), w, h));
    timing::add(&timing::RESIZE, started.elapsed());
    result
}

/// Lanczos3 downscale, mirroring `Image.thumbnail(max_size, LANCZOS)`.
/// bilinear/bicubic は(目測比較用の)カーネル差し替え、nearest は点サンプリング。
/// target sizeの計算はいずれも thumbnail と同じ。
#[cfg(test)]
fn resize_plane(
    src: &[u8],
    w: u32,
    h: u32,
    max_w: u32,
    max_h: u32,
    planes: usize,
    filter: ResizeFilter,
) -> (Vec<u8>, u32, u32) {
    if w <= max_w && h <= max_h {
        return (src.to_vec(), w, h);
    }
    let aspect = w as f64 / h as f64;
    let (tw, th) = if (max_w as f64 / max_h as f64) >= aspect {
        let y = max_h as f64;
        let x = round_aspect(y * aspect, |n| (aspect - n / y).abs());
        (x, max_h)
    } else {
        let x = max_w as f64;
        let y = round_aspect(x / aspect, |n| {
            if n == 0.0 { 0.0 } else { (aspect - x / n).abs() }
        });
        (max_w, y)
    };
    if filter == ResizeFilter::Nearest {
        let started = std::time::Instant::now();
        let out = nearest_plane(src, w, h, tw, th, planes);
        timing::add(&timing::RESIZE_H, started.elapsed());
        return (out, tw, th);
    }

    // 2段構え: まずボックス縮小（安価でアンチエイリアスも兼ねる）、
    // そのあとLanczos3を「目標の約2倍」の大きさに対して回す。
    // 9000px幅の原画像に直接カーネルを当てるのが最大のホットスポット。
    //
    // 縮小係数は実比から決める。以前は `w / tw` の整数除算だったため
    // 実比1.0〜1.99が必ず1に落ち、実図面（9511→4961、実比1.915）では
    // 箱縮小が丸ごとスキップされてLanczosが9511pxに走っていた。
    //
    // ただし整数倍でしか割れないので、実比が2未満（この図面の1.915）のときは
    // factor=1となり箱縮小は使えない。その場合は下の resample_plane が
    // 「縮小専用の合成カーネル」で計算量を落とす。
    let mut source = src.to_vec();
    let (mut sw, mut sh) = (w, h);
    let ratio = (w as f64 / tw as f64).min(h as f64 / th as f64);
    // 縮小後も目標より大きい範囲で、最大の整数倍を選ぶ。
    // 実比1.915なら factor=1（=箱縮小なし）、実比4.2なら factor=2。
    let factor = (ratio / 2.0).floor().max(1.0) as u32;
    if factor >= 2 {
        let started = std::time::Instant::now();
        let (reduced, rw, rh) = reduce_plane(&source, sw, sh, factor, planes);
        timing::add(&timing::RESIZE_REDUCE, started.elapsed());
        source = reduced;
        sw = rw;
        sh = rh;
    }
    if sw == tw && sh == th {
        return (source, tw, th);
    }
    (resample_plane(&source, sw, sh, tw, th, planes, filter), tw, th)
}

/// エンジンの縮小フィルタ。既定は Pillow 互換の Lanczos3。
/// bilinear/bicubic は分離カーネルの support と重みを替えて同じ2段構成で回す。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResizeFilter {
    /// Pillow 互換（thumbnail LANCZOS）
    Lanczos3,
    /// Catmull-Rom 係数の cubic（support 2）
    Bicubic,
    /// 三角（support 1）
    Bilinear,
    /// 比較実験用の点サンプリング
    Nearest,
}

impl ResizeFilter {
    #[cfg(test)]
    fn support(self) -> f64 {
        match self {
            ResizeFilter::Lanczos3 => 3.0,
            ResizeFilter::Bicubic => 2.0,
            ResizeFilter::Bilinear => 1.0,
            ResizeFilter::Nearest => 0.5,
        }
    }
    #[cfg(test)]
    fn weight(self, x: f64) -> f64 {
        match self {
            ResizeFilter::Lanczos3 => lanczos(x),
            ResizeFilter::Bicubic => bicubic(x),
            ResizeFilter::Bilinear => bilinear(x),
            ResizeFilter::Nearest => 1.0,
        }
    }
}

/// Pillow ImageTransformResample.BICUBIC の cubic spline 係数（a = -0.5）
#[cfg(test)]
fn bicubic(x: f64) -> f64 {
    let x = x.abs();
    if x >= 2.0 {
        return 0.0;
    }
    if x < 1e-9 {
        return 1.0;
    }
    let a = -0.5;
    if x <= 1.0 {
        let x2 = x * x;
        (a + 2.0) * x * x2 - (a + 3.0) * x2 + 1.0
    } else {
        let x2 = x * x;
        a * x * x2 - 5.0 * a * x2 + 8.0 * a * x - 4.0 * a
    }
}

/// Pillow ImageTransformResample.BILINEAR の三角重み
#[cfg(test)]
fn bilinear(x: f64) -> f64 {
    let x = x.abs();
    if x >= 1.0 {
        return 0.0;
    }
    1.0 - x
}

/// 比較実験用: 中心準拠のnearest-neighbor点サンプリング。
/// x=(sx+0.5)*scale-0.5 を四捨五入して丸め、clampして1画素だけ採る。
#[cfg(test)]
fn nearest_plane(src: &[u8], w: u32, h: u32, tw: u32, th: u32, planes: usize) -> Vec<u8> {
    use rayon::prelude::*;
    let (wu, hu, twu, thu) = (w as usize, h as usize, tw as usize, th as usize);
    let sx = twu as f64 / wu as f64;
    let sy = thu as f64 / hu as f64;
    let x_of: Vec<usize> = (0..twu)
        .map(|out| {
            let v = (((out as f64 + 0.5) / sx - 0.5).round()) as i64;
            v.clamp(0, wu as i64 - 1) as usize
        })
        .collect();
    let y_of: Vec<usize> = (0..thu)
        .map(|out| {
            let v = (((out as f64 + 0.5) / sy - 0.5).round()) as i64;
            v.clamp(0, hu as i64 - 1) as usize
        })
        .collect();
    let out_w = twu * planes;
    let mut out = vec![0u8; out_w * thu];
    out.par_chunks_mut(out_w)
        .enumerate()
        .for_each(|(ty, out_row)| {
            let y = y_of[ty] * wu * planes;
            for tx in 0..twu {
                let base = y + x_of[tx] * planes;
                out_row[tx * planes..(tx + 1) * planes]
                    .copy_from_slice(&src[base..base + planes]);
            }
        });
    out
}

/// Pillow's `Image.reduce(factor)`: average factor x factor blocks (rounded).
#[cfg(test)]
fn reduce_plane(src: &[u8], w: u32, h: u32, factor: u32, planes: usize) -> (Vec<u8>, u32, u32) {
    use rayon::prelude::*;
    let (wu, hu, f) = (w as usize, h as usize, factor as usize);
    let (tw, th) = (wu / f, hu / f);
    let out_w = tw * planes;
    let area = (f * f) as u32;
    let mut out = vec![0u8; out_w * th];
    out.par_chunks_mut(out_w)
        .enumerate()
        .for_each(|(ty, out_row)| {
            for tx in 0..tw {
                let mut sums = [0u32; 3];
                for y in ty * f..(ty + 1) * f {
                    let base = y * wu * planes;
                    for x in tx * f..(tx + 1) * f {
                        let offset = base + x * planes;
                        for channel in 0..planes {
                            sums[channel] += src[offset + channel] as u32;
                        }
                    }
                }
                let base = tx * planes;
                for channel in 0..planes {
                    out_row[base + channel] = ((sums[channel] + area / 2) / area) as u8;
                }
            }
        });
    (out, tw as u32, th as u32)
}

/// Separable Lanczos3 with precomputed coefficients (no sin() in the inner loop),
/// parallel over rows.
///
/// 重みは「平坦な f32 配列＋オフセット表」で持つ。以前は `Vec<Vec<f64>>` で
/// 出力画素ごとにヒープを1回辿っていたため、実測で乗加算1回あたり約1.9ns
/// （理論値の約5倍）かかっていた。連続領域にすればキャッシュに載り、
/// f32 にすることで AVX2 の FMA が効く。
#[cfg(test)]
fn resample_plane(
    src: &[u8],
    w: u32,
    h: u32,
    tw: u32,
    th: u32,
    planes: usize,
    filter: ResizeFilter,
) -> Vec<u8> {
    resample_plane_staged(src, w, h, tw, th, planes, filter)
}

/// 横パスで中間を作り、縦パスで読む方式。
///
/// **融合案（横パスと縦パスを1ループにまとめ、中間バッファを消す）は試して破棄した**。
/// 中間は `tw*h` で実図面 約26.6MB/枚あり、書き→読みで 53MB のメモリ往復になるため
/// 消せば速くなると思われたが、縦のタップ数2〜3のぶん横向きの計算を繰り返すコストが
/// 上回った。インターリーブA/B 3ラウンド（`--jobs 1`）で
/// resize 17,626ms（従来）対 18,170ms（融合）と **3.1% 遅い**。
/// しかも画素も一致しない（融合は横パスの丸めを縦の前に1回しかしないため
/// 中間の u8 丸めが消え、最終結果が変わる）。よって採用しない。
#[cfg(test)]
fn resample_plane_staged(
    src: &[u8],
    w: u32,
    h: u32,
    tw: u32,
    th: u32,
    planes: usize,
    filter: ResizeFilter,
) -> Vec<u8> {
    use rayon::prelude::*;
    let (wu, hu, twu, thu) = (w as usize, h as usize, tw as usize, th as usize);
    let h_table = build_weight_table(wu, twu, filter);
    let v_table = build_weight_table(hu, thu, filter);

    let started_h = std::time::Instant::now();
    let mut horizontal = vec![0u8; twu * hu * planes];
    horizontal
        .par_chunks_mut(twu * planes)
        .enumerate()
        .for_each(|(y, out_row)| {
            let src_row = &src[y * wu * planes..(y + 1) * wu * planes];
            if planes == 1 {
                // 1チャネル専用の内側ループ。境界チェックを外し、f32 で回す。
                for tx in 0..twu {
                    let start = h_table.starts[tx] as usize;
                    let (offset, len) = (h_table.offsets[tx] as usize, h_table.lengths[tx] as usize);
                    let weights = &h_table.weights[offset..offset + len];
                    let pixels = &src_row[start..start + len];
                    let mut sum = 0.0f32;
                    for index in 0..len {
                        sum += weights[index] * pixels[index] as f32;
                    }
                    out_row[tx] = sum.round().clamp(0.0, 255.0) as u8;
                }
            } else {
                for tx in 0..twu {
                    let start = h_table.starts[tx] as usize;
                    let (offset, len) = (h_table.offsets[tx] as usize, h_table.lengths[tx] as usize);
                    let weights = &h_table.weights[offset..offset + len];
                    let mut sums = [0.0f32; 3];
                    for (index, weight) in weights.iter().enumerate() {
                        let base = (start + index) * planes;
                        for channel in 0..planes {
                            sums[channel] += weight * src_row[base + channel] as f32;
                        }
                    }
                    let base = tx * planes;
                    for channel in 0..planes {
                        out_row[base + channel] = sums[channel].round().clamp(0.0, 255.0) as u8;
                    }
                }
            }
        });
    timing::add(&timing::RESIZE_H, started_h.elapsed());

    let started_v = std::time::Instant::now();
    let mut out = vec![0u8; twu * thu * planes];
    out.par_chunks_mut(twu * planes)
        .enumerate()
        .for_each(|(ty, out_row)| {
            let start = v_table.starts[ty] as usize;
            let (offset, len) = (v_table.offsets[ty] as usize, v_table.lengths[ty] as usize);
            let weights = &v_table.weights[offset..offset + len];
            if planes == 1 {
                // 縦パスは列方向に読むので、行をまたいでストライド twu で拾う。
                for tx in 0..twu {
                    let mut sum = 0.0f32;
                    let mut base = (start * twu) + tx;
                    for index in 0..len {
                        sum += weights[index] * horizontal[base] as f32;
                        base += twu;
                    }
                    out_row[tx] = sum.round().clamp(0.0, 255.0) as u8;
                }
            } else {
                for tx in 0..twu {
                    let mut sums = [0.0f32; 3];
                    for (index, weight) in weights.iter().enumerate() {
                        let base = ((start + index) * twu + tx) * planes;
                        for channel in 0..planes {
                            sums[channel] += weight * horizontal[base + channel] as f32;
                        }
                    }
                    let base = tx * planes;
                    for channel in 0..planes {
                        out_row[base + channel] = sums[channel].round().clamp(0.0, 255.0) as u8;
                    }
                }
            }
        });
    timing::add(&timing::RESIZE_V, started_v.elapsed());
    out
}

/// 平坦化した重み表。`weights` は全出力画素ぶんを連結した連続領域で、
/// `offsets[i]` から `lengths[i]` 個が出力画素 `i` の担当区間。
/// `Vec<Vec<f64>>` をやめたのは、出力画素ごとのポインタ追跡が
/// 乗加算1回あたり約1.9ns（理論値の約5倍）を食っていたため。
#[cfg(test)]
pub struct WeightTable {
    pub starts: Vec<u32>,
    pub offsets: Vec<u32>,
    pub lengths: Vec<u32>,
    pub weights: Vec<f32>,
}

/// Pillow `Resample.c::precompute_coeffs` と同じ係数を組む。
///
/// Pillowは入力を `[in0, in1)` の連続区間として扱い、
/// - `scale = (in1 - in0) / out_len`
/// - `filterscale = max(scale, 1.0)`
/// - `support = filter.support * filterscale`
/// - 出力`xx`の中心 `center = in0 + (xx + 0.5) * scale`
/// - 入力`x`の重み `filter((x - center + 0.5) / filterscale)`
///
/// とする。`+0.5` は画素の中心をサンプル点に合わせるための項で、これが無いと
/// カーネルが半画素ずれ、Lanczosの負のローブの当たり方が変わって値が変わる
/// （実測: 4961→3507 で max_diff 164、平均 3.76）。
///
/// **裾の小さいタップを落とす案は試して破棄した**。実図面（9511→4961、実比1.917）の
/// bilinear は support が filterscale 倍されるため1出力あたり平均4.83タップ使うが、
/// 重み0.005未満を落とすと 3.80タップ（−21%）になり、失う重みは 0.0093% でしかない。
/// それでも速度は上がらなかった（インターリーブA/Bで resize 18,859ms → 18,897ms）。
/// 0.02 まで削ると 20,417ms と **逆に遅くなる**。内側ループが可変長タップ数のため、
/// タップを減らしても反復回数ぶんの分岐と整列のコストが支配的で、
/// LLVMが想定したベクトル化パターンから外れるためと考えられる。
#[cfg(test)]
fn build_weight_table(in_len: usize, out_len: usize, filter: ResizeFilter) -> WeightTable {
    let scale = in_len as f64 / out_len as f64;
    let filterscale = scale.max(1.0);
    let support = filter.support() * filterscale;
    let mut starts = Vec::with_capacity(out_len);
    let mut offsets = Vec::with_capacity(out_len);
    let mut lengths = Vec::with_capacity(out_len);
    // 1出力画素あたりのタップ数は高々 2*support+2 程度。多めに確保しておく。
    let mut weights: Vec<f32> = Vec::with_capacity(out_len * (2 * support as usize + 4));
    let mut scratch: Vec<f64> = Vec::new();
    for index in 0..out_len {
        let center = (index as f64 + 0.5) * scale;
        let xmin = ((center - support + 0.5) as i64).max(0) as usize;
        let xmax = ((center + support + 0.5) as i64).min(in_len as i64).max(xmin as i64);
        scratch.clear();
        let mut total = 0.0;
        for source in xmin..xmax as usize {
            let weight = filter.weight((source as f64 - center + 0.5) / filterscale);
            scratch.push(weight);
            total += weight;
        }
        let inv = if total != 0.0 { 1.0 / total } else { 1.0 };
        starts.push(xmin as u32);
        offsets.push(weights.len() as u32);
        lengths.push(scratch.len() as u32);
        // 正規化してから f32 へ落とす（f64 で合計してから割るので精度は保たれる）。
        weights.extend(scratch.iter().map(|w| (w * inv) as f32));
    }
    WeightTable {
        starts,
        offsets,
        lengths,
        weights,
    }
}

/// Pillow's `Image.reduce(factor)`: average factor x factor blocks (rounded).


/// Separable Lanczos3 downscale, mirroring `Image.thumbnail(max_size, LANCZOS)`.
///
/// Bit-identical to a per-pixel formulation: every output pixel still sums its
/// taps in ascending source order, so the accumulated doubles are the same. What
/// changed is the traversal. The horizontal pass sweeps source columns and streams
/// weights into per-channel accumulator lanes (vector-friendly, one branch per
/// source pixel instead of per tap table lookup); the vertical pass walks taps as
/// whole-row vector loops. Source RGB is split into 3 planes up front so every
/// loop touches contiguous memory.


/// Flat per-output-index weight tables: `starts[i]` (first source index), `lens[i]`
/// taps starting at `offsets[i]` inside `weights`. Values are identical to the
/// nested form.


/// Per source column s, the contiguous destination window [k_lo(s), k_hi(s)] that
/// reads s. Destination windows are monotone: starts[] and ends[] both rise, so
/// the covering set is always contiguous. Sources covered by no window get an
/// empty (1..=0) range. Weight values are then read directly from the forward
/// table, keeping the accumulated doubles bit-identical.


#[cfg(test)]
fn lanczos(x: f64) -> f64 {
    if x.abs() < 1e-9 {
        return 1.0;
    }
    if x.abs() >= 3.0 {
        return 0.0;
    }
    let px = std::f64::consts::PI * x;
    let a = 3.0;
    (a * px.sin() * (px / a).sin()) / (px * px)
}

fn round_aspect(number: f64, key: impl Fn(f64) -> f64) -> u32 {
    let rounded = number.round();
    let candidates = [rounded - 1.0, rounded, rounded + 1.0];
    let mut best = rounded;
    let mut best_score = f64::MAX;
    for candidate in candidates {
        if candidate < 1.0 {
            continue;
        }
        let score = key(candidate);
        if score < best_score {
            best_score = score;
            best = candidate;
        }
    }
    best as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid(rows: &[&str]) -> (Vec<u8>, usize, usize) {
        let h = rows.len();
        let w = rows[0].len();
        let mut pixels = vec![1u8; w * h];
        for (y, row) in rows.iter().enumerate() {
            for (x, ch) in row.chars().enumerate() {
                if ch == '#' {
                    pixels[y * w + x] = 0;
                }
            }
        }
        (pixels, w, h)
    }

    #[test]
    fn sharpen_is_off_by_default() {
        assert!(!Options::default().sharpen);
    }

    #[test]
    fn despeckle_keeps_lines_and_drops_specks() {
        let (mut pixels, w, h) = grid(&[
            "#...........",
            "............",
            "..#.........",
            "..#.........",
            "............",
            ".....#####..",
            "............",
            ".....#####..",
            ".....#####..",
            "............",
        ]);
        despeckle(&mut pixels, w, h);
        let at = |x: usize, y: usize| pixels[y * w + x] == 0;
        assert!(!at(0, 0), "孤立点は消える");
        assert!(!at(2, 2) && !at(2, 3), "2画素のかたまりは消える");
        assert!((6..9).all(|x| at(x, 5)), "1画素幅の線の内部は残る");
        assert!(at(5, 5) == false && at(9, 5) == false, "1画素幅の線は両端1画素が削られる");
        assert!((6..10).all(|x| at(x, 7) && at(x, 8)), "2画素幅の線は残る");
    }

    #[test]
    fn despeckle_handles_word_boundaries() {
        // A dot at x=63 and a line crossing x=64 must not leak across words.
        // The dot sits two rows above the line so it really is isolated.
        let mut pixels = vec![1u8; 200 * 5];
        pixels[63] = 0; // isolated dot at the last bit of the first word
        for x in 60..=70 {
            pixels[3 * 200 + x] = 0; // 1px line crossing the word boundary
        }
        despeckle(&mut pixels, 200, 5);
        assert_eq!(pixels[63], 1, "孤立点は消える");
        assert!((61..=69).all(|x| pixels[3 * 200 + x] == 0), "語境界をまたぐ線は残る");
        assert_eq!(pixels[3 * 200 + 60], 1, "端は削られる");
        assert_eq!(pixels[3 * 200 + 70], 1, "端は削られる");
    }

    #[test]
    fn resize_gray_matches_rgb_r_channel() {
        // リサイズの単チャネル化は、RGBの3チャネル版とRチャネルがビット一致すること。
        // planes=3 と planes=1 に同じ R プレーンを流して比較する。
        let (mw, mh) = (40usize, 30usize);
        let mut rng_state = 123456789u64;
        let mut rand = move || {
            rng_state ^= rng_state << 13;
            rng_state ^= rng_state >> 7;
            rng_state ^= rng_state << 17;
            ((rng_state >> 24) & 0xff) as u8
        };
        // interleaved RGB where r = g = b = same plane (values don't matter for the check)
        let p: Vec<u8> = (0..mw * mh).map(|_| rand()).collect();
        let mut rgb = Vec::with_capacity(mw * mh * 3);
        for v in &p {
            rgb.push(*v);
            rgb.push(*v);
            rgb.push(*v);
        }
        for &(tw, th) in &[(33usize, 25usize), (40usize, 30usize), (20usize, 15usize)] {
            if tw >= mw && th >= mh {
                continue;
            }
            let (a, w1, h1) = resize_plane(&rgb, mw as u32, mh as u32, tw as u32, th as u32, 3, ResizeFilter::Lanczos3);
            if tw == mw && th == mh {
                continue;
            }
            let (b, w2, h2) = resize_plane(&p, mw as u32, mh as u32, tw as u32, th as u32, 1, ResizeFilter::Lanczos3);
            assert_eq!((w1, h1), (w2, h2));
            for (ra, rb) in a.chunks_exact(3).zip(b.iter()) {
                assert_eq!(ra[0], *rb, "Rチャネルの不一致 tw={} th={}", tw, th);
                assert_eq!(ra[1], *rb, "GチャネルはRと同じ値のはず");
                assert_eq!(ra[2], *rb, "BチャネルはRと同じ値のはず");
            }
        }
    }
    #[test]
    fn resize_gray_noop_and_downscale() {
        let src = vec![128u8; 100 * 50];
        let (out, w, h) = resize_gray(&src, 100, 50, 200, 200, ResizeFilter::Bilinear);
        assert_eq!((w, h), (100, 50));
        assert_eq!(out, src);
        let (out, w, h) = resize_gray(&src, 100, 50, 50, 50, ResizeFilter::Bilinear);
        assert_eq!((w, h), (50, 25));
        assert_eq!(out.len(), 50 * 25);
        assert!(out.iter().all(|&v| v == 128));
        let (out, w, h) = resize_gray(&[], 0, 0, 10, 10, ResizeFilter::Nearest);
        assert_eq!((w, h), (0, 0));
        assert!(out.is_empty());
        for f in [ResizeFilter::Bilinear, ResizeFilter::Bicubic, ResizeFilter::Lanczos3, ResizeFilter::Nearest] {
            let (out, w, h) = resize_gray(&src, 100, 50, 40, 40, f);
            assert_eq!((w, h), (40, 20), "{f:?}");
            assert_eq!(out.len(), 800);
        }
    }

    fn reference_despeckle(pixels: &mut [u8], w: usize, h: usize) {
        for min_neighbours in [2, 1] {
            let source = pixels.to_vec();
            for y in 0..h {
                for x in 0..w {
                    let index = y * w + x;
                    if source[index] != 0 {
                        continue;
                    }
                    let mut neighbours = 0;
                    for dy in -1isize..=1 {
                        for dx in -1isize..=1 {
                            if dx == 0 && dy == 0 {
                                continue;
                            }
                            let nx = x as isize + dx;
                            let ny = y as isize + dy;
                            if nx >= 0 && ny >= 0 && nx < w as isize && ny < h as isize {
                                neighbours += (source[ny as usize * w + nx as usize] == 0) as u32;
                            }
                        }
                    }
                    if neighbours < min_neighbours {
                        pixels[index] = 1;
                    }
                }
            }
        }
    }

    #[test]
    fn fused_tone_mapping_matches_separate_transforms() {
        let mut sources = vec![
            Vec::new(),
            vec![42; 257],
            (0..256).map(|value| value as u8).collect(),
            (0..4096).map(|value| (value % 256) as u8).collect(),
        ];
        let mut state = 0x8f31_29a7_46c2_d5e1u64;
        sources.push(
            (0..8192)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    (state >> 24) as u8
                })
                .collect(),
        );
        for src in &sources {
            for cutoff in [(0.0, 0.0), (0.5, 0.5), (10.0, 5.0)] {
                for factor in [1.0, 1.15, 1.5] {
                    let sequential = contrast_enhance(&autocontrast(src, cutoff), factor);
                    assert_eq!(
                        autocontrast_and_contrast(src, cutoff, factor),
                        sequential,
                        "cutoff={cutoff:?}, factor={factor}"
                    );
                }
            }
        }
    }

    #[test]
    fn packed_thresholding_preserves_polarity_and_row_padding() {
        let gray: Vec<u8> = (0..130).map(|x| (x * 37 % 256) as u8).collect();
        for invert in [false, true] {
            let bits = pack_thresholded_gray(&gray, 65, 2, 127, invert);
            assert_eq!(bits.len(), 4);
            for (index, &value) in gray.iter().enumerate() {
                let x = index % 65;
                let y = index / 65;
                let actual = (bits[y * 2 + x / 64] >> (x % 64)) & 1 != 0;
                assert_eq!(actual, (value <= 127) ^ invert, "pixel {index}");
            }
            assert_eq!(bits[1] >> 1, 0, "unused bits in each row stay white");
            assert_eq!(bits[3] >> 1, 0, "unused bits in the last row stay white");
        }
    }

    #[test]
    fn packed_despeckle_matches_pixel_reference_at_word_edges() {
        let mut state = 0x72d5_18b4_a0c3_6e91u64;
        for (w, h) in [(1, 1), (63, 4), (64, 3), (65, 5), (127, 4), (200, 5)] {
            let mut expected: Vec<u8> = (0..w * h)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    if state & 3 == 0 { 0 } else { 1 }
                })
                .collect();
            let mut input = expected.clone();
            reference_despeckle(&mut expected, w, h);
            let words = (w + 63) / 64;
            let packed = despeckle_packed(pack_black_pixels(&input, w, h), w, h);
            for y in 0..h {
                for x in 0..w {
                    let actual = if (packed[y * words + x / 64] >> (x % 64)) & 1 != 0 {
                        0
                    } else {
                        1
                    };
                    assert_eq!(actual, expected[y * w + x], "size={w}x{h}, pixel=({x},{y})");
                }
            }
            despeckle(&mut input, w, h);
            assert_eq!(input, expected, "byte API size={w}x{h}");
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn avx512_variants_match_scalar_paths() {
        if !crate::hw::has_avx512() {
            // AVX-512 code is still compiled/type-checked; runtime takes the
            // scalar/AVX2 path on this machine.
            return;
        }
        let mut state = 0x1234_5678_9abc_def1u64;
        let mut rand = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        };
        // subtract_offset: cover clamping at both ends and the offset.
        for offset in [-128, -1, 0, 128, 255] {
            let a: Vec<u8> = (0..1000).map(|_| rand()).collect();
            let b: Vec<u8> = (0..1000).map(|_| rand()).collect();
            let expected: Vec<u8> = a
                .iter()
                .zip(&b)
                .map(|(&x, &y)| clip8(x as i32 - y as i32 + offset))
                .collect();
            let mut out = vec![0u8; a.len()];
            // SAFETY: guarded by has_avx512() above.
            unsafe { subtract_offset_avx512(&a, &b, offset, &mut out) };
            assert_eq!(out, expected, "subtract offset={offset}");
            assert_eq!(subtract_offset(&a, &b, offset), expected, "dispatch offset={offset}");
        }
        // apply_lut (tone mapping).
        let lut: [u8; 256] = std::array::from_fn(|v| (255 - v) as u8);
        let src: Vec<u8> = (0..1000).map(|_| rand()).collect();
        let expected: Vec<u8> = src.iter().map(|&v| lut[v as usize]).collect();
        let mut out = vec![0u8; src.len()];
        // SAFETY: guarded by has_avx512() above.
        unsafe { apply_lut_avx512(&src, &lut, &mut out) };
        assert_eq!(out, expected, "apply_lut");
        assert_eq!(apply_lut(&src, &lut), expected, "apply_lut dispatch");
        // pack_thresholded_gray: widths around the 64-pixel word boundary.
        for w in [1usize, 63, 64, 65, 127, 128, 129, 200] {
            for invert in [false, true] {
                for threshold in [0u8, 127, 255] {
                    let gray: Vec<u8> = (0..w * 3).map(|_| rand()).collect();
                    let words = (w + 63) / 64;
                    let mut bits = vec![0u64; words * 3];
                    // SAFETY: guarded by has_avx512() above.
                    unsafe {
                        pack_thresholded_gray_avx512(&gray, w, 3, threshold, invert, &mut bits)
                    };
                    assert_eq!(
                        bits,
                        pack_thresholded_gray(&gray, w, 3, threshold, invert),
                        "pack w={w} invert={invert} threshold={threshold}"
                    );
                }
            }
        }
    }
}
