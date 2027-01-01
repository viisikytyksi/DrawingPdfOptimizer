//! PDF object-graph operations: image collection, signature detection,
//! metadata stripping, unreferenced-object sweeping and image deduplication.

use std::collections::HashMap;

use lopdf::{Dictionary, Document, Object, ObjectId};

use crate::decode;

#[derive(Clone, Copy, Debug)]
pub struct ImageRef {
    pub id: ObjectId,
    pub width: u32,
    pub height: u32,
    pub one_bit: bool,
    pub has_smask: bool,
    pub raw_len: usize,
}
pub fn resolve_resources(doc: &Document, page_id: ObjectId) -> Result<Option<Dictionary>, String> {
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

fn resolve_dict(doc: &Document, obj: &Object) -> Option<Dictionary> {
    match obj {
        Object::Reference(id) => match doc.get_object(*id) {
            Ok(Object::Dictionary(dict)) => Some(dict.clone()),
            _ => None,
        },
        Object::Dictionary(dict) => Some(dict.clone()),
        _ => None,
    }
}

fn collect_from_xobjects(
    doc: &Document,
    xobjects: &Dictionary,
    seen: &mut std::collections::HashSet<ObjectId>,
    visited_forms: &mut std::collections::HashSet<ObjectId>,
    out: &mut Vec<ImageRef>,
) {
    for (_name, value) in xobjects.iter() {
        let Object::Reference(id) = value else { continue };
        let Ok(Object::Stream(stream)) = doc.get_object(*id) else {
            continue;
        };
        let subtype = stream
            .dict
            .get(b"Subtype")
            .and_then(Object::as_name)
            .unwrap_or(b"");
        if subtype == b"Form" {
            if !visited_forms.insert(*id) {
                continue;
            }
            if let Ok(resources_obj) = stream.dict.get(b"Resources") {
                if let Some(resources) = resolve_dict(doc, resources_obj) {
                    if let Ok(xo_obj) = resources.get(b"XObject") {
                        if let Some(xo_dict) = resolve_dict(doc, xo_obj) {
                            collect_from_xobjects(doc, &xo_dict, seen, visited_forms, out);
                        }
                    }
                }
            }
        } else if subtype == b"Image" {
            if !seen.insert(*id) {
                continue;
            }
            out.push(ImageRef {
                id: *id,
                width: decode::integer(&stream.dict, b"Width").unwrap_or(0).max(0) as u32,
                height: decode::integer(&stream.dict, b"Height").unwrap_or(0).max(0) as u32,
                one_bit: decode::is_one_bit_dict(&stream.dict),
                has_smask: stream.dict.get(b"SMask").is_ok(),
                raw_len: stream.content.len(),
            });
        }
    }
}

/// Collect image XObjects in page order, deduplicated by object id.
/// Stream bytes and dictionaries remain owned by `doc` and are read by workers.
/// Recurses into `/Subtype /Form` XObjects with a cycle guard.
pub fn collect_images(doc: &Document) -> Result<Vec<ImageRef>, String> {
    let mut seen = std::collections::HashSet::new();
    let mut visited_forms = std::collections::HashSet::new();
    let mut out = Vec::new();
    for (_page_number, page_id) in doc.get_pages() {
        let Some(resources) = resolve_resources(doc, page_id)? else {
            continue;
        };
        let Some(xobjects) = resources.get(b"XObject").ok().and_then(|o| resolve_dict(doc, o))
        else {
            continue;
        };
        collect_from_xobjects(doc, &xobjects, &mut seen, &mut visited_forms, &mut out);
    }
    Ok(out)
}
pub fn has_signature(doc: &Document) -> bool {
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
pub fn strip_metadata(doc: &mut Document) -> bool {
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
pub fn strip_metadata_keys(object: &mut Object) -> bool {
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
pub fn sweep_unreferenced(doc: &mut Document) -> usize {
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

pub fn dedup_identical_images(doc: &mut Document, ids: &[ObjectId]) -> usize {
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

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::Stream;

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

    fn image_stream(width: i64, height: i64) -> Object {
        let mut dict = Dictionary::new();
        dict.set("Type", Object::Name(b"XObject".to_vec()));
        dict.set("Subtype", Object::Name(b"Image".to_vec()));
        dict.set("Width", Object::Integer(width));
        dict.set("Height", Object::Integer(height));
        dict.set("BitsPerComponent", Object::Integer(8));
        dict.set("ColorSpace", Object::Name(b"DeviceRGB".to_vec()));
        Object::Stream(Stream::new(dict, vec![0u8; (width * height * 3) as usize]))
    }

    #[test]
    fn collect_images_traverses_nested_form_xobjects_and_avoids_cycles() {
        let mut doc = Document::with_version("1.7");
        let pages_id = doc.new_object_id();
        let catalog_id = doc.new_object_id();
        let form_id = doc.new_object_id();

        let image1_id = doc.add_object(image_stream(2, 2));
        let image2_id = doc.add_object(image_stream(3, 1));

        // Form XObject whose Resources reference image2 and itself (cycle).
        let mut form_xobjects = Dictionary::new();
        form_xobjects.set("Im2", Object::Reference(image2_id));
        form_xobjects.set("FmSelf", Object::Reference(form_id));
        let mut form_resources = Dictionary::new();
        form_resources.set("XObject", Object::Dictionary(form_xobjects));
        let mut form_dict = Dictionary::new();
        form_dict.set("Type", Object::Name(b"XObject".to_vec()));
        form_dict.set("Subtype", Object::Name(b"Form".to_vec()));
        form_dict.set("Resources", Object::Dictionary(form_resources));
        doc.set_object(form_id, Object::Stream(Stream::new(form_dict, Vec::new())));

        let mut page_xobjects = Dictionary::new();
        page_xobjects.set("Im1", Object::Reference(image1_id));
        page_xobjects.set("Fm1", Object::Reference(form_id));
        let mut page_resources = Dictionary::new();
        page_resources.set("XObject", Object::Dictionary(page_xobjects));
        let mut page = Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", Object::Reference(pages_id));
        page.set("Resources", Object::Dictionary(page_resources));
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

        let images = collect_images(&doc).expect("collect_images");
        let mut ids: Vec<ObjectId> = images.iter().map(|i| i.id).collect();
        ids.sort_unstable();
        let mut expected = vec![image1_id, image2_id];
        expected.sort_unstable();
        assert_eq!(ids, expected);
        assert_eq!(images.len(), 2, "cycle must not duplicate or loop");
    }
}
