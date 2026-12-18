//! The final PDF: header/footer sheets stamped onto the body pages as Form
//! XObjects, records one after the other, and the outline Odoo splits the
//! file with (port of report_chrome_pdf/tools/pdf.py).

use anyhow::{anyhow, Result};
use lopdf::{dictionary, Dictionary, Document, Object, ObjectId, Stream, StringFormat};

use crate::compact;

pub fn load(bytes: &[u8]) -> Result<Document> {
    Document::load_mem(bytes).map_err(|e| anyhow!("Chrome printed an unreadable PDF: {e}"))
}

pub fn page_count(doc: &Document) -> usize {
    doc.get_pages().len()
}

const INHERITED: [&[u8]; 4] = [b"Resources", b"MediaBox", b"CropBox", b"Rotate"];

/// Copy onto each page what it inherits from its page tree: the pages move
/// to a tree of their own.
fn flatten_inherited(doc: &mut Document) {
    let pages: Vec<ObjectId> = doc.get_pages().into_values().collect();
    for page_id in pages {
        let mut found: Vec<(&[u8], Object)> = Vec::new();
        if let Ok(page) = doc.get_dictionary(page_id) {
            for key in INHERITED {
                if page.has(key) {
                    continue;
                }
                let mut parent = page.get(b"Parent").and_then(Object::as_reference).ok();
                let mut hops = 0;
                while let Some(pid) = parent {
                    hops += 1;
                    let Ok(node) = doc.get_dictionary(pid) else { break };
                    if let Ok(value) = node.get(key) {
                        found.push((key, value.clone()));
                        break;
                    }
                    parent = node.get(b"Parent").and_then(Object::as_reference).ok();
                    if hops > 64 {
                        break;
                    }
                }
            }
        }
        if let Ok(page) = doc.get_dictionary_mut(page_id) {
            for (key, value) in found {
                page.set(key.to_vec(), value);
            }
        }
    }
}

fn number(o: &Object) -> f64 {
    match o {
        Object::Integer(i) => *i as f64,
        Object::Real(r) => *r as f64,
        _ => 0.0,
    }
}

fn page_height(doc: &Document, page_id: ObjectId) -> f64 {
    doc.get_dictionary(page_id)
        .and_then(|p| p.get(b"MediaBox"))
        .and_then(|b| match b {
            Object::Reference(id) => doc.get_object(*id),
            other => Ok(other),
        })
        .and_then(Object::as_array)
        .map(|a| if a.len() == 4 { number(&a[3]) - number(&a[1]) } else { 842.0 })
        .unwrap_or(842.0)
}

/// Move `doc`'s objects into `out`, renumbered after `out`'s; returns its pages.
fn import(out: &mut Document, mut doc: Document) -> Vec<ObjectId> {
    flatten_inherited(&mut doc);
    doc.renumber_objects_with(out.max_id + 1);
    let pages: Vec<ObjectId> = doc.get_pages().into_values().collect();
    out.max_id = out.max_id.max(doc.max_id);
    out.objects.extend(doc.objects);
    pages
}

fn content_ids(doc: &Document, contents: &Object) -> Vec<ObjectId> {
    let refs = |a: &Vec<Object>| a.iter().filter_map(|o| o.as_reference().ok()).collect::<Vec<_>>();
    match contents {
        Object::Reference(id) => match doc.get_object(*id) {
            Ok(Object::Array(a)) => refs(a),
            Ok(Object::Stream(_)) => vec![*id],
            _ => Vec::new(),
        },
        Object::Array(a) => refs(a),
        _ => Vec::new(),
    }
}

