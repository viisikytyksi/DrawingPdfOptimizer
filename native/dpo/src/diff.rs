//! 2つのPDFを描画して画素差を数え、差分の大きい箇所の比較パネルをPNGで出す。
//!
//! 旧 `tools/diff_render.py`（pypdfium2 + Pillow）の置き換え。Pythonランタイムを
//! 一切必要としないよう、描画もPNG書き出しも本体と同じ hayro / image で行う。
//!
//! 用途は「画質が変わったときの目視確認」。縮小方式を変えると出力バイト数は
//! ほとんど変わらないのに画素は変わる（G4のランレングスが伸び縮みするため）ので、
//! 統計だけでは良し悪しが決められない。差分の大きいページを切り出して並べる。

use std::fs;
use std::path::{Path, PathBuf};

use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_syntax::Pdf;
use hayro::{PixmapSettings, RenderCache, RenderSettings, render};
use image::{GrayImage, Rgb, RgbImage, imageops};

/// `dpo diff` のオプション。
pub struct DiffOptions {
    /// 差分を測る解像度。既定150dpi（全ページを走査するので軽くする）。
    pub stats_dpi: u32,
    /// パネルを切り出す解像度。既定600dpi（等倍で見える）。
    pub panel_dpi: u32,
    /// パネルにする上位ページ数。
    pub top_pages: usize,
    /// 切り出しの半径（パネル解像度の画素）。
    pub crop_half: u32,
    /// パネル画像の幅。
    pub panel_width: u32,
}

impl Default for DiffOptions {
    fn default() -> Self {
        Self {
            stats_dpi: 150,
            panel_dpi: 600,
            top_pages: 4,
            crop_half: 400,
            panel_width: 900,
        }
    }
}

/// ページを指定dpiで描画して8bitグレースケールにする。
///
/// `rasterize.rs` の二値化とは違い、ここでは階調を保つ。縮小方式の差は
/// 中間調の残り方に出るので、二値化してしまうと差が見えなくなる。
fn render_gray(path: &Path, index: usize, dpi: u32) -> Result<GrayImage, String> {
    let bytes = fs::read(path).map_err(|e| format!("PDFを読めません: {e}"))?;
    let pdf = Pdf::new(bytes).map_err(|e| format!("PDFを解析できません: {e:?}"))?;
    let page = pdf
        .pages()
        .get(index)
        .ok_or_else(|| format!("ページ {} が見つかりません", index + 1))?;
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
    let (width, height) = (pixmap.width() as u32, pixmap.height() as u32);
    if width == 0 || height == 0 {
        return Err(format!("ページ {} の描画サイズが0です", index + 1));
    }
    let data = pixmap.data_as_u8_slice();
    let mut gray = GrayImage::new(width, height);
    gray.as_mut().iter_mut().enumerate().for_each(|(i, slot)| {
        let px = &data[i * 4..i * 4 + 4];
        let (r, g, b, a) = (px[0] as u32, px[1] as u32, px[2] as u32, px[3] as u32);
        // 白背景合成（プリマルチプライ済み）。
        let blend = |c: u32| -> u32 { (c * a + 255 * (255 - a)) / 255 };
        let (r, g, b) = (blend(r), blend(g), blend(b));
        *slot = ((r * 299 + g * 587 + b * 114) / 1000) as u8;
    });
    Ok(gray)
}

/// 2枚の同一寸法グレー画像の「値が違う画素数」を数える。
fn count_diff(a: &GrayImage, b: &GrayImage) -> u64 {
    a.as_raw()
        .iter()
        .zip(b.as_raw().iter())
        .filter(|(x, y)| x != y)
        .count() as u64
}

/// 二値画像の黒画素数と孤立点の数。縮小方式を変えたときの
/// 「線の太さ・かすれ・ノイズ」の指標。
///
/// 差分画素数だけでは「線が動いた」のか「ノイズが増えた」のか区別できない。
/// 孤立点（周囲8近傍に黒が無い黒画素）が減っていれば視認性は上がっている。
fn black_stats(gray: &GrayImage) -> (u64, u64) {
    let (width, height) = (gray.width() as i64, gray.height() as i64);
    let raw = gray.as_raw();
    let at = |x: i64, y: i64| -> bool {
        x >= 0 && y >= 0 && x < width && y < height && raw[(y * width + x) as usize] < 128
    };
    let (mut black, mut isolated) = (0u64, 0u64);
    for y in 0..height {
        for x in 0..width {
            if !at(x, y) {
                continue;
            }
            black += 1;
            let mut neighbours = 0;
            for dy in -1..=1 {
                for dx in -1..=1 {
                    if (dx != 0 || dy != 0) && at(x + dx, y + dy) {
                        neighbours += 1;
                    }
                }
            }
            if neighbours == 0 {
                isolated += 1;
            }
        }
    }
    (black, isolated)
}

