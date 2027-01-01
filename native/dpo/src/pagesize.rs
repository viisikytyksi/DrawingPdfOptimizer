//! Vector-preserving PDF page-size unification.
//!
//! All pages are rescaled (uniformly, centred) into a common target
//! size by wrapping their content streams in a `q ... cm ... Q`
//! transform, instead of rasterising. `/MediaBox` is rewritten to the
//! target box, other page boxes are removed so they cannot clip the
//! new `/MediaBox`, and annotation `/Rect`s are transformed by the
//! same scale/translation, so vector content, text and annotations
//! stay crisp and in place.

use std::collections::BTreeMap;

use lopdf::{Dictionary, Document, Object, ObjectId, Stream};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageSizeTarget {
    None,
    A4,
    A3,
    A2,
    Auto,
}

impl PageSizeTarget {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "none" => Some(Self::None),
            "a4" => Some(Self::A4),
            "a3" => Some(Self::A3),
            "a2" => Some(Self::A2),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }

    /// Fixed ISO dimensions as `(short_pt, long_pt)`, or `None` for
    /// `None` / `Auto`.
    fn fixed_size(self) -> Option<(f64, f64)> {
        match self {
            Self::A4 => Some((595.28, 841.89)),
            Self::A3 => Some((841.89, 1190.55)),
            Self::A2 => Some((1190.55, 1683.78)),
            Self::None | Self::Auto => None,
        }
    }
}

/// Dereference `obj` if it is a reference; otherwise return it as-is.
fn deref<'a>(doc: &'a Document, obj: &'a Object) -> Option<&'a Object> {
    match obj {
        Object::Reference(id) => doc.get_object(*id).ok(),
        _ => Some(obj),
    }
}

/// Parse a 4-number array object into `[x0, y0, x1, y1]`, normalising
/// so `x0 <= x1` and `y0 <= y1`. Elements may be `Object::Integer` or
/// `Object::Real` (handled by `as_float`).
fn parse_box(obj: &Object) -> Option<[f64; 4]> {
    let arr = obj.as_array().ok()?;
    if arr.len() != 4 {
        return None;
    }
    let mut vals = [0.0f64; 4];
    for (i, v) in arr.iter().enumerate() {
        vals[i] = v.as_float().ok()? as f64;
    }
    Some([
        vals[0].min(vals[2]),
        vals[1].min(vals[3]),
        vals[0].max(vals[2]),
        vals[1].max(vals[3]),
    ])
}

/// Look up `key` (a box) walking from `page_id` up the `/Parent`
/// chain, returning the first parseable 4-number array found. The
/// value itself may be an indirect `Object::Reference`.
fn lookup_box_in_chain(doc: &Document, page_id: ObjectId, key: &[u8]) -> Option<[f64; 4]> {
    let mut current = Some(page_id);
    let mut guard = 0;
    while let Some(id) = current {
        guard += 1;
        if guard > 512 {
            return None;
        }
        let dict = match doc.get_object(id).ok().and_then(|o| o.as_dict().ok()) {
            Some(d) => d,
            None => return None,
        };
        if let Ok(obj) = dict.get(key) {
            if let Some(resolved) = deref(doc, obj) {
                if let Some(parsed) = parse_box(resolved) {
                    return Some(parsed);
                }
            }
        }
        current = dict
            .get(b"Parent")
            .ok()
            .and_then(|o| o.as_reference().ok());
    }
    None
}

/// Effective page box: `/CropBox` if present (on the page or inherited),
/// else `/MediaBox` from the page or an ancestor `/Parent`.
fn effective_box(doc: &Document, page_id: ObjectId) -> Option<[f64; 4]> {
    lookup_box_in_chain(doc, page_id, b"CropBox")
        .or_else(|| lookup_box_in_chain(doc, page_id, b"MediaBox"))
}

/// Effective `/Rotate`: from the page or an ancestor `/Parent`,
/// normalised to `((rot % 360) + 360) % 360`.
fn effective_rotate(doc: &Document, page_id: ObjectId) -> i64 {
    let mut current = Some(page_id);
    let mut guard = 0;
    while let Some(id) = current {
        guard += 1;
        if guard > 512 {
            break;
        }
        let dict = match doc.get_object(id).ok().and_then(|o| o.as_dict().ok()) {
            Some(d) => d,
            None => break,
        };
        if let Ok(obj) = dict.get(b"Rotate") {
            if let Some(resolved) = deref(doc, obj) {
                if let Ok(v) = resolved.as_float() {
                    return ((v as i64 % 360) + 360) % 360;
                }
            }
        }
        current = dict
            .get(b"Parent")
            .ok()
            .and_then(|o| o.as_reference().ok());
    }
    0
}

