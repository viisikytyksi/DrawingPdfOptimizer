//! DrawingPdfOptimizer native engine.
//!
//! A drop-in replacement for `python app/cli.py`: same arguments, same stdout
//! JSON, same stderr progress events and the same Shift_JIS processing log, so
//! `gui.ps1` can drive either engine.

mod decode;
mod diff;
mod log;
mod pipeline;
mod rasterize;

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

use fax::encoder::Encoder;
use fax::{Color, VecWriter};
use lopdf::{Dictionary, Document, Object, ObjectId, Stream};

use log::ProcessingLog;
use pipeline::Options;

const VERSION: &str = env!("CARGO_PKG_VERSION");

struct Args {
    inputs: Vec<PathBuf>,
    output_dir: Option<PathBuf>,
    dpi: u32,
    contrast: f32,
    threshold: i32,
    auto_contrast: bool,
    sharpen: bool,
    denoise: bool,
    include_small: bool,
    keep_metadata: bool,
    progress: bool,
    log_dir: Option<PathBuf>,
    log_fallback_dir: Option<PathBuf>,
    fullname: String,
    jobs: usize,
    timing: bool,
    resize_filter: pipeline::ResizeFilter,
}

fn usage() -> ! {
    eprintln!(
        "usage: dpo [options] FILE.pdf...\n\
         \x20 --output-dir DIR        出力先フォルダ\n\
         \x20 --dpi 200|300|400      出力解像度（既定 300）\n\
         \x20 --contrast F           コントラスト（既定 1.15）\n\
         \x20 --threshold N          黒を増減（既定 0）\n\
         \x20 --no-auto-contrast     自動コントラストを行わない\n\
         \x20 --sharpen              アンシャープ処理を行う（既定ではオフ）\n\
         \x20 --no-sharpen           アンシャープ処理を行わない\n\
         \x20 --denoise              ノイズ除去（孤立点除去）を行う\n\
         \x20 --include-small        小さい画像も処理する\n\
         \x20 --keep-metadata        PDFメタデータを残す\n\
         \x20 --progress             進捗を stderr へ JSON で出す\n\
         \x20 --log-dir DIR          処理ログの保存先\n\
         \x20 --log-fallback-dir DIR ログを書けないときの退避先\n\
         \x20 --fullname NAME        ログに記録する氏名\n\
         \x20 --jobs N               並列数（既定 0 = 自動）\n\
         \x20 --resize bilinear|lanczos|bicubic|nearest  縮小方式（既定 bilinear。lanczos は約2倍遅いが Pillow 互換に近い）\n\
         \x20 --version              版数を表示"
    );
    std::process::exit(2)
}

fn parse_args() -> Args {
    let mut args = Args {
        inputs: Vec::new(),
        output_dir: None,
        dpi: 300,
        contrast: 1.15,
        threshold: 0,
        auto_contrast: true,
        sharpen: false,
        denoise: false,
        include_small: false,
        keep_metadata: false,
        progress: false,
        log_dir: None,
        log_fallback_dir: None,
        fullname: String::new(),
        jobs: 0,
        timing: false,
        // 既定は bilinear。実測（実図面・84ページ・515画像）で lanczos より
        // resize が 40.4秒 → 19.9秒（約半分）、全体で 91.2秒 → 69.2秒（−24%）。
        // 2値化して1bitに落とす用途では、縮小方式の差が最終画質にほぼ現れないことを
        // 目視で確認済み（2026-10-20 goichi 判断）。
        // 画素を Pillow 版と最大限合わせたい場合や、縮小の輪郭をわずかに締めたい
        // 場合は --resize lanczos を明示する（Python版 engine.py は lanczos 固定だった）。
        resize_filter: pipeline::ResizeFilter::Bilinear,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = || it.next().unwrap_or_else(|| usage());
        match arg.as_str() {
            "--output-dir" => args.output_dir = Some(PathBuf::from(value())),
            "--dpi" => {
                let dpi: u32 = value().parse().unwrap_or_else(|_| usage());
                if !matches!(dpi, 200 | 300 | 400) {
                    usage();
                }
                args.dpi = dpi;
            }
            "--contrast" => {
                args.contrast = value().parse::<f32>().unwrap_or(1.15).clamp(1.0, 1.5)
            }
            "--threshold" => {
                args.threshold = value().parse::<i32>().unwrap_or(0).clamp(-30, 30)
            }
            "--no-auto-contrast" => args.auto_contrast = false,
            "--sharpen" => args.sharpen = true,
            "--no-sharpen" => args.sharpen = false,
            "--denoise" => args.denoise = true,
            "--include-small" => args.include_small = true,
            "--keep-metadata" => args.keep_metadata = true,
            "--progress" => args.progress = true,
            "--log-dir" => args.log_dir = Some(PathBuf::from(value())),
            "--log-fallback-dir" => args.log_fallback_dir = Some(PathBuf::from(value())),
            "--fullname" => args.fullname = value(),
            "--jobs" => args.jobs = value().parse().unwrap_or(0),
            "--timing" => args.timing = true,
            "--resize" => {
                let mode = value();
                args.resize_filter = match mode.as_str() {
                    "lanczos" => pipeline::ResizeFilter::Lanczos3,
                    "bilinear" => pipeline::ResizeFilter::Bilinear,
                    "bicubic" => pipeline::ResizeFilter::Bicubic,
                    "nearest" => pipeline::ResizeFilter::Nearest,
                    _ => usage(),
                };
            }
            "--version" | "-V" => {
                println!("{VERSION}");
                std::process::exit(0)
            }
            "-h" | "--help" => usage(),
            other => {
                if other.starts_with("--") {
                    usage()
                }
                args.inputs.push(PathBuf::from(other))
            }
        }
    }
    args
}

/// `cli.py::output_path` — `<stem>_2値化.pdf`, adding `_2`, `_3`, ... if taken.
fn output_path(source: &Path, folder: Option<&Path>) -> PathBuf {
    let dir = match folder {
        Some(dir) => dir.to_path_buf(),
        None => source.parent().map(Path::to_path_buf).unwrap_or_default(),
    };
    let stem = source
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut candidate = dir.join(format!("{stem}_2値化.pdf"));
    let mut number = 2;
    while candidate.exists() {
        candidate = dir.join(format!("{stem}_2値化_{number}.pdf"));
        number += 1;
    }
    candidate
}