/// 差分画素の重心（切り出し位置を決めるのに使う）。
///
/// 外接矩形の中心を使うと、離れた2箇所の差分の「間」という何もない場所を
/// 切り出してしまう。重心なら必ず差分の塊の上に落ちる。
fn diff_centroid(a: &GrayImage, b: &GrayImage) -> Option<(u64, u64)> {
    let (mut sx, mut sy, mut count) = (0u64, 0u64, 0u64);
    let width = a.width() as usize;
    for (i, (x, y)) in a.as_raw().iter().zip(b.as_raw().iter()).enumerate() {
        if x != y {
            sx += (i % width) as u64;
            sy += (i / width) as u64;
            count += 1;
        }
    }
    if count == 0 {
        return None;
    }
    Some((sx / count, sy / count))
}

/// パネル画像を組む。2枚の同じ領域を縦に並べ、上段に薄い赤、下段に薄い青の
/// 帯を敷いて区別する（フォントを持ち込まずに済ませるため、文字は入れない）。
fn panel(top_image: &GrayImage, bottom_image: &GrayImage, width: u32) -> Result<RgbImage, String> {
    let aspect = top_image.height() as f64 / top_image.width() as f64;
    let panel_height = (width as f64 * aspect).round().max(1.0) as u32;
    let scaled_top = imageops::resize(top_image, width, panel_height, imageops::FilterType::Triangle);
    let scaled_bottom =
        imageops::resize(bottom_image, width, panel_height, imageops::FilterType::Triangle);

    let header = 22u32;
    let gap = 6u32;
    let total_height = header + panel_height + gap + header + panel_height + gap;
    let mut out = RgbImage::from_pixel(width + gap * 2, total_height, Rgb([255, 255, 255]));
    for x in 0..width {
        for y in 0..header {
            out.put_pixel(x + gap, y + gap, Rgb([255, 225, 225]));
            let y2 = gap + header + panel_height + gap + y;
            out.put_pixel(x + gap, y2, Rgb([225, 235, 255]));
        }
    }
    let top_offset = gap + header;
    for (x, y, pixel) in scaled_top.enumerate_pixels() {
        let value = pixel[0];
        out.put_pixel(x + gap, y + top_offset, Rgb([value, value, value]));
    }
    let bottom_offset = gap + header + panel_height + gap + header;
    for (x, y, pixel) in scaled_bottom.enumerate_pixels() {
        let value = pixel[0];
        out.put_pixel(x + gap, y + bottom_offset, Rgb([value, value, value]));
    }
    Ok(out)
}