/// Build a `[0.0, 0.0, w, h]` box array as `Object::Real` values.
fn box_object(w: f64, h: f64) -> Object {
    Object::Array(vec![
        Object::Real(0.0),
        Object::Real(0.0),
        Object::Real(w as f32),
        Object::Real(h as f32),
    ])
}

/// Transform a `/Rect` array in-place by scale `s` and translation
/// `(tx, ty)`. Malformed rects are left untouched.
fn transform_rect(dict: &mut Dictionary, s: f64, tx: f64, ty: f64) {
    let Ok(obj) = dict.get_mut(b"Rect") else {
        return;
    };
    let Ok(arr) = obj.as_array_mut() else {
        return;
    };
    if arr.len() != 4 {
        return;
    }
    let mut vals = [0.0f64; 4];
    for (i, v) in arr.iter().enumerate() {
        match v.as_float() {
            Ok(f) => vals[i] = f as f64,
            Err(_) => return,
        }
    }
    let transformed = [
        vals[0] * s + tx,
        vals[1] * s + ty,
        vals[2] * s + tx,
        vals[3] * s + ty,
    ];
    for (slot, v) in arr.iter_mut().zip(transformed.iter()) {
        *slot = Object::Real(*v as f32);
    }
}

/// Where inline annotation dictionaries live, for later mutation.
#[derive(Clone, Copy, Debug)]
enum AnnotsLocation {
    /// Inline array directly on the page dictionary.
    Page,
    /// Indirect array object.
    Indirect(ObjectId),
}

struct AnnotsSnapshot {
    location: AnnotsLocation,
    inline_indices: Vec<usize>,
    indirect_ids: Vec<ObjectId>,
}

/// Snapshot the `/Annots` structure of a page (only the page dict
/// itself, not inherited) without mutating anything.
fn snapshot_annots(doc: &Document, page_id: ObjectId) -> Option<AnnotsSnapshot> {
    let page = doc.get_dictionary(page_id).ok()?;
    let annots = page.get(b"Annots").ok()?.clone();

    let collect = |arr: &[Object], location: AnnotsLocation| {
        let mut snap = AnnotsSnapshot {
            location,
            inline_indices: Vec::new(),
            indirect_ids: Vec::new(),
        };
        for (i, entry) in arr.iter().enumerate() {
            match entry {
                Object::Reference(id) => snap.indirect_ids.push(*id),
                Object::Dictionary(_) => snap.inline_indices.push(i),
                _ => {}
            }
        }
        snap
    };

    match annots {
        Object::Array(arr) => Some(collect(&arr, AnnotsLocation::Page)),
        Object::Reference(id) => {
            let resolved = doc.get_object(id).ok()?;
            match resolved.as_array() {
                Ok(arr) => Some(collect(arr, AnnotsLocation::Indirect(id))),
                Err(_) => None,
            }
        }
        _ => None,
    }
}

/// Apply the scale/translation to every annotation dictionary found
/// in the snapshot.
fn transform_annots(
    doc: &mut Document,
    page_id: ObjectId,
    snap: &AnnotsSnapshot,
    s: f64,
    tx: f64,
    ty: f64,
) {
    // Indirect annotation dictionaries.
    for annot_id in &snap.indirect_ids {
        if let Ok(dict) = doc.get_dictionary_mut(*annot_id) {
            transform_rect(dict, s, tx, ty);
        }
    }
    // Inline annotation dictionaries.
    if snap.inline_indices.is_empty() {
        return;
    }
    match snap.location {
        AnnotsLocation::Page => {
            if let Ok(page) = doc.get_dictionary_mut(page_id) {
                if let Ok(Object::Array(arr)) = page.get_mut(b"Annots") {
                    for &idx in &snap.inline_indices {
                        if let Some(Object::Dictionary(dict)) = arr.get_mut(idx) {
                            transform_rect(dict, s, tx, ty);
                        }
                    }
                }
            }
        }
        AnnotsLocation::Indirect(arr_id) => {
            if let Ok(obj) = doc.get_object_mut(arr_id) {
                if let Ok(arr) = obj.as_array_mut() {
                    for &idx in &snap.inline_indices {
                        if let Some(Object::Dictionary(dict)) = arr.get_mut(idx) {
                            transform_rect(dict, s, tx, ty);
                        }
                    }
                }
            }
        }
    }
}