struct ImageRef {
    id: ObjectId,
    width: u32,
    height: u32,
    one_bit: bool,
}

struct ImageOutcome {
    index: usize,
    width: u32,
    height: u32,
    g4: Vec<u8>,
    _threshold: i32,
}

fn resolve_resources(doc: &Document, page_id: ObjectId) -> Result<Option<Dictionary>, String> {
    let mut current = Some(page_id);
    let mut guard = 0;
    while let Some(id) = current {
        guard += 1;
        if guard > 512 {
            return Err("page tree loop".into());
        }
        let Object::Dictionary(dict) = doc
            .get_object(id)
            .map_err(|e| format!("page object {id:?}: {e}"))?
        else {
            return Ok(None);
        };
        match dict.get(b"Resources") {
            Ok(Object::Reference(rid)) => {
                return match doc.get_object(*rid) {
                    Ok(Object::Dictionary(inner)) => Ok(Some(inner.clone())),
                    _ => Ok(None),
                }
            }
            Ok(Object::Dictionary(inner)) => return Ok(Some(inner.clone())),
            _ => {}
        }
        current = match dict.get(b"Parent") {
            Ok(Object::Reference(parent)) => Some(*parent),
            _ => None,
        };
    }
    Ok(None)
}

/// Collect image XObjects in page order, deduplicated by object id.
/// Stream bytes and dictionaries remain owned by `doc` and are read by workers.
fn collect_images(doc: &Document) -> Result<Vec<ImageRef>, String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for (_page_number, page_id) in doc.get_pages() {
        let Some(resources) = resolve_resources(doc, page_id)? else {
            continue;
        };
        let xobjects = match resources.get(b"XObject") {
            Ok(Object::Reference(id)) => match doc.get_object(*id) {
                Ok(Object::Dictionary(dict)) => dict,
                _ => continue,
            },
            Ok(Object::Dictionary(dict)) => dict,
            _ => continue,
        };
        for (_name, value) in xobjects.iter() {
            let Object::Reference(id) = value else { continue };
            if !seen.insert(*id) {
                continue;
            }
            let Ok(Object::Stream(stream)) = doc.get_object(*id) else {
                continue;
            };
            let subtype = stream
                .dict
                .get(b"Subtype")
                .and_then(Object::as_name)
                .unwrap_or(b"");
            if subtype != b"Image" {
                continue;
            }
            out.push(ImageRef {
                id: *id,
                width: decode::integer(&stream.dict, b"Width").unwrap_or(0).max(0) as u32,
                height: decode::integer(&stream.dict, b"Height").unwrap_or(0).max(0) as u32,
                one_bit: decode::is_one_bit_dict(&stream.dict),
            });
        }
    }
    Ok(out)
}

/// Encode row-major packed black bits as CCITT G4 without materializing byte pixels.
fn encode_g4(black_bits: &[u64], width: usize, height: usize) -> Vec<u8> {
    if width == 0 || height == 0 {
        return Vec::new();
    }
    let words = (width + 63) / 64;
    let writer = VecWriter::with_capacity(width * height / 8 + 64);
    let mut encoder = Encoder::new(writer);
    for y in 0..height {
        let row = &black_bits[y * words..(y + 1) * words];
        let colors = (0..width).map(|x| {
            if (row[x / 64] >> (x % 64)) & 1 != 0 {
                Color::Black
            } else {
                Color::White
            }
        });
        encoder
            .encode_line(colors, width as u32)
            .expect("VecWriter is infallible");
    }
    encoder.finish().expect("VecWriter is infallible").finish()
}

/// Per-phase wall-clock totals, printed with `--timing`.
#[derive(Default)]
struct PhaseTotals {
    decode_ms: std::sync::atomic::AtomicU64,
    composite_ms: std::sync::atomic::AtomicU64,
    ops_ms: std::sync::atomic::AtomicU64,
    encode_ms: std::sync::atomic::AtomicU64,
    pixels: std::sync::atomic::AtomicU64,
}

/// Decode + prepare one image. Runs inside the rayon pool.
fn process_image(
    index: usize,
    image: &ImageRef,
    doc: &Document,
    opts: &Options,
    totals: &PhaseTotals,
) -> Result<ImageOutcome, String> {
    use std::sync::atomic::Ordering;
    let t_decode = Instant::now();
    let image_stream = doc
        .get_object(image.id)
        .map_err(|e| format!("image object {:?}: {e}", image.id))?;
    let Object::Stream(image_stream) = image_stream else {
        return Err(format!("image object {:?} is not a stream", image.id));
    };
    let image_dict = &image_stream.dict;
    let image_data = &image_stream.content;
    let mut decoded = decode::decode(image_dict, image_data)?;
    totals
        .decode_ms
        .fetch_add(t_decode.elapsed().as_millis() as u64, Ordering::Relaxed);

    // pypdf composites an /SMask into the image before the Python engine sees it.
    if let Ok(Object::Reference(mask_id)) = image_dict.get(b"SMask") {
        if let Ok(Object::Stream(mask)) = doc.get_object(*mask_id) {
            if let Ok(mask_image) = decode::decode(&mask.dict, &mask.content) {
                let t_composite = Instant::now();
                match decoded.rgb.as_mut() {
                    Some(rgb) => decode::composite_over_white(rgb, 3, &mask_image),
                    None => {
                        if let Some(gray) = decoded.gray.as_mut() {
                            decode::composite_over_white(gray, 1, &mask_image);
                        }
                    }
                }
                totals
                    .composite_ms
                    .fetch_add(t_composite.elapsed().as_millis() as u64, Ordering::Relaxed);
            }
        }
    }
    let t_ops = Instant::now();

    let (max_width, max_height) = pipeline::a3_pixel_box(decoded.width, decoded.height, opts.dpi);
    // 2値化はgrayチャネルだけで動く。decodeでgrayが得られたものはそのまま、
    // RGBのものはRチャネルを取り出す。画素値はどちらも従来と同一。
    let gray: Vec<u8> = match decoded.gray.take() {
        Some(gray) => gray,
        None => {
            let rgb = decoded
                .rgb
                .take()
                .ok_or_else(|| "decoded image has no channel".to_string())?;
            let t_gray = Instant::now();
            let gray: Vec<u8> = rgb.iter().step_by(3).copied().collect();
            pipeline::timing::add(&pipeline::timing::GRAY, t_gray.elapsed());
            gray
        }
    };
    let (gray, width, height) = pipeline::resize_gray(
        &gray,
        decoded.width,
        decoded.height,
        max_width,
        max_height,
        opts.resize_filter,
    );
    let binary = pipeline::binarize_gray(gray, width, height, opts);
    totals
        .ops_ms
        .fetch_add(t_ops.elapsed().as_millis() as u64, Ordering::Relaxed);
    totals
        .pixels
        .fetch_add((width as u64) * (height as u64), Ordering::Relaxed);
    let t_encode = Instant::now();
    let g4 = encode_g4(&binary.black_bits, binary.w as usize, binary.h as usize);
    totals
        .encode_ms
        .fetch_add(t_encode.elapsed().as_millis() as u64, Ordering::Relaxed);
    Ok(ImageOutcome {
        index,
        width: binary.w,
        height: binary.h,
        g4,
        _threshold: binary.threshold,
    })
}