/// 2つのPDFを比較する。
pub fn diff_pdfs(
    label_a: &str,
    path_a: &Path,
    label_b: &str,
    path_b: &Path,
    out_dir: &Path,
    options: &DiffOptions,
) -> Result<DiffResult, String> {
    fs::create_dir_all(out_dir).map_err(|e| format!("出力フォルダーを作成できません: {e}"))?;

    let pages_a = Pdf::new(fs::read(path_a).map_err(|e| format!("PDFを読めません: {e}"))?)
        .map_err(|e| format!("PDFを解析できません: {e:?}"))?
        .pages()
        .len();
    let pages_b = Pdf::new(fs::read(path_b).map_err(|e| format!("PDFを読めません: {e}"))?)
        .map_err(|e| format!("PDFを解析できません: {e:?}"))?
        .pages()
        .len();
    let pages = pages_a.min(pages_b);
    if pages == 0 {
        return Err("比較できるページがありません".to_string());
    }

    // 全ページの差分画素数を数える。あわせて二値の黒画素・孤立点も拾う。
    let mut rows: Vec<(usize, u64)> = Vec::with_capacity(pages);
    let mut black_a = (0u64, 0u64);
    let mut black_b = (0u64, 0u64);
    for page in 0..pages {
        let a = render_gray(path_a, page, options.stats_dpi)?;
        let b = render_gray(path_b, page, options.stats_dpi)?;
        if a.dimensions() != b.dimensions() {
            return Err(format!(
                "ページ {} の大きさが違います: {:?} と {:?}",
                page + 1,
                a.dimensions(),
                b.dimensions()
            ));
        }
        let (ba, ia) = black_stats(&a);
        let (bb, ib) = black_stats(&b);
        black_a = (black_a.0 + ba, black_a.1 + ia);
        black_b = (black_b.0 + bb, black_b.1 + ib);
        rows.push((page, count_diff(&a, &b)));
    }

    let mut report = String::from("page\tdiff_pixels\n");
    for (page, count) in &rows {
        report.push_str(&format!("{}\t{}\n", page + 1, count));
    }
    let total: u64 = rows.iter().map(|(_, count)| count).sum();
    report.push_str(&format!("total\t{total}\n"));
    // 視認性の指標。孤立点が減っていれば「ノイズが減った」と言える。
    report.push_str(&format!(
        "\n# 二値（閾値128）の黒画素と孤立点。孤立点 = 周囲8近傍に黒が無い黒画素\n\
         # A({label_a}): black={} isolated={}\n\
         # B({label_b}): black={} isolated={}\n",
        black_a.0, black_a.1, black_b.0, black_b.1
    ));
    fs::write(out_dir.join("page_diff_stats.txt"), &report)
        .map_err(|e| format!("統計を書けません: {e}"))?;

    // パネルは文字を描かないぶん、どの段がどちらのPDFかを凡例ファイルで示す。
    let mut legend = format!(
        "上段（薄い赤帯）= {label_a}\n下段（薄い青帯）= {label_b}\n\
         パネルは各ページの差分重心まわりを{}px切り出し、幅{}pxへ縮小したもの。\n\
         *_diffmap.png は差の大きい画素ほど赤い。\n\n",
        options.crop_half * 2,
        options.panel_width,
    );
    // 差分の大きい上位ページをパネル化する。
    let mut ranked = rows.clone();
    ranked.sort_by(|x, y| y.1.cmp(&x.1));
    let mut panels: Vec<String> = Vec::new();
    for (page, count) in ranked.iter().take(options.top_pages) {
        if *count == 0 {
            continue;
        }
        let a_stats = render_gray(path_a, *page, options.stats_dpi)?;
        let b_stats = render_gray(path_b, *page, options.stats_dpi)?;
        let Some((cx, cy)) = diff_centroid(&a_stats, &b_stats) else {
            continue;
        };
        // 統計解像度の重心を、パネル解像度の座標へ拡大する。
        let factor = options.panel_dpi as f64 / options.stats_dpi as f64;
        let (cx, cy) = ((cx as f64 * factor) as u32, (cy as f64 * factor) as u32);

        let a = render_gray(path_a, *page, options.panel_dpi)?;
        let b = render_gray(path_b, *page, options.panel_dpi)?;
        let half = options.crop_half;
        let left = cx.saturating_sub(half);
        let top = cy.saturating_sub(half);
        let right = (cx + half).min(a.width().min(b.width()));
        let bottom = (cy + half).min(a.height().min(b.height()));
        if right <= left || bottom <= top {
            continue;
        }
        let region = image::imageops::crop_imm(&a, left, top, right - left, bottom - top).to_image();
        let region_b =
            image::imageops::crop_imm(&b, left, top, right - left, bottom - top).to_image();
        let image = panel(&region, &region_b, options.panel_width)?;
        let name = format!("page{:03}_panel.png", page + 1);
        image
            .save(out_dir.join(&name))
            .map_err(|e| format!("パネルを保存できません: {e}"))?;

        // 差分を赤で重ねた画像も出す（どこが違うか一目で分かるように）。
        let mut overlay = RgbImage::new(region.width(), region.height());
        for (x, y, pixel) in overlay.enumerate_pixels_mut() {
            let va = region.get_pixel(x, y)[0];
            let vb = region_b.get_pixel(x, y)[0];
            let delta = (va as i32 - vb as i32).unsigned_abs() as u8;
            // 差が大きいほど赤く、下地はAの階調。
            let boost = delta.saturating_mul(3);
            *pixel = Rgb([va.saturating_add(boost), va, va]);
        }
        overlay
            .save(out_dir.join(format!("page{:03}_diffmap.png", page + 1)))
            .map_err(|e| format!("差分マップを保存できません: {e}"))?;
        legend.push_str(&format!(
            "page{:03}_panel.png  ページ{}  差分画素 {count}  (切り出し中心 {cx},{cy})\n",
            page + 1,
            page + 1,
        ));
        panels.push(name);
    }
    fs::write(out_dir.join("legend.txt"), &legend).map_err(|e| format!("凡例を書けません: {e}"))?;

    Ok(DiffResult {
        pages,
        total_diff_pixels: total,
        black_a,
        black_b,
        panels,
    })
}

pub struct DiffResult {
    pub pages: usize,
    pub total_diff_pixels: u64,
    /// (黒画素, 孤立点) の A 側全ページ合計。
    pub black_a: (u64, u64),
    pub black_b: (u64, u64),
    pub panels: Vec<String>,
}

/// 参照実装（Python版）と同じ `page_diff_stats.txt` を書く補助。
pub fn stats_path(out_dir: &Path) -> PathBuf {
    out_dir.join("page_diff_stats.txt")
}