/// Resolve the target `(short_pt, long_pt)` for `Auto` by bucketing
/// every page's effective box (rounded to the nearest 5 pt) and
/// taking the most frequent bucket's average. Ties are broken by
/// larger area. Returns `None` when there is nothing to measure.
fn auto_target(doc: &Document, page_ids: &[ObjectId]) -> Option<(f64, f64)> {
    // bucket -> (count, sum_short, sum_long)
    let mut buckets: BTreeMap<(i64, i64), (usize, f64, f64)> = BTreeMap::new();
    for &page_id in page_ids {
        let Some([x0, y0, x1, y1]) = effective_box(doc, page_id) else {
            continue;
        };
        let w = x1 - x0;
        let h = y1 - y0;
        if w <= 0.0 || h <= 0.0 {
            continue;
        }
        let short = w.min(h);
        let long = w.max(h);
        let key = (
            ((short / 5.0).round() as i64) * 5,
            ((long / 5.0).round() as i64) * 5,
        );
        let entry = buckets.entry(key).or_insert((0, 0.0, 0.0));
        entry.0 += 1;
        entry.1 += short;
        entry.2 += long;
    }

    let mut best: Option<(usize, f64, f64, f64)> = None; // (count, sum_short, sum_long, avg_area)
    for (_key, (count, sum_short, sum_long)) in buckets {
        if count == 0 {
            continue;
        }
        let avg_area = (sum_short / count as f64) * (sum_long / count as f64);
        let replace = match &best {
            None => true,
            Some((best_count, _, _, best_area)) => {
                count > *best_count || (count == *best_count && avg_area > *best_area)
            }
        };
        if replace {
            best = Some((count, sum_short, sum_long, avg_area));
        }
    }
    let (count, sum_short, sum_long, _) = best?;
    Some((sum_short / count as f64, sum_long / count as f64))
}