/// `engine.py::_is_signature_present` (simplified: /AcroForm /Fields with /FT /Sig).
fn has_signature(doc: &Document) -> bool {
    let Ok(catalog) = doc.catalog() else {
        return false;
    };
    let Ok(acroform) = catalog.get(b"AcroForm") else {
        return false;
    };
    let acroform = match acroform {
        Object::Reference(id) => match doc.get_object(*id) {
            Ok(Object::Dictionary(dict)) => dict.clone(),
            _ => return false,
        },
        Object::Dictionary(dict) => dict.clone(),
        _ => return false,
    };
    let mut stack: Vec<Object> = match acroform.get(b"Fields") {
        Ok(Object::Array(items)) => items.clone(),
        _ => return false,
    };
    while let Some(field) = stack.pop() {
        let field = match field {
            Object::Reference(id) => match doc.get_object(id) {
                Ok(Object::Dictionary(dict)) => Object::Dictionary(dict.clone()),
                _ => continue,
            },
            other => other,
        };
        if let Object::Dictionary(dict) = &field {
            if dict.get(b"FT").and_then(Object::as_name).unwrap_or(b"") == b"Sig" {
                return true;
            }
            if let Ok(Object::Array(kids)) = dict.get(b"Kids") {
                stack.extend(kids.iter().cloned());
            }
        }
    }
    false
}

/// Remove the trailer /Info, trailer /ID and every XMP /Metadata entry.
///
/// Illustrator/Distiller can attach a separate /Metadata stream to each embedded
/// EPS or artwork object, not only to the document catalog. Each stream can be
/// tens of kilobytes (padding and thumbnails included), so they add up to
/// megabytes. They are not needed to draw the pages. Remove every /Metadata
/// reference (including nested dictionaries) so `sweep_unreferenced` can drop
/// the streams too; otherwise the file barely shrinks.
fn strip_metadata(doc: &mut Document) -> bool {
    let mut changed = false;
    if doc.trailer.remove(b"Info").is_some() {
        changed = true;
    }
    if doc.trailer.remove(b"ID").is_some() {
        changed = true;
    }
    for object in doc.objects.values_mut() {
        changed |= strip_metadata_keys(object);
    }
    changed
}

/// Recursively remove `/Metadata` entries from dictionaries and stream dictionaries.
fn strip_metadata_keys(object: &mut Object) -> bool {
    match object {
        Object::Dictionary(dict) => {
            let mut changed = dict.remove(b"Metadata").is_some();
            for (_key, value) in dict.iter_mut() {
                changed |= strip_metadata_keys(value);
            }
            changed
        }
        Object::Array(items) => {
            let mut changed = false;
            for item in items.iter_mut() {
                changed |= strip_metadata_keys(item);
            }
            changed
        }
        Object::Stream(stream) => {
            let mut changed = stream.dict.remove(b"Metadata").is_some();
            for (_key, value) in stream.dict.iter_mut() {
                changed |= strip_metadata_keys(value);
            }
            changed
        }
        _ => false,
    }
}

fn canonical(obj: &Object, out: &mut Vec<u8>) {
    match obj {
        Object::Name(name) => {
            out.push(1);
            out.extend_from_slice(name);
        }
        Object::Integer(number) => {
            out.push(2);
            out.extend_from_slice(&number.to_le_bytes());
        }
        Object::Real(number) => {
            out.push(3);
            out.extend_from_slice(&number.to_le_bytes());
        }
        Object::Boolean(flag) => out.push(if *flag { 4 } else { 5 }),
        Object::Array(items) => {
            out.push(6);
            for item in items {
                canonical(item, out);
            }
        }
        Object::Dictionary(dict) => {
            out.push(7);
            for (key, value) in dict.iter() {
                out.extend_from_slice(key);
                out.push(0xff);
                canonical(value, out);
            }
        }
        Object::Reference(id) => {
            out.push(8);
            out.extend_from_slice(&id.0.to_le_bytes());
            out.extend_from_slice(&id.1.to_le_bytes());
        }
        _ => out.push(9),
    }
}

fn replace_refs(obj: &mut Object, remap: &HashMap<ObjectId, ObjectId>) {
    match obj {
        Object::Reference(id) => {
            if let Some(&keep) = remap.get(id) {
                *id = keep;
            }
        }
        Object::Array(items) => {
            for item in items.iter_mut() {
                replace_refs(item, remap);
            }
        }
        Object::Dictionary(dict) => {
            for (_key, value) in dict.iter_mut() {
                replace_refs(value, remap);
            }
        }
        Object::Stream(stream) => {
            for (_key, value) in stream.dict.iter_mut() {
                replace_refs(value, remap);
            }
        }
        _ => {}
    }
}