/// The sheet as a Form XObject, its content stream reused as it is (still
/// compressed): parsing and rewriting content streams is slow and bloats.
fn form_xobject(out: &mut Document, sheet_id: ObjectId) -> Result<Option<ObjectId>> {
    let sheet = out.get_dictionary(sheet_id)?.clone();
    let Ok(contents) = sheet.get(b"Contents") else { return Ok(None) };
    let ids = content_ids(out, contents);
    if ids.is_empty() {
        return Ok(None);
    }
    let bbox = sheet.get(b"MediaBox").cloned().unwrap_or_else(|_| {
        Object::Array(vec![0.into(), 0.into(), Object::Real(595.0), Object::Real(842.0)])
    });
    let resources = sheet.get(b"Resources").cloned().unwrap_or_else(|_| Object::Dictionary(Dictionary::new()));
    let form_id = if ids.len() == 1 {
        ids[0]
    } else {
        let mut data = Vec::new();
        for id in &ids {
            let stream = out.get_object(*id)?.as_stream()?;
            data.extend(stream.decompressed_content().unwrap_or_else(|_| stream.content.clone()));
            data.push(b'\n');
        }
        let mut stream = Stream::new(Dictionary::new(), data);
        let _ = stream.compress();
        out.add_object(stream)
    };
    let stream = out.get_object_mut(form_id)?.as_stream_mut()?;
    stream.dict.set("Type", Object::Name(b"XObject".to_vec()));
    stream.dict.set("Subtype", Object::Name(b"Form".to_vec()));
    stream.dict.set("BBox", bbox);
    stream.dict.set("Resources", resources);
    Ok(Some(form_id))
}

/// Register `form` as `/name` in the page's resources.
fn add_xobject(out: &mut Document, page_id: ObjectId, name: &str, form: ObjectId) -> Result<()> {
    // resources as an object of their own, so they can be changed in place
    let resources_id = match out.get_dictionary(page_id)?.get(b"Resources").ok().cloned() {
        Some(Object::Reference(id)) => id,
        Some(Object::Dictionary(d)) => {
            let id = out.add_object(d);
            out.get_dictionary_mut(page_id)?.set("Resources", id);
            id
        }
        _ => {
            let id = out.add_object(Dictionary::new());
            out.get_dictionary_mut(page_id)?.set("Resources", id);
            id
        }
    };
    match out.get_dictionary(resources_id)?.get(b"XObject").ok().cloned() {
        Some(Object::Reference(xid)) => out.get_dictionary_mut(xid)?.set(name, form),
        Some(Object::Dictionary(_)) => {
            out.get_dictionary_mut(resources_id)?.get_mut(b"XObject")?.as_dict_mut()?.set(name, form)
        }
        _ => out.get_dictionary_mut(resources_id)?.set("XObject", dictionary! { name => form }),
    }
    Ok(())
}

/// Draw `form` over the page, the page's own content wrapped in q/Q so
/// whatever graphics state it leaves cannot shift the stamp.
fn stamp(out: &mut Document, page_id: ObjectId, form: ObjectId, name: &str, push: ObjectId) -> Result<()> {
    add_xobject(out, page_id, name, form)?;
    let pop = out.add_object(Stream::new(Dictionary::new(), format!("\nQ q /{name} Do Q\n").into_bytes()));
    let mut parts = vec![Object::Reference(push)];
    match out.get_dictionary(page_id)?.get(b"Contents").ok().cloned() {
        Some(Object::Reference(id)) => match out.get_object(id) {
            Ok(Object::Array(a)) => parts.extend(a.iter().cloned()),
            _ => parts.push(Object::Reference(id)),
        },
        Some(Object::Array(a)) => parts.extend(a),
        _ => {}
    }
    parts.push(Object::Reference(pop));
    out.get_dictionary_mut(page_id)?.set("Contents", Object::Array(parts));
    Ok(())
}

fn text_string(text: &str) -> Object {
    if text.is_ascii() {
        Object::string_literal(text)
    } else {
        let mut bytes = vec![0xFE, 0xFF];
        for unit in text.encode_utf16() {
            bytes.extend(unit.to_be_bytes());
        }
        Object::String(bytes, StringFormat::Hexadecimal)
    }
}