/// Unify all pages of `doc` to the target size, preserving vector
/// content via a content-stream `cm` transform. Returns the number
/// of pages that were resized.
pub fn unify_page_sizes(doc: &mut Document, target: PageSizeTarget) -> Result<usize, String> {
    if target == PageSizeTarget::None {
        return Ok(0);
    }

    let page_ids: Vec<ObjectId> = doc.get_pages().values().copied().collect();
    if page_ids.is_empty() {
        return Ok(0);
    }

    let (target_short, target_long) = match target.fixed_size() {
        Some(size) => size,
        None => match auto_target(doc, &page_ids) {
            Some(size) => size,
            None => return Ok(0),
        },
    };

    let mut resized = 0usize;

    for page_id in page_ids {
        let Some([x0, y0, x1, y1]) = effective_box(doc, page_id) else {
            continue;
        };
        let raw_w = x1 - x0;
        let raw_h = y1 - y0;
        if raw_w <= 0.0 || raw_h <= 0.0 {
            continue;
        }

        let rotate = effective_rotate(doc, page_id);

        // Visual dimensions (what the viewer sees, after /Rotate).
        let (vis_w, vis_h) = if rotate == 90 || rotate == 270 {
            (raw_h, raw_w)
        } else {
            (raw_w, raw_h)
        };

        // Target visual dimensions preserve visual orientation.
        let (t_vis_w, t_vis_h) = if vis_w >= vis_h {
            (target_long, target_short)
        } else {
            (target_short, target_long)
        };

        // New unrotated raw dimensions, keeping /Rotate as-is.
        let (new_raw_w, new_raw_h) = if rotate == 90 || rotate == 270 {
            (t_vis_h, t_vis_w)
        } else {
            (t_vis_w, t_vis_h)
        };

        // Tolerance check: already the target size (and origin at 0).
        if new_raw_w > 0.0
            && new_raw_h > 0.0
            && ((raw_w - new_raw_w).abs() / new_raw_w <= 0.01)
            && ((raw_h - new_raw_h).abs() / new_raw_h <= 0.01)
            && x0.abs() <= 1.0
            && y0.abs() <= 1.0
        {
            continue;
        }

        let s = (new_raw_w / raw_w).min(new_raw_h / raw_h);
        let tx = (new_raw_w - raw_w * s) * 0.5 - x0 * s;
        let ty = (new_raw_h - raw_h * s) * 0.5 - y0 * s;

        // Snapshot everything that needs the immutable view first.
        let contents_snapshot = doc
            .get_dictionary(page_id)
            .ok()
            .and_then(|d| d.get(b"Contents").ok().cloned());
        let annots_snapshot = snapshot_annots(doc, page_id);

        let needs_wrap = matches!(
            contents_snapshot,
            Some(Object::Reference(_)) | Some(Object::Array(_)) | Some(Object::Stream(_))
        );

        // A direct-stream /Contents is cloned into its own object so
        // it can be wrapped like a reference.
        let direct_stream_id = match &contents_snapshot {
            Some(Object::Stream(stream)) if needs_wrap => {
                Some(doc.add_object(Object::Stream(stream.clone())))
            }
            _ => None,
        };

        let (prefix_id, suffix_id) = if needs_wrap {
            let prefix_id = doc.add_object(Object::Stream(Stream::new(
                Dictionary::new(),
                format!("q\n{s:.6} 0 0 {s:.6} {tx:.6} {ty:.6} cm\n").into_bytes(),
            )));
            let suffix_id = doc.add_object(Object::Stream(Stream::new(
                Dictionary::new(),
                b"\nQ\n".to_vec(),
            )));
            (Some(prefix_id), Some(suffix_id))
        } else {
            (None, None)
        };

        {
            let page = doc
                .get_dictionary_mut(page_id)
                .map_err(|e| format!("page {page_id:?}: {e}"))?;

            if let (Some(prefix_id), Some(suffix_id)) = (prefix_id, suffix_id) {
                match contents_snapshot {
                    Some(Object::Reference(cid)) => {
                        page.set(
                            "Contents",
                            Object::Array(vec![
                                Object::Reference(prefix_id),
                                Object::Reference(cid),
                                Object::Reference(suffix_id),
                            ]),
                        );
                    }
                    Some(Object::Array(mut arr)) => {
                        arr.insert(0, Object::Reference(prefix_id));
                        arr.push(Object::Reference(suffix_id));
                        page.set("Contents", Object::Array(arr));
                    }
                    Some(Object::Stream(_)) => {
                        if let Some(orig_id) = direct_stream_id {
                            page.set(
                                "Contents",
                                Object::Array(vec![
                                    Object::Reference(prefix_id),
                                    Object::Reference(orig_id),
                                    Object::Reference(suffix_id),
                                ]),
                            );
                        }
                    }
                    _ => {}
                }
            }

            page.set("MediaBox", box_object(new_raw_w, new_raw_h));
            // Remove other boxes so they cannot clip the new MediaBox.
            for key in ["CropBox", "BleedBox", "TrimBox", "ArtBox"] {
                let _ = page.remove(key.as_bytes());
            }
        } // End the mutable borrow of the page dict before touching
          // annotation objects (which may live in the same document).

        if let Some(snap) = annots_snapshot {
            transform_annots(doc, page_id, &snap, s, tx, ty);
        }

        resized += 1;
    }

    Ok(resized)
}

#[cfg(test)]
mod tests {
    use super::*;

    const A2_PORTRAIT: [f64; 4] = [0.0, 0.0, 1190.55, 1683.78];
    const A2_LANDSCAPE: [f64; 4] = [0.0, 0.0, 1683.78, 1190.55];
    const A3_PORTRAIT: [f64; 4] = [0.0, 0.0, 841.89, 1190.55];
    const A3_LANDSCAPE: [f64; 4] = [0.0, 0.0, 1190.55, 841.89];
    const A4_PORTRAIT: [f64; 4] = [0.0, 0.0, 595.28, 841.89];
    const A4_LANDSCAPE: [f64; 4] = [0.0, 0.0, 841.89, 595.28];

    fn box_array(b: [f64; 4]) -> Object {
        Object::Array(b.iter().map(|v| Object::Real(*v as f32)).collect())
    }

    fn mediabox_of(doc: &Document, page_id: ObjectId) -> Vec<f32> {
        doc.get_dictionary(page_id)
            .expect("page dict")
            .get(b"MediaBox")
            .expect("MediaBox")
            .as_array()
            .expect("MediaBox array")
            .iter()
            .map(|v| v.as_float().expect("number"))
            .collect()
    }

