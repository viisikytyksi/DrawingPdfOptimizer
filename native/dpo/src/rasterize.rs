//! 全ページ画像化（旧 `app/rasterize.py` の置き換え）。
//!
//! Ghostscriptを使わず、純RustのPDFラスタライザ（hayro）で各ページを描画し、
//! 1bitモノクロPNG／TIFFとして保存する。Python版と同じ
//! `<PDF名>_画像化` フォルダー・`page-NNN.png` 命名・`manifest.json` を出力する。

use std::fs;
use std::path::{Path, PathBuf};

use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_syntax::Pdf;
use hayro::{PixmapSettings, RenderCache, RenderSettings, render};
use image::ImageEncoder;
use rayon::prelude::*;


/// `rasterize.py::RasterizeOptions` と同じ既定値。
pub struct RasterizeOptions {
    pub dpi: u32,
    pub workers: usize,
    pub format: String,
    pub tile_size: Option<u32>,
}

impl Default for RasterizeOptions {
    fn default() -> Self {
        Self {
            dpi: 300,
            workers: 2,
            format: "png".to_string(),
            tile_size: None,
        }
    }
}

pub struct RasterizeResult {
    pub input: PathBuf,
    pub output_dir: PathBuf,
    pub pages: usize,
    pub format: String,
    pub tile_size: Option<u32>,
    pub workers: usize,
}

/// `rasterize.py::_output_folder` — `<stem>_画像化`、既にあれば `_2`, `_3` ...
fn output_folder(source: &Path, parent: Option<&Path>) -> Result<PathBuf, String> {
    let root = match parent {
        Some(dir) => dir.to_path_buf(),
        None => source
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(".")),
    };
    let stem = source
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "output".to_string());
    let mut candidate = root.join(format!("{stem}_画像化"));
    let mut number = 2;
    while candidate.exists() {
        candidate = root.join(format!("{stem}_画像化_{number}"));
        number += 1;
    }
    fs::create_dir_all(&candidate).map_err(|e| format!("出力フォルダーを作成できません: {e}"))?;
    Ok(candidate)
}

/// RGBA(プリマルチプライ)を白背景に合成して輝度へ落とし、閾値128で白黒2値にする。
/// Ghostscriptの `pngmono`（1bitモノクロ）に相当する。
fn premultiplied_rgba_to_bilevel(data: &[u8], pixel_count: usize) -> Vec<u8> {
    let mut out = vec![0u8; pixel_count];
    out.par_iter_mut().enumerate().for_each(|(i, slot)| {
        let px = &data[i * 4..i * 4 + 4];
        let (r, g, b, a) = (px[0] as u32, px[1] as u32, px[2] as u32, px[3] as u32);
        // 白背景合成: c = c*a/255 + 255*(1 - a/255)
        let blend = |c: u32| -> u32 { (c * a + 255 * (255 - a)) / 255 };
        let (r, g, b) = (blend(r), blend(g), blend(b));
        let luma = (r * 299 + g * 587 + b * 114) / 1000;
        *slot = if luma < 128 { 0 } else { 255 };
    });
    out
}

/// 1ページを要求dpiで描画して1bitグレースケールへ落とす。
fn render_page_to_bilevel(
    input_path: &Path,
    index: usize,
    dpi: u32,
) -> Result<(Vec<u8>, u32, u32), String> {
    let bytes = fs::read(input_path).map_err(|e| format!("PDFを読めません: {e}"))?;
    let pdf = Pdf::new(bytes).map_err(|e| format!("PDFを解析できません: {e:?}"))?;
    let pages = pdf.pages();
    let page = pages
        .get(index)
        .ok_or_else(|| format!("ページ {} が見つかりません", index + 1))?;
    // PDFのユーザー空間は72dpi。要求dpiへの倍率。
    let scale = dpi as f32 / 72.0;
    let cache = RenderCache::new();
    let interpreter = InterpreterSettings::default();
    let settings = RenderSettings::default();
    let pixmap_settings = PixmapSettings {
        x_scale: scale,
        y_scale: scale,
        bg_color: hayro::vello_cpu::color::palette::css::WHITE,
    };
    let pixmap = render(page, &cache, &interpreter, &settings, &pixmap_settings);
    let width = pixmap.width() as u32;
    let height = pixmap.height() as u32;
    if width == 0 || height == 0 {
        return Err(format!("ページ {} の描画サイズが0です", index + 1));
    }
    let gray = premultiplied_rgba_to_bilevel(
        pixmap.data_as_u8_slice(),
        (width as usize) * (height as usize),
    );
    Ok((gray, width, height))
}