/// One top-level outline item per record, pointing at its first page through
/// a named destination, as wkhtmltopdf writes them: Odoo's
/// `_render_qweb_pdf_prepare_streams` reads `/Root/Dests[/Dest][0]` as the
/// page index to split the file per record.
fn add_outline(out: &mut Document, catalog: ObjectId, starts: &[usize], heights: &[f64], titles: &[String]) -> Result<()> {
    let outlines_id = out.new_object_id();
    let mut dests = Dictionary::new();
    let mut items = Vec::new();
    for (i, &start) in starts.iter().enumerate() {
        let name = format!("__CHROME_PDF_{i}");
        let dest = out.add_object(Object::Array(vec![
            Object::Integer(start as i64),
            Object::Name(b"XYZ".to_vec()),
            Object::Integer(0),
            Object::Integer(heights.get(start).copied().unwrap_or(842.0) as i64),
            Object::Integer(0),
        ]));
        dests.set(name.clone(), dest);
        let title = titles.get(i).filter(|t| !t.is_empty()).cloned().unwrap_or_else(|| (i + 1).to_string());
        items.push(out.add_object(dictionary! {
            "Title" => text_string(&title),
            "Dest" => Object::Name(name.into_bytes()),
            "Parent" => outlines_id,
            "Count" => 0,
        }));
    }
    for pair in items.windows(2) {
        out.get_dictionary_mut(pair[0])?.set("Next", pair[1]);
        out.get_dictionary_mut(pair[1])?.set("Prev", pair[0]);
    }
    out.objects.insert(
        outlines_id,
        Object::Dictionary(dictionary! {
            "Type" => "Outlines",
            "First" => items[0],
            "Last" => *items.last().unwrap(),
            "Count" => items.len() as i64,
        }),
    );
    let dests_id = out.add_object(dests);
    let root = out.get_dictionary_mut(catalog)?;
    root.set("Outlines", outlines_id);
    root.set("Dests", dests_id);
    Ok(())
}

/// `bodies`: each record's PDF. `overlays`: PDFs whose pages are, in order,
/// the header/footer sheets of every body page (empty: nothing to stamp).
/// Identical objects are kept once, and with `merge_fonts` the font subsets
/// merged (`compact`).
pub fn assemble(bodies: Vec<Document>, overlays: Vec<Document>, titles: Option<Vec<String>>, merge_fonts: bool) -> Result<Vec<u8>> {
    let records = bodies.len();
    let mut out = Document::with_version("1.4");
    let mut sheets = Vec::new();
    for doc in overlays {
        sheets.extend(import(&mut out, doc));
    }
    let mut pages = Vec::new();
    let mut starts = Vec::new();
    for doc in bodies {
        starts.push(pages.len());
        pages.extend(import(&mut out, doc));
    }
    let pages_id = out.new_object_id();
    let push = if sheets.is_empty() {
        None
    } else {
        Some(out.add_object(Stream::new(Dictionary::new(), b"q\n".to_vec())))
    };
    let mut heights = Vec::with_capacity(pages.len());
    for (k, &page_id) in pages.iter().enumerate() {
        heights.push(page_height(&out, page_id));
        out.get_dictionary_mut(page_id)?.set("Parent", pages_id);
        if let (Some(push), Some(&sheet)) = (push, sheets.get(k)) {
            if let Some(form) = form_xobject(&mut out, sheet)? {
                stamp(&mut out, page_id, form, &format!("CpdfHF{k}"), push)?;
            }
        }
    }
    out.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => pages.iter().map(|&id| Object::Reference(id)).collect::<Vec<_>>(),
            "Count" => pages.len() as i64,
        }),
    );
    let catalog = out.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
    out.trailer.set("Root", catalog);
    if records > 1 {
        add_outline(&mut out, catalog, &starts, &heights, &titles.unwrap_or_default())?;
    }
    let info = out.add_object(dictionary! {
        "Creator" => Object::string_literal("Odoo"),
        "Producer" => Object::string_literal("Odoo (pdf-engine)"),
    });
    out.trailer.set("Info", info);
    let (fonts, shared) = compact::compact(&mut out, merge_fonts);
    tracing::debug!(fonts, shared, "compacted");
    let mut buffer = Vec::new();
    out.save_to(&mut buffer)?;
    Ok(buffer)
}