    fn assert_box_approx(actual: &[f32], expected: [f64; 4], eps: f32) {
        assert_eq!(actual.len(), 4, "box length");
        for (a, e) in actual.iter().zip(expected.iter()) {
            assert!(
                (*a as f64 - *e).abs() <= eps as f64,
                "box {actual:?} != {expected:?} (eps {eps})"
            );
        }
    }

    struct BuiltDoc {
        doc: Document,
        page_ids: Vec<ObjectId>,
        contents_ids: Vec<ObjectId>,
        annot_id: Option<ObjectId>,
    }

    /// Build a document from `(mediabox, rotate, with_annot)` specs.
    /// All pages share a single annotation object when any spec asks
    /// for one (sufficient for the scaling assertions).
    fn build_doc(specs: &[([f64; 4], i64, bool)]) -> BuiltDoc {
        let mut doc = Document::with_version("1.7");

        let contents_ids: Vec<ObjectId> = specs
            .iter()
            .map(|_| {
                doc.add_object(Object::Stream(Stream::new(
                    Dictionary::new(),
                    b"0 0 10 10 re f".to_vec(),
                )))
            })
            .collect();

        let annot_id = if specs.iter().any(|s| s.2) {
            let mut annot = Dictionary::new();
            annot.set("Type", Object::Name(b"Annot".to_vec()));
            annot.set("Subtype", Object::Name(b"Square".to_vec()));
            annot.set("Rect", box_array([100.0, 100.0, 200.0, 200.0]));
            Some(doc.add_object(Object::Dictionary(annot)))
        } else {
            None
        };

        let pages_id = doc.new_object_id();
        let catalog_id = doc.new_object_id();

        let mut page_ids = Vec::new();
        for (i, (mediabox, rotate, with_annot)) in specs.iter().enumerate() {
            let mut page = Dictionary::new();
            page.set("Type", Object::Name(b"Page".to_vec()));
            page.set("Parent", Object::Reference(pages_id));
            page.set("MediaBox", box_array(*mediabox));
            page.set("Rotate", Object::Integer(*rotate));
            page.set("Contents", Object::Reference(contents_ids[i]));
            if *with_annot {
                if let Some(aid) = annot_id {
                    page.set("Annots", Object::Array(vec![Object::Reference(aid)]));
                }
            }
            page_ids.push(doc.add_object(Object::Dictionary(page)));
        }

        let mut pages = Dictionary::new();
        pages.set("Type", Object::Name(b"Pages".to_vec()));
        pages.set(
            "Kids",
            Object::Array(page_ids.iter().map(|id| Object::Reference(*id)).collect()),
        );
        pages.set("Count", Object::Integer(page_ids.len() as i64));
        doc.set_object(pages_id, Object::Dictionary(pages));

        let mut catalog = Dictionary::new();
        catalog.set("Type", Object::Name(b"Catalog".to_vec()));
        catalog.set("Pages", Object::Reference(pages_id));
        doc.set_object(catalog_id, Object::Dictionary(catalog));
        doc.trailer.set("Root", Object::Reference(catalog_id));

        BuiltDoc {
            doc,
            page_ids,
            contents_ids,
            annot_id,
        }
    }

    #[test]
    fn parse_is_case_insensitive() {
        assert_eq!(PageSizeTarget::parse("none"), Some(PageSizeTarget::None));
        assert_eq!(PageSizeTarget::parse("A3"), Some(PageSizeTarget::A3));
        assert_eq!(PageSizeTarget::parse("a4"), Some(PageSizeTarget::A4));
        assert_eq!(PageSizeTarget::parse("A2"), Some(PageSizeTarget::A2));
        assert_eq!(PageSizeTarget::parse("Auto"), Some(PageSizeTarget::Auto));
        assert_eq!(PageSizeTarget::parse("letter"), None);
        assert_eq!(PageSizeTarget::parse(""), None);
    }

    #[test]
    fn none_target_is_noop() {
        let mut built = build_doc(&[(A2_LANDSCAPE, 90, false)]);
        assert_eq!(unify_page_sizes(&mut built.doc, PageSizeTarget::None), Ok(0));
        assert_box_approx(&mediabox_of(&built.doc, built.page_ids[0]), A2_LANDSCAPE, 0.01);
    }