/// Merge image XObjects with identical dictionaries and stream bytes
/// (the equivalent of pypdf's `compress_identical_objects()`).
/// Drop objects that nothing references any more.
///
/// pypdf does the same when it writes, which is why the Python output has no
/// trace of the detached /SMask images; lopdf would otherwise write them and
/// blow the file up (6 masks of a scanned sheet are ~54MB).
fn sweep_unreferenced(doc: &mut Document) -> usize {
    let mut reachable: std::collections::HashSet<ObjectId> = std::collections::HashSet::new();
    let mut stack: Vec<ObjectId> = Vec::new();
    let push = |obj: &Object, stack: &mut Vec<ObjectId>| collect_refs(obj, stack);

    for (_key, value) in doc.trailer.iter() {
        push(value, &mut stack);
    }
    for id in doc.get_pages().values() {
        stack.push(*id);
    }
    while let Some(id) = stack.pop() {
        if !reachable.insert(id) {
            continue;
        }
        let Ok(object) = doc.get_object(id) else {
            continue;
        };
        match object {
            Object::Array(items) => {
                for item in items.clone() {
                    push(&item, &mut stack);
                }
            }
            Object::Dictionary(dict) => {
                for (_key, value) in dict.clone().iter() {
                    push(value, &mut stack);
                }
            }
            Object::Stream(stream) => {
                for (_key, value) in stream.dict.clone().iter() {
                    push(value, &mut stack);
                }
            }
            _ => {}
        }
    }
    let before = doc.objects.len();
    doc.objects.retain(|id, _| reachable.contains(id));
    before - doc.objects.len()
}

fn collect_refs(obj: &Object, stack: &mut Vec<ObjectId>) {
    match obj {
        Object::Reference(id) => stack.push(*id),
        Object::Array(items) => {
            for item in items {
                collect_refs(item, stack);
            }
        }
        Object::Dictionary(dict) => {
            for (_key, value) in dict.iter() {
                collect_refs(value, stack);
            }
        }
        Object::Stream(stream) => {
            for (_key, value) in stream.dict.iter() {
                collect_refs(value, stack);
            }
        }
        _ => {}
    }
}

fn dedup_identical_images(doc: &mut Document, ids: &[ObjectId]) -> usize {
    let mut seen: HashMap<Vec<u8>, ObjectId> = HashMap::new();
    let mut remap: HashMap<ObjectId, ObjectId> = HashMap::new();
    for &id in ids {
        let Some(Object::Stream(stream)) = doc.objects.get(&id) else {
            continue;
        };
        let mut key = Vec::with_capacity(stream.content.len() + 128);
        canonical(&Object::Dictionary(stream.dict.clone()), &mut key);
        key.extend_from_slice(&stream.content);
        match seen.get(&key) {
            Some(&keep) => {
                remap.insert(id, keep);
            }
            None => {
                seen.insert(key, id);
            }
        }
    }
    if remap.is_empty() {
        return 0;
    }
    for (_id, obj) in doc.objects.iter_mut() {
        replace_refs(obj, &remap);
    }
    for id in remap.keys() {
        doc.objects.remove(id);
    }
    remap.len()
}

#[derive(Default)]
struct FileStats {
    total_images: usize,
    converted: usize,
    skipped_small: usize,
    skipped_unsupported: usize,
    warnings: Vec<String>,
    bytes_before: u64,
    bytes_after: u64,
    metadata_stripped: bool,
}

fn process_file(
    path: &Path,
    args: &Args,
    progress: &(dyn Fn(usize, usize) + Sync),
) -> Result<FileStats, String> {
    let mut stats = FileStats {
        bytes_before: fs::metadata(path).map(|m| m.len()).unwrap_or(0),
        ..Default::default()
    };
    let mut doc = Document::load(path).map_err(|e| format!("PDFを開けません: {e}"))?;

    if has_signature(&doc) {
        stats.warnings.push("電子署名は保存時に無効になります。".to_string());
    }
    if !args.keep_metadata {
        stats.metadata_stripped = strip_metadata(&mut doc);
    }

    let collect_started = Instant::now();
    let images = collect_images(&doc)?;
    let collect_ms = collect_started.elapsed().as_millis();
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
    for image in images {
        stats.total_images += 1;
        if !args.include_small
            && image.width.max(image.height) < opts.min_long_side
            && (image.width as u64 * image.height as u64) < opts.min_pixels
        {
            stats.skipped_small += 1;
            continue;
        }
        let (max_width, max_height) = pipeline::a3_pixel_box(image.width, image.height, opts.dpi);
        if image.one_bit
            && image.width <= max_width
            && image.height <= max_height
        {
            continue; // already 1-bit and small enough
        }
        candidates.push(image);
    }

    let total = candidates.len();
    let thread_pool = rayon::ThreadPoolBuilder::new()
        .num_threads(if args.jobs > 0 {
            args.jobs
        } else {
            rayon::current_num_threads()
        })
        .build()
        .map_err(|e| e.to_string())?;
    let totals = PhaseTotals::default();
    // 進捗は「並列処理が終わってから」ではなく「1枚終わるごと」に出す。
    // 以前は上の par_iter の完了後にまとめて progress() を呼んでいたため、
    // 515枚の処理中はゲージが0%のまま動かず、最後の一瞬で100%まで飛んでいた。
    // 完了枚数をアトミックに数え、各ワーカーが自分の完了時に通知する。
    let completed = std::sync::atomic::AtomicUsize::new(0);
    // 最初の1枚が終わるまでの無音区間（PDF解析・画像抽出）は数秒かかりうる。
    // ここで画面が完全に止まって見えるのを避けるため、開始時点の0%を先に通知する。
    progress(0, total);
    let outcomes: Vec<Result<ImageOutcome, String>> = thread_pool.install(|| {
        use rayon::prelude::*;
        candidates
            .par_iter()
            .enumerate()
            .map(|(index, image)| {
                let outcome = process_image(index + 1, image, &doc, &opts, &totals);
                let done = completed.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                progress(done, total);
                outcome
            })
            .collect()
    });
    if args.timing {
        use std::sync::atomic::Ordering;
        eprintln!(
            "{}\n  timing: collect={}ms decode={}ms composite={}ms ops={}ms g4={}ms pixels={} ({:.2} Mpx)",
            pipeline::timing::report(),
            collect_ms,
            totals.decode_ms.load(Ordering::Relaxed),
            totals.composite_ms.load(Ordering::Relaxed),
            totals.ops_ms.load(Ordering::Relaxed),
            totals.encode_ms.load(Ordering::Relaxed),
            totals.pixels.load(Ordering::Relaxed),
            totals.pixels.load(Ordering::Relaxed) as f64 / 1_000_000.0,
        );
    }

    let mut replaced: Vec<ObjectId> = Vec::with_capacity(candidates.len());
    for (position, outcome) in outcomes.into_iter().enumerate() {
        let image = &candidates[position];
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(error) => {
                stats.skipped_unsupported += 1;
                stats
                    .warnings
                    .push(format!("画像 {}: {error}", position + 1));
                continue;
            }
        };
        let mut dict = Dictionary::new();
        dict.set("Type", Object::Name(b"XObject".to_vec()));
        dict.set("Subtype", Object::Name(b"Image".to_vec()));
        dict.set("Width", Object::Integer(outcome.width as i64));
        dict.set("Height", Object::Integer(outcome.height as i64));
        dict.set("BitsPerComponent", Object::Integer(1));
        dict.set("ColorSpace", Object::Name(b"DeviceGray".to_vec()));
        dict.set("Filter", Object::Name(b"CCITTFaxDecode".to_vec()));
        let mut parms = Dictionary::new();
        parms.set("K", Object::Integer(-1));
        parms.set("Columns", Object::Integer(outcome.width as i64));
        parms.set("Rows", Object::Integer(outcome.height as i64));
        parms.set("BlackIs1", Object::Boolean(false));
        dict.set("DecodeParms", Object::Dictionary(parms));
        doc.objects
            .insert(image.id, Object::Stream(Stream::new(dict, outcome.g4)));
        replaced.push(image.id);
        stats.converted += 1;
        let _ = outcome.index;
    }

    if !replaced.is_empty() {
        dedup_identical_images(&mut doc, &replaced);
    }
    sweep_unreferenced(&mut doc);

    let target = output_path(path, args.output_dir.as_deref());
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let temporary = target.with_extension("pdf.partial");
    doc.save(&temporary)
        .map_err(|e| format!("PDFを保存できません: {e}"))?;
    fs::rename(&temporary, &target).map_err(|e| e.to_string())?;
    stats.bytes_after = fs::metadata(&target).map(|m| m.len()).unwrap_or(0);
    Ok(stats)
}