/// 1bitグレースケールをPNG/TIFFとして保存する。
fn save_page(
    target: &Path,
    format: &str,
    gray: &[u8],
    width: u32,
    height: u32,
) -> Result<(), String> {
    match format {
        "tif" => {
            // TIFFはGroup 4(1bit)で保存する。Ghostscriptの tiffg4 相当。
            let file = fs::File::create(target).map_err(|e| format!("作成できません: {e}"))?;
            let mut writer = std::io::BufWriter::new(file);
            let encoder = image::codecs::tiff::TiffEncoder::new(&mut writer);
            encoder
                .write_image(gray, width, height, image::ExtendedColorType::L8)
                .map_err(|e| format!("TIFFを保存できません: {e}"))?;
            Ok(())
        }
        _ => {
            let file = fs::File::create(target).map_err(|e| format!("作成できません: {e}"))?;
            let mut writer = std::io::BufWriter::new(file);
            let encoder = image::codecs::png::PngEncoder::new(&mut writer);
            encoder
                .write_image(gray, width, height, image::ExtendedColorType::L8)
                .map_err(|e| format!("PNGを保存できません: {e}"))?;
            Ok(())
        }
    }
}

/// `<PDF名>_画像化` フォルダーへ全ページを画像化する。
///
/// `progress` は「終わったページ数 / 総ページ数」で呼ばれる。並列描画のため
/// 呼び出し順はページ順とは限らないが、呼び出し回数は必ず総ページ数に一致する。
pub fn rasterize_pdf(
    input_path: &Path,
    output_parent: Option<&Path>,
    options: &RasterizeOptions,
    progress: &(dyn Fn(usize, usize) + Sync),
) -> Result<RasterizeResult, String> {
    if input_path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        != Some("pdf".to_string())
    {
        return Err(format!("PDFではありません: {}", input_path.display()));
    }
    if !matches!(options.dpi, 200 | 300 | 400) {
        return Err("解像度は200、300、400のいずれかです".to_string());
    }
    if !matches!(options.format.as_str(), "png" | "tif") {
        return Err("形式はpngまたはtifです".to_string());
    }
    if let Some(tile) = options.tile_size {
        if options.format != "png" {
            return Err("タイル分割はPNG形式で指定してください".to_string());
        }
        if tile < 256 {
            return Err("タイルサイズは256px以上で指定してください".to_string());
        }
    }
    let bytes = fs::read(input_path).map_err(|e| format!("PDFを読めません: {e}"))?;
    let pdf = Pdf::new(bytes).map_err(|e| format!("PDFを解析できません: {e:?}"))?;
    let page_count = pdf.pages().len();
    if page_count == 0 {
        return Err("ページがありません".to_string());
    }
    let workers = if options.workers == 0 {
        crate::hw::select_worker_count(0, page_count).min(4)
    } else {
        options.workers.clamp(1, 4)
    };
    let target = output_folder(input_path, output_parent)?;

    let result = (|| -> Result<(), String> {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(workers)
            .build()
            .map_err(|e| e.to_string())?;

        // ページごとに描画する。PDFの解析は共有参照なので並列でも安全。
        // 進捗は1ページ終わるごとに出す（最適化側と同じ理由。完了を待って
        // まとめて出すと、待っている間ゲージが0%のまま止まって見える）。
        let completed = std::sync::atomic::AtomicUsize::new(0);
        progress(0, page_count);
        let rendered: Vec<Result<(usize, Vec<u8>, u32, u32), String>> = pool.install(|| {
            (0..page_count)
                .into_par_iter()
                .map(|index| {
                    let outcome = render_page_to_bilevel(input_path, index, options.dpi);
                    let done = completed.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    progress(done, page_count);
                    let (gray, width, height) = outcome?;
                    Ok((index, gray, width, height))
                })
                .collect()
        });

        let mut manifest_pages: Vec<String> = Vec::new();
        let mut ordered: Vec<(usize, Vec<u8>, u32, u32)> = Vec::with_capacity(page_count);
        for item in rendered {
            ordered.push(item?);
        }
        ordered.sort_by_key(|(index, _, _, _)| *index);

        for (index, gray, width, height) in &ordered {
            let page_number = index + 1;
            let extension = if options.format == "tif" { "tif" } else { "png" };
            let destination = target.join(format!("page-{page_number:03}.{extension}"));
            match options.tile_size {
                None => save_page(&destination, &options.format, gray, *width, *height)?,
                Some(tile) => {
                    let mut tiles: Vec<String> = Vec::new();
                    let rows = (*height).div_ceil(tile);
                    let columns = (*width).div_ceil(tile);
                    for row in 0..rows {
                        for column in 0..columns {
                            let left = column * tile;
                            let top = row * tile;
                            let right = (left + tile).min(*width);
                            let bottom = (top + tile).min(*height);
                            let tile_width = right - left;
                            let tile_height = bottom - top;
                            let mut buf = vec![0u8; (tile_width * tile_height) as usize];
                            for y in 0..tile_height {
                                let source_start =
                                    ((top + y) * *width + left) as usize;
                                let source_end = source_start + tile_width as usize;
                                let dest_start = (y * tile_width) as usize;
                                buf[dest_start..dest_start + tile_width as usize]
                                    .copy_from_slice(&gray[source_start..source_end]);
                            }
                            let name = format!(
                                "page-{page_number:03}-r{:02}-c{:02}.png",
                                row + 1,
                                column + 1
                            );
                            save_page(&target.join(&name), "png", &buf, tile_width, tile_height)?;
                            tiles.push(format!(
                                "{{\"file\": \"{}\", \"x\": {}, \"y\": {}, \"width\": {}, \"height\": {}}}",
                                name, left, top, tile_width, tile_height
                            ));
                        }
                    }
                    manifest_pages.push(format!(
                        "{{\"page\": {}, \"width\": {}, \"height\": {}, \"tiles\": [{}]}}",
                        page_number,
                        width,
                        height,
                        tiles.join(", ")
                    ));
                    // タイル分割時は元ページ画像を残さない（Python版と同じ）。
                    if destination.exists() {
                        let _ = fs::remove_file(&destination);
                    }
                }
            }
        }

        if options.tile_size.is_some() {
            let manifest = format!(
                "{{\n  \"version\": 1,\n  \"dpi\": {},\n  \"tile_size\": {},\n  \"pages\": [\n{}\n  ]\n}}\n",
                options.dpi,
                options.tile_size.unwrap_or(0),
                manifest_pages.join(",\n")
            );
            fs::write(target.join("manifest.json"), manifest)
                .map_err(|e| format!("manifest.jsonを保存できません: {e}"))?;
        }
        Ok(())
    })();

    if let Err(error) = result {
        let _ = fs::remove_dir_all(&target);
        return Err(error);
    }

    Ok(RasterizeResult {
        input: input_path.to_path_buf(),
        output_dir: target,
        pages: page_count,
        format: options.format.clone(),
        tile_size: options.tile_size,
        workers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_pdf_and_bad_options() {
        let noop = |_: usize, _: usize| {};
        let options = RasterizeOptions::default();
        assert!(rasterize_pdf(Path::new("nope.txt"), None, &options, &noop).is_err());

        let bad_dpi = RasterizeOptions {
            dpi: 123,
            ..Default::default()
        };
        assert!(
            rasterize_pdf(Path::new("x.pdf"), None, &bad_dpi, &noop).is_err(),
            "unsupported dpi must be rejected"
        );
        let bad_tile = RasterizeOptions {
            tile_size: Some(64),
            ..Default::default()
        };
        assert!(rasterize_pdf(Path::new("x.pdf"), None, &bad_tile, &noop).is_err());

        let tile_tif = RasterizeOptions {
            format: "tif".to_string(),
            tile_size: Some(1600),
            ..Default::default()
        };
        assert!(rasterize_pdf(Path::new("x.pdf"), None, &tile_tif, &noop).is_err());
    }
}