    #[test]
    fn unify_mixed_a2_rotate0_and_a3_rotate90_to_a3() {
        // Page 1: A2 portrait, Rotate=0 -> becomes A3 portrait.
        // Page 2: A3 landscape, Rotate=90 -> visual portrait A3,
        // already the target, so it is skipped.
        let mut built = build_doc(&[
            (A2_PORTRAIT, 0, false),
            (A3_LANDSCAPE, 90, false),
        ]);
        let resized = unify_page_sizes(&mut built.doc, PageSizeTarget::A3).expect("unify");
        assert_eq!(resized, 1, "only the A2 page should be resized");

        assert_box_approx(&mediabox_of(&built.doc, built.page_ids[0]), A3_PORTRAIT, 0.01);
        assert_box_approx(&mediabox_of(&built.doc, built.page_ids[1]), A3_LANDSCAPE, 0.01);

        // The A3 page's /Contents was not wrapped.
        let page2 = built.doc.get_dictionary(built.page_ids[1]).unwrap();
        assert_eq!(
            page2.get(b"Contents").unwrap(),
            &Object::Reference(built.contents_ids[1]),
            "already-A3 page must be untouched"
        );

        // The A2 page's /Contents is now [prefix, original, suffix].
        let page1 = built.doc.get_dictionary(built.page_ids[0]).unwrap();
        let contents = page1.get(b"Contents").unwrap().as_array().unwrap();
        assert_eq!(contents.len(), 3, "wrapped contents: {contents:?}");
        assert_eq!(contents[1], Object::Reference(built.contents_ids[0]));

        let prefix = built
            .doc
            .get_object(contents[0].as_reference().unwrap())
            .unwrap()
            .as_stream()
            .unwrap()
            .content
            .clone();
        let prefix_text = String::from_utf8(prefix).expect("prefix utf8");
        assert!(prefix_text.starts_with("q\n"), "prefix: {prefix_text:?}");
        assert!(prefix_text.contains(" cm\n"), "prefix: {prefix_text:?}");
        // Scale is 841.89/1190.55 == 1190.55/1683.78 ~= 0.70707.
        assert!(prefix_text.contains("0.707070"), "prefix: {prefix_text:?}");

        let suffix = built
            .doc
            .get_object(contents[2].as_reference().unwrap())
            .unwrap()
            .as_stream()
            .unwrap()
            .content
            .clone();
        assert_eq!(suffix, b"\nQ\n".to_vec());
    }

    #[test]
    fn unify_rotated_portrait_to_landscape_visual() {
        // A2 portrait with Rotate=90 has a landscape visual size.
        // The target visual size is landscape A3 (1190.55 x 841.89),
        // so the new *unrotated* raw box (Rotate kept) is portrait
        // A3 (841.89 x 1190.55) -- the swap is applied twice.
        let mut built = build_doc(&[(A2_PORTRAIT, 90, false)]);
        assert_eq!(unify_page_sizes(&mut built.doc, PageSizeTarget::A3), Ok(1));
        assert_box_approx(&mediabox_of(&built.doc, built.page_ids[0]), A3_PORTRAIT, 0.01);
    }

    #[test]
    fn unify_portrait_a2_to_a4() {
        let mut built = build_doc(&[(A2_PORTRAIT, 0, false)]);
        assert_eq!(unify_page_sizes(&mut built.doc, PageSizeTarget::A4), Ok(1));
        assert_box_approx(&mediabox_of(&built.doc, built.page_ids[0]), A4_PORTRAIT, 0.01);
    }

    #[test]
    fn auto_picks_majority_size() {
        // Two A4 portrait pages and one A3 portrait page: Auto
        // should pick A4, resizing only the A3 page.
        let mut built = build_doc(&[
            (A4_PORTRAIT, 0, false),
            (A4_PORTRAIT, 0, false),
            (A3_PORTRAIT, 0, false),
        ]);
        let resized = unify_page_sizes(&mut built.doc, PageSizeTarget::Auto).expect("auto");
        assert_eq!(resized, 1);
        for &page_id in &built.page_ids {
            assert_box_approx(&mediabox_of(&built.doc, page_id), A4_PORTRAIT, 0.01);
        }
    }