/// 画質比較のusage（`dpo diff`）。
fn diff_usage() -> ! {
    eprintln!(
        "usage: dpo diff [options] A.pdf B.pdf\n\
         \x20 --out DIR        出力先フォルダ（既定 diff-out）\n\
         \x20 --stats-dpi N    差分を数える解像度（既定 150）\n\
         \x20 --panel-dpi N    比較パネルの解像度（既定 600）\n\
         \x20 --top N          パネルにする上位ページ数（既定 4）\n\
         \x20 --crop N         切り出し半径（パネル解像度の画素、既定 400）\n\
         \x20 --width N        パネル画像の幅（既定 900）\n\
         \x20 --version        版数を表示"
    );
    std::process::exit(2)
}

/// `dpo diff A.pdf B.pdf` — 2つのPDFを描画して画素差を数え、比較パネルを出す。
///
/// 旧 `tools/diff_render.py`（pypdfium2 + Pillow）の置き換え。縮小方式やぼかしを
/// 変えたときの画質影響を目視で確かめるために使う。
fn run_diff(argv: &[String]) {
    let mut inputs: Vec<PathBuf> = Vec::new();
    let mut out_dir = PathBuf::from("diff-out");
    let mut options = diff::DiffOptions::default();
    let mut it = argv.iter();
    while let Some(arg) = it.next() {
        let mut value = || it.next().cloned().unwrap_or_else(|| diff_usage());
        match arg.as_str() {
            "--out" => out_dir = PathBuf::from(value()),
            "--stats-dpi" => {
                options.stats_dpi = value().parse().unwrap_or_else(|_| diff_usage());
            }
            "--panel-dpi" => {
                options.panel_dpi = value().parse().unwrap_or_else(|_| diff_usage());
            }
            "--top" => {
                options.top_pages = value().parse().unwrap_or_else(|_| diff_usage());
            }
            "--crop" => {
                options.crop_half = value().parse().unwrap_or_else(|_| diff_usage());
            }
            "--width" => {
                options.panel_width = value().parse().unwrap_or_else(|_| diff_usage());
            }
            "--version" | "-V" => {
                println!("{VERSION}");
                std::process::exit(0)
            }
            "-h" | "--help" => diff_usage(),
            other => {
                if other.starts_with("--") {
                    diff_usage()
                }
                inputs.push(PathBuf::from(other));
            }
        }
    }
    if inputs.len() != 2 {
        diff_usage();
    }

    // 既定のラベルはファイル名から作る。ただし最適化の出力はどちらも
    // `<図面名>_2値化.pdf` なので、そのままでは両側が同じ名前になり
    // 凡例で区別できない。親フォルダー名を頭に付けて必ず分かるようにする。
    let label_of = |path: &Path| -> String {
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "output".to_string());
        match path.parent().and_then(|p| p.file_name()) {
            Some(folder) => format!("{}/{}", folder.to_string_lossy(), stem),
            None => stem,
        }
    };
    let label_a = label_of(&inputs[0]);
    let label_b = label_of(&inputs[1]);

    match diff::diff_pdfs(&label_a, &inputs[0], &label_b, &inputs[1], &out_dir, &options) {
        Ok(result) => {
            println!(
                "{{\"pages\": {}, \"total_diff_pixels\": {}, \
                 \"black_a\": {}, \"isolated_a\": {}, \"black_b\": {}, \"isolated_b\": {}, \
                 \"stats\": \"{}\", \"panels\": [{}]}}",
                result.pages,
                result.total_diff_pixels,
                result.black_a.0,
                result.black_a.1,
                result.black_b.0,
                result.black_b.1,
                json_escape(&diff::stats_path(&out_dir).display().to_string()),
                result
                    .panels
                    .iter()
                    .map(|name| format!("\"{}\"", json_escape(name)))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        Err(error) => {
            eprintln!("エラー: {error}");
            std::process::exit(1);
        }
    }
}

/// 全ページ画像化のusage（`dpo rasterize`）。
fn rasterize_usage() -> ! {
    eprintln!(
        "usage: dpo rasterize [options] FILE.pdf...\n\
         \x20 --output-dir DIR   出力先フォルダ\n\
         \x20 --dpi 200|300|400  解像度（既定 300）\n\
         \x20 --workers 1|2|4    並列数（既定 2）\n\
         \x20 --format png|tif   出力形式（既定 png）\n\
         \x20 --tiles PX         1bit PNGをPX画素の正方形タイルへ分割し manifest.json を出力\n\
         \x20 --progress         進捗を stderr へ JSON で出す\n\
         \x20 --log-dir DIR      処理ログの保存先（既定は出力先→入力先フォルダ）\n\
         \x20 --log-fallback-dir DIR  処理ログを保存できないときの代替先\n\
         \x20 --fullname NAME    処理ログへ記録する氏名\n\
         \x20 --version          版数を表示"
    );
    std::process::exit(2)
}

/// `dpo rasterize` — `app/rasterize.py` の置き換え。
///
/// stdout は Python版と同じ `{"results": [...]}` を返す（gui が解釈する）。
fn run_rasterize(argv: &[String]) {
    let mut inputs: Vec<PathBuf> = Vec::new();
    let mut options = rasterize::RasterizeOptions::default();
    let mut output_dir: Option<PathBuf> = None;
    let mut log_dir: Option<PathBuf> = None;
    let mut log_fallback_dir: Option<PathBuf> = None;
    let mut fullname = String::new();
    let mut show_progress = false;
    let mut it = argv.iter();
    while let Some(arg) = it.next() {
        let mut value = || it.next().cloned().unwrap_or_else(|| rasterize_usage());
        match arg.as_str() {
            "--output-dir" => output_dir = Some(PathBuf::from(value())),
            "--progress" => show_progress = true,
            "--log-dir" => log_dir = Some(PathBuf::from(value())),
            "--log-fallback-dir" => log_fallback_dir = Some(PathBuf::from(value())),
            "--fullname" => fullname = value(),
            "--dpi" => {
                let dpi: u32 = value().parse().unwrap_or_else(|_| rasterize_usage());
                if !matches!(dpi, 200 | 300 | 400) {
                    rasterize_usage();
                }
                options.dpi = dpi;
            }
            "--workers" => {
                let workers: usize = value().parse().unwrap_or_else(|_| rasterize_usage());
                if !matches!(workers, 1 | 2 | 4) {
                    rasterize_usage();
                }
                options.workers = workers;
            }
            "--format" => {
                let format = value();
                if !matches!(format.as_str(), "png" | "tif") {
                    rasterize_usage();
                }
                options.format = format;
            }
            "--tiles" => {
                let tiles: u32 = value().parse().unwrap_or_else(|_| rasterize_usage());
                options.tile_size = Some(tiles);
            }
            "--version" | "-V" => {
                println!("{VERSION}");
                std::process::exit(0)
            }
            "-h" | "--help" => rasterize_usage(),
            other => {
                if other.starts_with("--") {
                    rasterize_usage()
                }
                inputs.push(PathBuf::from(other));
            }
        }
    }
    if inputs.is_empty() {
        rasterize_usage();
    }

    let mut results: Vec<String> = Vec::new();
    let mut failures: Vec<(String, String)> = Vec::new();
    let progress = ProgressEmitter {
        enabled: show_progress,
    };
    // 最適化と同じ処理ログ（Shift_JIS CSV）へ記録する。
    // rasterize は dpi が「解像度」そのものなので、そのまま dpi 列に入れる。
    let mut processing_log = ProcessingLog::new(
        log_dir,
        log_fallback_dir,
        output_dir.clone(),
        inputs[0].clone(),
        VERSION,
        &fullname,
        options.dpi,
        show_progress,
    );
    let total_files = inputs.len();
    processing_log.write_run_start(total_files);
    let run_started = Instant::now();
    for (index, source) in inputs.iter().enumerate() {
        let file_number = index + 1;
        let name = source
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        progress.emit(
            "file_start",
            &[("name", name.clone()), ("mode", "rasterize".to_string())],
            &[("file", file_number as i64), ("total_files", total_files as i64)],
        );
        let file_started = Instant::now();
        let progress_cb = std::sync::Mutex::new(|current: usize, total: usize| {
            let fraction = if total > 0 {
                current as f64 / total as f64
            } else {
                0.0
            };
            progress.emit(
                "progress",
                &[
                    ("name", name.clone()),
                    ("mode", "rasterize".to_string()),
                    (
                        "message",
                        if total > 0 {
                            format!("ページ {current}/{total} を画像化中")
                        } else {
                            "ページを画像化中".to_string()
                        },
                    ),
                ],
                &[
                    ("file", file_number as i64),
                    ("total_files", total_files as i64),
                    ("image", current as i64),
                    ("total_images", total as i64),
                    ("fraction", (fraction * 10000.0).round() as i64),
                ],
            );
        });
        let progress_cb = &progress_cb;
        match rasterize::rasterize_pdf(source, output_dir.as_deref(), &options, &move |c, t| {
            let callback = progress_cb.lock().unwrap_or_else(|e| e.into_inner());
            callback(c, t);
        }) {
            Ok(result) => {
                let elapsed = file_started.elapsed().as_secs_f64();
                // 画像化は「全ページを変換した」ので converted=pages、total_images=pages。
                // bytes_after は出力フォルダー合計ではなく 0（複数ファイル出力のため）。
                processing_log.write_file_row(
                    source,
                    "ok",
                    "",
                    result.pages,
                    result.pages,
                    0,
                    0,
                    0,
                    elapsed,
                );
                results.push(format!(
                    "{{\"input\": \"{}\", \"output_dir\": \"{}\", \"pages\": {}, \"format\": \"{}\", \
                     \"tile_size\": {}, \"workers\": {}, \"elapsed_sec\": {:.1}}}",
                    json_escape(&result.input.display().to_string()),
                    json_escape(&result.output_dir.display().to_string()),
                    result.pages,
                    json_escape(&result.format),
                    match result.tile_size {
                        Some(size) => size.to_string(),
                        None => "null".to_string(),
                    },
                    result.workers,
                    elapsed
                ));
                progress.emit(
                    "file_done",
                    &[("name", name.clone()), ("mode", "rasterize".to_string())],
                    &[("file", file_number as i64), ("total_files", total_files as i64)],
                );
            }
            Err(error) => {
                let elapsed = file_started.elapsed().as_secs_f64();
                processing_log.write_file_row(source, "error", &error, 0, 0, 0, 0, 0, elapsed);
                failures.push((source.display().to_string(), error));
            }
        }
    }
    processing_log.write_run_done(
        total_files,
        total_files - failures.len(),
        failures.len(),
        run_started.elapsed().as_secs_f64(),
        &failures,
    );

    let failure_json: Vec<String> = failures
        .iter()
        .map(|(input, error)| {
            format!(
                "{{\"input\": \"{}\", \"error\": \"{}\"}}",
                json_escape(input),
                json_escape(error)
            )
        })
        .collect();
    // Python版と同じく stdout は ASCII のみ（Windows PowerShell 5.1 の文字化け回避）。
    let payload = format!(
        "{{\"results\": [{}], \"failures\": [{}]}}",
        results.join(", "),
        failure_json.join(", ")
    );
    println!("{}", ascii_escape(&payload));
    if !failures.is_empty() {
        for (input, error) in &failures {
            eprintln!("エラー: {input}: {error}");
        }
        std::process::exit(1);
    }
}

/// 非ASCII文字を `\uXXXX` へ落として stdout を ASCII のみにする。
fn ascii_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if ch.is_ascii() {
            out.push(ch);
        } else {
            let mut buf = [0u16; 2];
            for unit in ch.encode_utf16(&mut buf) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

fn json_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

struct ProgressEmitter {
    enabled: bool,
}

impl ProgressEmitter {
    /// `{"type": event, "k": "v", ..., "n": 123, ...}` — the same shape cli.py emits.
    fn emit(&self, event: &str, strings: &[(&str, String)], numbers: &[(&str, i64)]) {
        if !self.enabled {
            return;
        }
        let mut line = format!("{{\"type\": \"{event}\"");
        for (key, value) in strings {
            line.push_str(&format!(", \"{key}\": \"{}\"", json_escape(value)));
        }
        for (key, value) in numbers {
            line.push_str(&format!(", \"{key}\": {value}"));
        }
        line.push('}');
        // stderr はパイプへリダイレクトされると行バッファーではなくブロック
        // バッファーになる。明示的に flush しないとイベントが 4KB 溜まるまで
        // GUI へ届かず、ゲージが固まって見える（実測で 0% のまま待たされた）。
        eprintln!("{line}");
        let _ = std::io::stderr().flush();
    }
}

fn main() {
    // このビルドは x86-64-v3 (AVX2/FMA) を前提とする。対応しないCPUでは
    // 不正命令で落ちる代わりに、ここで明示的に止める。
    if !std::arch::is_x86_feature_detected!("avx2") {
        eprintln!("エラー: このバイナリはAVX2(x86-64-v3)対応CPUが必要です");
        std::process::exit(1);
    }
    // サブコマンド: `dpo rasterize ...` は全ページ画像化（旧 Rasterize.exe 相当）。
    // 引数なしの従来動作は最適化のままなので gui.ps1 は無変更で済む。
    let raw: Vec<String> = std::env::args().skip(1).collect();
    if raw.first().map(String::as_str) == Some("rasterize") {
        run_rasterize(&raw[1..]);
        return;
    }
    // サブコマンド: `dpo diff A.pdf B.pdf` は画質比較（旧 tools/diff_render.py 相当）。
    if raw.first().map(String::as_str) == Some("diff") {
        run_diff(&raw[1..]);
        return;
    }
    let args = parse_args();
    if args.inputs.is_empty() {
        usage();
    }
    let progress = ProgressEmitter {
        enabled: args.progress,
    };
    let mut processing_log = ProcessingLog::new(
        args.log_dir.clone(),
        args.log_fallback_dir.clone(),
        args.output_dir.clone(),
        args.inputs[0].clone(),
        VERSION,
        &args.fullname,
        args.dpi,
        args.progress,
    );

    let total_files = args.inputs.len();
    processing_log.write_run_start(total_files);

    let started = Instant::now();
    let mut results: Vec<String> = Vec::new();
    let mut failures: Vec<(String, String)> = Vec::new();

    for (index, source) in args.inputs.iter().enumerate() {
        let file_number = index + 1;
        let name = source
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        progress.emit(
            "file_start",
            &[("name", name.clone())],
            &[("file", file_number as i64), ("total_files", total_files as i64)],
        );

        let file_started = Instant::now();
        let target = output_path(source, args.output_dir.as_deref());
        // 進捗はrayonのワーカースレッドから並行に飛んでくるので、
        // クロージャをMutexで包んでSyncにする（stderrへの書き込みも直列化される）。
        let progress_cb = std::sync::Mutex::new(|current: usize, total: usize| {
            let fraction = if total > 0 {
                current as f64 / total as f64
            } else {
                0.0
            };
            progress.emit(
                "progress",
                &[
                    ("name", name.clone()),
                    ("message", format!("画像 {current}/{total} を処理中")),
                ],
                &[
                    ("file", file_number as i64),
                    ("total_files", total_files as i64),
                    ("image", current as i64),
                    ("total_images", total as i64),
                    ("fraction", (fraction * 10000.0).round() as i64),
                ],
            );
        });
        let progress_cb = &progress_cb;

        match process_file(source, &args, &move |current, total| {
            let callback = progress_cb.lock().unwrap_or_else(|e| e.into_inner());
            callback(current, total);
        }) {
            Ok(stats) => {
                let elapsed = file_started.elapsed().as_secs_f64();
                results.push(format!(
                    "{{\"input\": \"{}\", \"output\": \"{}\", \"total_images\": {}, \
                     \"converted_images\": {}, \"skipped_small\": {}, \"skipped_inline\": 0, \
                     \"skipped_unsupported\": {}, \"bytes_before\": {}, \"bytes_after\": {}, \
                     \"metadata_stripped\": {}, \"warnings\": [{}]}}",
                    json_escape(&source.display().to_string()),
                    json_escape(&target.display().to_string()),
                    stats.total_images,
                    stats.converted,
                    stats.skipped_small,
                    stats.skipped_unsupported,
                    stats.bytes_before,
                    stats.bytes_after,
                    stats.metadata_stripped,
                    stats
                        .warnings
                        .iter()
                        .map(|warning| format!("\"{}\"", json_escape(warning)))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
                processing_log.write_file_row(
                    source,
                    "ok",
                    "",
                    stats.total_images,
                    stats.converted,
                    stats.skipped_small,
                    stats.skipped_unsupported,
                    stats.bytes_after,
                    elapsed,
                );
                progress.emit(
                    "file_done",
                    &[("name", name.clone())],
                    &[("file", file_number as i64), ("total_files", total_files as i64)],
                );
            }
            Err(error) => {
                let elapsed = file_started.elapsed().as_secs_f64();
                failures.push((source.display().to_string(), error.clone()));
                processing_log.write_file_row(source, "error", &error, 0, 0, 0, 0, 0, elapsed);
                progress.emit(
                    "file_error",
                    &[("name", name.clone()), ("error", error.clone())],
                    &[("file", file_number as i64)],
                );
            }
        }
    }

    processing_log.write_run_done(
        total_files,
        results.len(),
        failures.len(),
        started.elapsed().as_secs_f64(),
        &failures,
    );
    progress.emit(
        "all_done",
        &[],
        &[
            ("total_files", total_files as i64),
            ("failed", failures.len() as i64),
        ],
    );

    let failure_json: Vec<String> = failures
        .iter()
        .map(|(input, error)| {
            format!(
                "{{\"input\": \"{}\", \"error\": \"{}\"}}",
                json_escape(input),
                json_escape(error)
            )
        })
        .collect();
    println!(
        "{{\"results\": [{}], \"failures\": [{}]}}",
        results.join(", "),
        failure_json.join(", ")
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_g4_bytes(pixels: &[u8], width: usize, height: usize) -> Vec<u8> {
        let writer = VecWriter::with_capacity(width * height / 8 + 64);
        let mut encoder = Encoder::new(writer);
        let mut line = Vec::with_capacity(width);
        for y in 0..height {
            line.clear();
            line.extend(pixels[y * width..(y + 1) * width].iter().map(|&pixel| {
                if pixel == 0 { Color::Black } else { Color::White }
            }));
            encoder
                .encode_line(line.iter().copied(), width as u32)
                .expect("VecWriter is infallible");
        }
        encoder.finish().expect("VecWriter is infallible").finish()
    }

    #[test]
    fn packed_g4_matches_byte_pixel_stream() {
        let mut state = 0x6c29_0da4_5e81_b3f7u64;
        for (width, height) in [(1, 1), (63, 2), (64, 3), (65, 5), (200, 3)] {
            let words = (width + 63) / 64;
            let mut pixels = vec![1u8; width * height];
            let mut black_bits = vec![0u64; words * height];
            for y in 0..height {
                for x in 0..width {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    if state & 1 == 0 {
                        pixels[y * width + x] = 0;
                        black_bits[y * words + x / 64] |= 1u64 << (x % 64);
                    }
                }
            }
            assert_eq!(
                encode_g4(&black_bits, width, height),
                encode_g4_bytes(&pixels, width, height),
                "dimensions {width}x{height}"
            );
        }
    }

    fn xmp_stream() -> Object {
        let mut dict = Dictionary::new();
        dict.set("Type", Object::Name(b"Metadata".to_vec()));
        dict.set("Subtype", Object::Name(b"XML".to_vec()));
        Object::Stream(Stream::new(dict, b"<x:xmpmeta/>".to_vec()))
    }

    #[test]
    fn strip_metadata_removes_metadata_from_all_objects() {
        let root_id = (1, 0);
        let pages_id = (2, 0);
        let page_id = (3, 0);
        let contents_id = (4, 0);
        let catalog_meta_id = (10, 0);
        let page_meta_id = (11, 0);
        let nested_meta_id = (12, 0);
        let info_id = (13, 0);

        let mut doc = Document::with_version("1.3");

        let mut catalog = Dictionary::new();
        catalog.set("Type", Object::Name(b"Catalog".to_vec()));
        catalog.set("Pages", Object::Reference(pages_id));
        catalog.set("Metadata", Object::Reference(catalog_meta_id));
        let mut illustrator = Dictionary::new();
        illustrator.set("Metadata", Object::Reference(nested_meta_id));
        let mut piece_info = Dictionary::new();
        piece_info.set("Illustrator", Object::Dictionary(illustrator));
        catalog.set("PieceInfo", Object::Dictionary(piece_info));
        doc.objects.insert(root_id, Object::Dictionary(catalog));

        let mut pages = Dictionary::new();
        pages.set("Type", Object::Name(b"Pages".to_vec()));
        pages.set("Kids", Object::Array(vec![Object::Reference(page_id)]));
        pages.set("Count", Object::Integer(1));
        doc.objects.insert(pages_id, Object::Dictionary(pages));

        let mut page = Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", Object::Reference(pages_id));
        page.set("Contents", Object::Reference(contents_id));
        page.set("Metadata", Object::Reference(page_meta_id));
        doc.objects.insert(page_id, Object::Dictionary(page));

        doc.objects.insert(
            contents_id,
            Object::Stream(Stream::new(Dictionary::new(), Vec::new())),
        );
        doc.objects.insert(catalog_meta_id, xmp_stream());
        doc.objects.insert(page_meta_id, xmp_stream());
        doc.objects.insert(nested_meta_id, xmp_stream());

        let mut info = Dictionary::new();
        info.set(
            "Title",
            Object::String(b"test".to_vec(), lopdf::StringFormat::Literal),
        );
        doc.objects.insert(info_id, Object::Dictionary(info));

        doc.trailer.set("Root", Object::Reference(root_id));
        doc.trailer.set("Info", Object::Reference(info_id));
        doc.trailer.set(
            "ID",
            Object::Array(vec![
                Object::String(b"a".to_vec(), lopdf::StringFormat::Literal),
                Object::String(b"b".to_vec(), lopdf::StringFormat::Literal),
            ]),
        );

        assert!(strip_metadata(&mut doc));
        assert!(!strip_metadata(&mut doc), "二度目は変更なし");

        sweep_unreferenced(&mut doc);

        assert!(doc.get_object(catalog_meta_id).is_err());
        assert!(doc.get_object(page_meta_id).is_err());
        assert!(doc.get_object(nested_meta_id).is_err());
        assert!(doc.get_object(info_id).is_err());
        assert!(doc.get_object(contents_id).is_ok());
        assert!(doc.get_object(page_id).is_ok());
        assert!(doc.get_object(root_id).is_ok());
    }
}