    #[test]
    fn auto_tie_breaks_by_larger_area() {
        // One A4 and one A3: counts tie, so the larger (A3) wins.
        let mut built = build_doc(&[(A4_PORTRAIT, 0, false), (A3_PORTRAIT, 0, false)]);
        let resized = unify_page_sizes(&mut built.doc, PageSizeTarget::Auto).expect("auto");
        assert_eq!(resized, 1);
        for &page_id in &built.page_ids {
            assert_box_approx(&mediabox_of(&built.doc, page_id), A3_PORTRAIT, 0.01);
        }
    }

    #[test]
    fn annotation_rect_is_scaled() {
        // A2 portrait -> A4 portrait is a ~0.5 scale, translation ~0.
        let mut built = build_doc(&[(A2_PORTRAIT, 0, true)]);
        assert_eq!(unify_page_sizes(&mut built.doc, PageSizeTarget::A4), Ok(1));
        let annot_id = built.annot_id.expect("annot");
        let annot = built.doc.get_dictionary(annot_id).unwrap();
        let rect = annot.get(b"Rect").unwrap().as_array().unwrap();
        let vals: Vec<f32> = rect.iter().map(|v| v.as_float().unwrap()).collect();
        assert!((vals[0] - 50.0).abs() < 0.5, "rect {vals:?}");
        assert!((vals[1] - 50.0).abs() < 0.5, "rect {vals:?}");
        assert!((vals[2] - 100.0).abs() < 0.5, "rect {vals:?}");
        assert!((vals[3] - 100.0).abs() < 0.5, "rect {vals:?}");
    }

    #[test]
    fn annotation_rect_is_scaled_via_indirect_annots_array() {
        // /Annots as an indirect Reference to an Array of annot refs.
        let mut doc = Document::with_version("1.7");
        let contents_id = doc.add_object(Object::Stream(Stream::new(
            Dictionary::new(),
            b"0 0 10 10 re f".to_vec(),
        )));
        let mut annot = Dictionary::new();
        annot.set("Type", Object::Name(b"Annot".to_vec()));
        annot.set("Subtype", Object::Name(b"Square".to_vec()));
        annot.set("Rect", box_array([100.0, 100.0, 200.0, 200.0]));
        let annot_id = doc.add_object(Object::Dictionary(annot));
        let annots_id = doc.add_object(Object::Array(vec![Object::Reference(annot_id)]));

        let pages_id = doc.new_object_id();
        let catalog_id = doc.new_object_id();
        let mut page = Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", Object::Reference(pages_id));
        page.set("MediaBox", box_array(A2_PORTRAIT));
        page.set("Rotate", Object::Integer(0));
        page.set("Contents", Object::Reference(contents_id));
        page.set("Annots", Object::Reference(annots_id));
        let page_id = doc.add_object(Object::Dictionary(page));

        let mut pages = Dictionary::new();
        pages.set("Type", Object::Name(b"Pages".to_vec()));
        pages.set("Kids", Object::Array(vec![Object::Reference(page_id)]));
        pages.set("Count", Object::Integer(1));
        doc.set_object(pages_id, Object::Dictionary(pages));
        let mut catalog = Dictionary::new();
        catalog.set("Type", Object::Name(b"Catalog".to_vec()));
        catalog.set("Pages", Object::Reference(pages_id));
        doc.set_object(catalog_id, Object::Dictionary(catalog));
        doc.trailer.set("Root", Object::Reference(catalog_id));

        assert_eq!(unify_page_sizes(&mut doc, PageSizeTarget::A4), Ok(1));
        let annot = doc.get_dictionary(annot_id).unwrap();
        let rect = annot.get(b"Rect").unwrap().as_array().unwrap();
        let vals: Vec<f32> = rect.iter().map(|v| v.as_float().unwrap()).collect();
        assert!((vals[0] - 50.0).abs() < 0.5, "rect {vals:?}");
        assert!((vals[2] - 100.0).abs() < 0.5, "rect {vals:?}");
    }

    #[test]
    fn cropbox_is_removed_and_integer_box_is_handled() {
        // Page with an Integer MediaBox and a CropBox: the CropBox
        // is the source box, and after resizing it must be gone.
        let mut doc = Document::with_version("1.7");
        let contents_id = doc.add_object(Object::Stream(Stream::new(
            Dictionary::new(),
            b"0 0 10 10 re f".to_vec(),
        )));
        let pages_id = doc.new_object_id();
        let catalog_id = doc.new_object_id();
        let mut page = Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", Object::Reference(pages_id));
        page.set(
            "MediaBox",
            Object::Array(vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(1191),
                Object::Integer(1684),
            ]),
        );
        page.set(
            "CropBox",
            Object::Array(vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(1191),
                Object::Integer(1684),
            ]),
        );
        page.set("Contents", Object::Reference(contents_id));
        let page_id = doc.add_object(Object::Dictionary(page));

        let mut pages = Dictionary::new();
        pages.set("Type", Object::Name(b"Pages".to_vec()));
        pages.set("Kids", Object::Array(vec![Object::Reference(page_id)]));
        pages.set("Count", Object::Integer(1));
        doc.set_object(pages_id, Object::Dictionary(pages));
        let mut catalog = Dictionary::new();
        catalog.set("Type", Object::Name(b"Catalog".to_vec()));
        catalog.set("Pages", Object::Reference(pages_id));
        doc.set_object(catalog_id, Object::Dictionary(catalog));
        doc.trailer.set("Root", Object::Reference(catalog_id));

        assert_eq!(unify_page_sizes(&mut doc, PageSizeTarget::A4), Ok(1));
        let page = doc.get_dictionary(page_id).unwrap();
        assert!(page.get(b"CropBox").is_err(), "CropBox must be removed");
        assert_box_approx(&mediabox_of(&doc, page_id), A4_PORTRAIT, 0.01);
    }

    #[test]
    fn inherited_mediabox_from_parent_is_used() {
        // Page has no MediaBox; the /Pages node supplies it.
        let mut doc = Document::with_version("1.7");
        let contents_id = doc.add_object(Object::Stream(Stream::new(
            Dictionary::new(),
            b"0 0 10 10 re f".to_vec(),
        )));
        let pages_id = doc.new_object_id();
        let catalog_id = doc.new_object_id();
        let mut page = Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", Object::Reference(pages_id));
        page.set("Contents", Object::Reference(contents_id));
        let page_id = doc.add_object(Object::Dictionary(page));

        let mut pages = Dictionary::new();
        pages.set("Type", Object::Name(b"Pages".to_vec()));
        pages.set("Kids", Object::Array(vec![Object::Reference(page_id)]));
        pages.set("Count", Object::Integer(1));
        pages.set("MediaBox", box_array(A2_PORTRAIT));
        doc.set_object(pages_id, Object::Dictionary(pages));
        let mut catalog = Dictionary::new();
        catalog.set("Type", Object::Name(b"Catalog".to_vec()));
        catalog.set("Pages", Object::Reference(pages_id));
        doc.set_object(catalog_id, Object::Dictionary(catalog));
        doc.trailer.set("Root", Object::Reference(catalog_id));

        assert_eq!(unify_page_sizes(&mut doc, PageSizeTarget::A4), Ok(1));
        assert_box_approx(&mediabox_of(&doc, page_id), A4_PORTRAIT, 0.01);
    }

    #[test]
    fn contents_array_is_wrapped() {
        // /Contents as an inline Array of two streams.
        let mut built = build_doc(&[(A2_PORTRAIT, 0, false)]);
        let extra_id = built.doc.add_object(Object::Stream(Stream::new(
            Dictionary::new(),
            b"10 10 10 10 re f".to_vec(),
        )));
        {
            let page = built.doc.get_dictionary_mut(built.page_ids[0]).unwrap();
            page.set(
                "Contents",
                Object::Array(vec![
                    Object::Reference(built.contents_ids[0]),
                    Object::Reference(extra_id),
                ]),
            );
        }
        assert_eq!(unify_page_sizes(&mut built.doc, PageSizeTarget::A4), Ok(1));
        let page = built.doc.get_dictionary(built.page_ids[0]).unwrap();
        let contents = page.get(b"Contents").unwrap().as_array().unwrap();
        assert_eq!(contents.len(), 4, "wrapped contents: {contents:?}");
        assert_eq!(contents[1], Object::Reference(built.contents_ids[0]));
        assert_eq!(contents[2], Object::Reference(extra_id));
    }

    #[test]
    fn landscape_a4_target_keeps_landscape() {
        let mut built = build_doc(&[(A2_LANDSCAPE, 0, false)]);
        assert_eq!(unify_page_sizes(&mut built.doc, PageSizeTarget::A4), Ok(1));
        assert_box_approx(&mediabox_of(&built.doc, built.page_ids[0]), A4_LANDSCAPE, 0.01);
    }
}
