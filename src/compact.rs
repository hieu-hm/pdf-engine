//! Make an assembled PDF smaller: the font subsets of one font merged into one
//! font, and identical objects kept once. Port of
//! `report_chrome_pdf/tools/compact.py`: keep them in step.
//!
//! Chrome prints each record, and each chunk of header/footer sheets, as a PDF
//! of its own: each embeds its own subset of every font it uses, its own copy
//! of the logo, its own Type3 glyphs (synthetic bold). Put together, a print of
//! 1000 records carries a thousand copies of each.
//!
//! * Fonts: Chrome (Skia + HarfBuzz) subsets TrueType fonts keeping glyph ids
//!   (`/CIDToGIDMap /Identity`, `maxp.numGlyphs` = highest glyph used + 1), so
//!   subsets of one font agree on every glyph id they share and their union is
//!   a valid subset too. A subset joins a merged font only when everything it
//!   shares with it is the same (outline, metrics, width, text). Skia fills
//!   `/W` runs with any value for glyphs a document does not use; a glyph it
//!   uses (in its ToUnicode, or drawn) always has the font's own advance,
//!   written in `/W` or, when it equals `/DW`, left out: only those widths are
//!   compared, the others get the advance.
//! * Identical objects (images and masks, Type3 glyph procedures, font files,
//!   ToUnicode maps, font dictionaries...) are compared by content, their
//!   references included, until nothing changes; one copy stays. Page tree,
//!   outline, annotation and structure objects are never shared.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::LazyLock;

use lopdf::{dictionary, Dictionary, Document, Object, ObjectId, Stream};
use regex::bytes::Regex;
use sha2::{Digest, Sha256};

type Res<T> = std::result::Result<T, String>;
type Tag = [u8; 4];

fn bytes_at(d: &[u8], at: usize, n: usize) -> Res<&[u8]> {
    d.get(at..at + n).ok_or_else(|| "truncated font".to_string())
}
fn be16(d: &[u8], at: usize) -> Res<u16> {
    bytes_at(d, at, 2).map(|b| u16::from_be_bytes([b[0], b[1]]))
}
fn bei16(d: &[u8], at: usize) -> Res<i16> {
    bytes_at(d, at, 2).map(|b| i16::from_be_bytes([b[0], b[1]]))
}
fn be32(d: &[u8], at: usize) -> Res<u32> {
    bytes_at(d, at, 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

/// Sum of the big-endian u32 words, the last one zero-padded.
pub fn checksum(data: &[u8]) -> u32 {
    data.chunks(4).fold(0u32, |sum, chunk| {
        let mut word = [0u8; 4];
        word[..chunk.len()].copy_from_slice(chunk);
        sum.wrapping_add(u32::from_be_bytes(word))
    })
}

/// A TrueType font file as Chrome embeds it.
pub struct Subset {
    pub tables: BTreeMap<Tag, Vec<u8>>,
    pub units: u16,
    pub bbox: [i16; 4],
    pub count: usize,
    /// glyph id -> `glyf` bytes, for the glyphs that have an outline
    pub glyphs: BTreeMap<usize, Vec<u8>>,
    /// glyph id -> (advance, left side bearing)
    pub metrics: Vec<(u16, i16)>,
}

const REQUIRED: [&Tag; 6] = [b"head", b"maxp", b"hhea", b"hmtx", b"loca", b"glyf"];

impl Subset {
    pub fn parse(data: &[u8]) -> Res<Subset> {
        let version = bytes_at(data, 0, 4)?;
        if version != [0, 1, 0, 0] && version != b"true" {
            return Err("not a TrueType font".into());
        }
        let mut tables = BTreeMap::new();
        for i in 0..be16(data, 4)? as usize {
            let at = 12 + 16 * i;
            let tag: Tag = bytes_at(data, at, 4)?.try_into().unwrap();
            let (offset, length) = (be32(data, at + 8)? as usize, be32(data, at + 12)? as usize);
            let table = data
                .get(offset..offset.saturating_add(length))
                .ok_or_else(|| format!("table {} outside the font", String::from_utf8_lossy(&tag)))?;
            tables.insert(tag, table.to_vec());
        }
        if let Some(tag) = REQUIRED.iter().find(|t| !tables.contains_key(**t)) {
            return Err(format!("no {} table", String::from_utf8_lossy(*tag)));
        }
        let head = &tables[b"head"];
        let units = be16(head, 18)?;
        let bbox = [bei16(head, 36)?, bei16(head, 38)?, bei16(head, 40)?, bei16(head, 42)?];
        let long_loca = bei16(head, 50)? != 0;
        let count = be16(&tables[b"maxp"], 4)? as usize;
        let loca = &tables[b"loca"];
        let mut offsets = Vec::with_capacity(count + 1);
        for g in 0..=count {
            offsets.push(if long_loca { be32(loca, 4 * g)? as usize } else { be16(loca, 2 * g)? as usize * 2 });
        }
        let glyf = &tables[b"glyf"];
        if offsets[count] > glyf.len() {
            return Err("loca points outside glyf".into());
        }
        let mut glyphs = BTreeMap::new();
        for g in 0..count {
            if offsets[g + 1] > offsets[g] {
                glyphs.insert(g, glyf[offsets[g]..offsets[g + 1]].to_vec());
            }
        }
        let long_metrics = (be16(&tables[b"hhea"], 34)? as usize).min(count);
        let hmtx = &tables[b"hmtx"];
        let mut metrics = Vec::with_capacity(count);
        for g in 0..long_metrics {
            metrics.push((be16(hmtx, 4 * g)?, bei16(hmtx, 4 * g + 2)?));
        }
        let last = metrics.last().map(|m| m.0).unwrap_or(0);
        for g in long_metrics..count {
            metrics.push((last, bei16(hmtx, 4 * long_metrics + 2 * (g - long_metrics))?));
        }
        Ok(Subset { tables, units, bbox, count, glyphs, metrics })
    }

    /// Whether a glyph both have differs (`glyphs`/`metrics`: a merged font's).
    pub fn conflicts(&self, glyphs: &HashMap<usize, Vec<u8>>, metrics: &HashMap<usize, (u16, i16)>) -> bool {
        self.glyphs.iter().any(|(g, outline)| match glyphs.get(g) {
            Some(other) => other != outline || metrics.get(g) != Some(&self.metrics[*g]),
            None => false,
        })
    }
}

/// One TrueType font holding every glyph of `subsets` (same font, glyph ids kept).
pub fn merge_subsets(subsets: &[&Subset]) -> Vec<u8> {
    let base = *subsets.iter().max_by_key(|s| s.count).unwrap();
    let n = base.count;
    let mut glyphs: HashMap<usize, &Vec<u8>> = HashMap::new();
    let mut metrics: HashMap<usize, (u16, i16)> = HashMap::new();
    for s in subsets {
        for (g, outline) in &s.glyphs {
            if !glyphs.contains_key(g) {
                glyphs.insert(*g, outline);
                metrics.insert(*g, s.metrics[*g]);
            }
        }
    }
    for g in 0..n {
        metrics.entry(g).or_insert_with(|| subsets.iter().find(|s| g < s.count).unwrap().metrics[g]);
    }
    let mut glyf = Vec::new();
    let mut loca = Vec::with_capacity(4 * (n + 1));
    for g in 0..n {
        loca.extend((glyf.len() as u32).to_be_bytes());
        if let Some(outline) = glyphs.get(&g) {
            glyf.extend_from_slice(outline);
        }
        glyf.resize(glyf.len().next_multiple_of(4), 0);
    }
    loca.extend((glyf.len() as u32).to_be_bytes());
    let mut tables = base.tables.clone();
    tables.insert(*b"glyf", glyf);
    tables.insert(*b"loca", loca);
    let mut hmtx = Vec::with_capacity(4 * n);
    for g in 0..n {
        hmtx.extend(metrics[&g].0.to_be_bytes());
        hmtx.extend(metrics[&g].1.to_be_bytes());
    }
    tables.insert(*b"hmtx", hmtx);
    let mut head = base.tables[b"head"].clone();
    head[8..12].fill(0); // checkSumAdjustment, set below
    let bbox = [
        subsets.iter().map(|s| s.bbox[0]).min().unwrap(),
        subsets.iter().map(|s| s.bbox[1]).min().unwrap(),
        subsets.iter().map(|s| s.bbox[2]).max().unwrap(),
        subsets.iter().map(|s| s.bbox[3]).max().unwrap(),
    ];
    for (k, v) in bbox.iter().enumerate() {
        head[36 + 2 * k..38 + 2 * k].copy_from_slice(&v.to_be_bytes());
    }
    head[50..52].copy_from_slice(&1i16.to_be_bytes()); // long loca
    tables.insert(*b"head", head);
    let mut hhea = base.tables[b"hhea"].clone();
    let widest = metrics.values().map(|m| m.0).max().unwrap_or(0);
    hhea[10..12].copy_from_slice(&widest.to_be_bytes());
    hhea[34..36].copy_from_slice(&(n as u16).to_be_bytes());
    tables.insert(*b"hhea", hhea);
    let mut maxp = base.tables[b"maxp"].clone();
    maxp[4..6].copy_from_slice(&(n as u16).to_be_bytes());
    if maxp.len() >= 32 && subsets.iter().all(|s| s.tables[b"maxp"].len() >= 32) {
        // maxPoints ... maxComponentDepth: the largest
        for at in (6..32).step_by(2) {
            let most = subsets.iter().map(|s| be16(&s.tables[b"maxp"], at).unwrap_or(0)).max().unwrap();
            maxp[at..at + 2].copy_from_slice(&most.to_be_bytes());
        }
    }
    tables.insert(*b"maxp", maxp);
    if let Some(post) = tables.get(b"post") {
        if post.starts_with(&[0, 2, 0, 0]) && post.len() >= 32 {
            // glyph names are per subset: no names (version 3)
            let mut v3 = post[..32].to_vec();
            v3[..4].copy_from_slice(&[0, 3, 0, 0]);
            tables.insert(*b"post", v3);
        }
    }
    tables.remove(b"hdmx");
    tables.remove(b"LTSH");
    sfnt(&tables)
}

pub fn sfnt(tables: &BTreeMap<Tag, Vec<u8>>) -> Vec<u8> {
    let count = tables.len();
    let selector = usize::BITS - 1 - count.max(1).leading_zeros();
    let search = (1usize << selector) * 16;
    let mut font = Vec::new();
    font.extend(0x0001_0000u32.to_be_bytes());
    font.extend((count as u16).to_be_bytes());
    font.extend((search as u16).to_be_bytes());
    font.extend((selector as u16).to_be_bytes());
    font.extend(((count * 16 - search) as u16).to_be_bytes());
    let mut offset = 12 + 16 * count;
    let mut body = Vec::new();
    let mut head_at = None;
    for (tag, data) in tables {
        if tag == b"head" {
            head_at = Some(offset + body.len());
        }
        font.extend(tag);
        font.extend(checksum(data).to_be_bytes());
        font.extend(((offset + body.len()) as u32).to_be_bytes());
        font.extend((data.len() as u32).to_be_bytes());
        body.extend_from_slice(data);
        body.resize(body.len().next_multiple_of(4), 0);
    }
    offset += body.len();
    font.extend(body);
    debug_assert_eq!(font.len(), offset);
    if let Some(at) = head_at {
        let adjustment = 0xB1B0_AFBAu32.wrapping_sub(checksum(&font));
        font[at + 8..at + 12].copy_from_slice(&adjustment.to_be_bytes());
    }
    font
}

// ---------------------------------------------------------------------------
// ToUnicode maps and widths

static BFCHAR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)beginbfchar(.*?)endbfchar").unwrap());
static BFRANGE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)beginbfrange(.*?)endbfrange").unwrap());
static PAIR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<([0-9A-Fa-f]+)>\s*<([0-9A-Fa-f]*)>").unwrap());
static RANGE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<([0-9A-Fa-f]+)>\s*<([0-9A-Fa-f]+)>\s*(<[0-9A-Fa-f]*>|\[[^\]]*\])").unwrap());
static HEX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<([0-9A-Fa-f]*)>").unwrap());

/// Text as UTF-16 code units, kept as written (no surrogate checks).
pub type Text = Vec<u16>;

fn hex_bytes(hex: &[u8]) -> Res<Vec<u8>> {
    if hex.len() % 2 != 0 {
        return Err("odd hex string".into());
    }
    hex.chunks(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap_or("x"), 16).map_err(|e| e.to_string()))
        .collect()
}

fn utf16(bytes: &[u8]) -> Res<Text> {
    if bytes.len() % 2 != 0 {
        return Err("odd UTF-16 string".into());
    }
    Ok(bytes.chunks(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect())
}

fn code(hex: &[u8]) -> Res<u32> {
    u32::from_str_radix(std::str::from_utf8(hex).unwrap_or("x"), 16).map_err(|e| e.to_string())
}

/// `{code: text}` of a ToUnicode CMap.
pub fn parse_cmap(data: &[u8]) -> Res<BTreeMap<u32, Text>> {
    let mut out = BTreeMap::new();
    for block in BFCHAR.captures_iter(data) {
        for pair in PAIR.captures_iter(&block[1]) {
            out.insert(code(&pair[1])?, utf16(&hex_bytes(&pair[2])?)?);
        }
    }
    for block in BFRANGE.captures_iter(data) {
        for range in RANGE.captures_iter(&block[1]) {
            let (lo, hi) = (code(&range[1])?, code(&range[2])?);
            if hi < lo || hi - lo > 0xFFFF {
                return Err("bfrange too large".into());
            }
            let dst = &range[3];
            if dst.starts_with(b"[") {
                for (i, item) in HEX.captures_iter(dst).take((hi - lo + 1) as usize).enumerate() {
                    out.insert(lo + i as u32, utf16(&hex_bytes(&item[1])?)?);
                }
            } else {
                let start = hex_bytes(&dst[1..dst.len() - 1])?;
                if start.len() > 8 {
                    return Err("bfrange destination too long".into());
                }
                let value = start.iter().fold(0u64, |v, b| (v << 8) | *b as u64);
                for i in 0..=(hi - lo) {
                    let next = value + i as u64;
                    if start.len() < 8 && next >> (8 * start.len()) != 0 {
                        return Err("bfrange destination overflows".into());
                    }
                    let bytes = next.to_be_bytes();
                    out.insert(lo + i, utf16(&bytes[8 - start.len()..])?);
                }
            }
        }
    }
    Ok(out)
}

pub fn write_cmap(mapping: &BTreeMap<u32, Text>) -> Vec<u8> {
    let mut out = b"/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n\
/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n\
/CMapName /Adobe-Identity-UCS def\n/CMapType 2 def\n\
1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n"
        .to_vec();
    let codes: Vec<&u32> = mapping.keys().collect();
    for chunk in codes.chunks(100) {
        out.extend(format!("{} beginbfchar\n", chunk.len()).into_bytes());
        for c in chunk {
            let text: String = mapping[*c].iter().map(|u| format!("{u:04X}")).collect();
            out.extend(format!("<{c:04X}> <{text}>\n").into_bytes());
        }
        out.extend(b"endbfchar\n");
    }
    out.extend(b"endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n");
    out
}

fn number(o: &Object) -> Res<f64> {
    match o {
        Object::Integer(i) => Ok(*i as f64),
        Object::Real(r) => Ok(*r),
        _ => Err("not a number".into()),
    }
}

/// `{cid: width}` of a CIDFont's /W array.
pub fn parse_widths(w: &[Object]) -> Res<BTreeMap<u32, f64>> {
    let mut out = BTreeMap::new();
    let mut i = 0;
    while i < w.len() {
        let first = number(&w[i])? as u32;
        match w.get(i + 1) {
            Some(Object::Array(run)) => {
                for (k, width) in run.iter().enumerate() {
                    out.insert(first + k as u32, number(width)?);
                }
                i += 2;
            }
            Some(last) if i + 2 < w.len() => {
                let width = number(&w[i + 2])?;
                for cid in first..=(number(last)? as u32) {
                    out.insert(cid, width);
                }
                i += 3;
            }
            _ => return Err("malformed /W".into()),
        }
    }
    Ok(out)
}

/// The widths a subset vouches for: those of the glyphs it uses. A character
/// it prints (in its ToUnicode) that `/W` leaves out has the default width:
/// another subset, not using it, may have filled its own `/W` with 0 there.
fn used_widths(
    widths: &BTreeMap<u32, f64>,
    text: &BTreeMap<u32, Text>,
    glyphs: &BTreeMap<usize, Vec<u8>>,
    default: f64,
) -> BTreeMap<u32, f64> {
    let mut out: BTreeMap<u32, f64> =
        widths.iter().filter(|(c, _)| glyphs.contains_key(&(**c as usize))).map(|(c, w)| (*c, *w)).collect();
    out.extend(text.keys().map(|c| (*c, widths.get(c).copied().unwrap_or(default))));
    out
}

fn pdf_number(v: f64) -> Object {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        Object::Integer(v as i64)
    } else {
        Object::Real(v)
    }
}

/// /W runs: `[first [w1 w2 ...] ...]`.
pub fn write_widths(widths: &BTreeMap<u32, f64>) -> Vec<Object> {
    let mut out = Vec::new();
    let mut run: Vec<Object> = Vec::new();
    let mut start = 0u32;
    for (&cid, &width) in widths {
        if !run.is_empty() && cid == start + run.len() as u32 {
            run.push(pdf_number(width));
        } else {
            if !run.is_empty() {
                out.push(Object::Integer(start as i64));
                out.push(Object::Array(std::mem::take(&mut run)));
            }
            start = cid;
            run.push(pdf_number(width));
        }
    }
    if !run.is_empty() {
        out.push(Object::Integer(start as i64));
        out.push(Object::Array(run));
    }
    out
}

// ---------------------------------------------------------------------------
// On a lopdf document

fn resolve<'a>(doc: &'a Document, obj: &'a Object) -> &'a Object {
    match obj {
        Object::Reference(id) => doc.get_object(*id).unwrap_or(&Object::Null),
        other => other,
    }
}

fn get<'a>(doc: &'a Document, dict: &'a Dictionary, key: &[u8]) -> Option<&'a Object> {
    dict.get(key).ok().map(|o| resolve(doc, o))
}

fn is_name(o: Option<&Object>, name: &[u8]) -> bool {
    matches!(o, Some(Object::Name(n)) if n == name)
}

static SUBSET_TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Z]{6}\+").unwrap());

struct Member {
    font_id: ObjectId,
    cid_font: Dictionary,
    descriptor: Dictionary,
    file_id: ObjectId,
    widths: BTreeMap<u32, f64>,
    all_widths: BTreeSet<u32>,
    text: BTreeMap<u32, Text>,
    key: (Vec<u8>, u16, u64),
}

/// The Type0 fonts whose CIDFont is a TrueType subset with identity glyph mapping.
fn font_members(doc: &Document, files: &mut HashMap<ObjectId, Option<Subset>>) -> Vec<Member> {
    let mut members = Vec::new();
    for (&font_id, obj) in &doc.objects {
        let Object::Dictionary(font) = obj else { continue };
        if !is_name(font.get(b"Subtype").ok(), b"Type0") || !is_name(font.get(b"Encoding").ok(), b"Identity-H") {
            continue;
        }
        let Some(Object::Array(descendants)) = get(doc, font, b"DescendantFonts") else { continue };
        if descendants.len() != 1 {
            continue;
        }
        let Object::Dictionary(cid_font) = resolve(doc, &descendants[0]) else { continue };
        if !is_name(cid_font.get(b"Subtype").ok(), b"CIDFontType2") {
            continue;
        }
        if cid_font.has(b"CIDToGIDMap") && !is_name(get(doc, cid_font, b"CIDToGIDMap"), b"Identity") {
            continue;
        }
        let Some(Object::Dictionary(descriptor)) = get(doc, cid_font, b"FontDescriptor") else { continue };
        let Ok(Object::Reference(file_id)) = descriptor.get(b"FontFile2") else { continue };
        let file_id = *file_id;
        let subset = files.entry(file_id).or_insert_with(|| {
            let data = doc.get_object(file_id).ok()?.as_stream().ok()?.decompressed_content().ok()?;
            Subset::parse(&data).map_err(|e| tracing::debug!("font not merged: {e}")).ok()
        });
        let Some(subset) = subset else { continue };
        let parsed = (|| -> Res<_> {
            let widths = match get(doc, cid_font, b"W") {
                Some(Object::Array(w)) => parse_widths(w)?,
                _ => BTreeMap::new(),
            };
            let text = match get(doc, font, b"ToUnicode") {
                Some(Object::Stream(s)) => parse_cmap(&s.decompressed_content().map_err(|e| e.to_string())?)?,
                _ => BTreeMap::new(),
            };
            Ok((widths, text))
        })();
        let (widths, text) = match parsed {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!("font not merged: {e}");
                continue;
            }
        };
        let base_font = match font.get(b"BaseFont") {
            Ok(Object::Name(n)) => n.clone(),
            _ => Vec::new(),
        };
        let name = SUBSET_TAG.replace(&base_font, &b""[..]).into_owned();
        let dw = get(doc, cid_font, b"DW").and_then(|o| number(o).ok()).unwrap_or(1000.0);
        members.push(Member {
            font_id,
            cid_font: cid_font.clone(),
            descriptor: descriptor.clone(),
            file_id,
            all_widths: widths.keys().copied().collect(),
            widths: used_widths(&widths, &text, &subset.glyphs, dw),
            text,
            key: (name, subset.units, dw.to_bits()),
        });
    }
    members
}

struct Merged {
    members: Vec<usize>,
    files: Vec<ObjectId>,
    glyphs: HashMap<usize, Vec<u8>>,
    metrics: HashMap<usize, (u16, i16)>,
    widths: BTreeMap<u32, f64>,
    width_cids: BTreeSet<u32>,
    text: BTreeMap<u32, Text>,
}

impl Merged {
    fn new() -> Merged {
        Merged {
            members: Vec::new(),
            files: Vec::new(),
            glyphs: HashMap::new(),
            metrics: HashMap::new(),
            widths: BTreeMap::new(),
            width_cids: BTreeSet::new(),
            text: BTreeMap::new(),
        }
    }

    fn accepts(&self, member: &Member, subset: &Subset) -> bool {
        !subset.conflicts(&self.glyphs, &self.metrics)
            && member.widths.iter().all(|(c, w)| self.widths.get(c).is_none_or(|v| v == w))
            && member.text.iter().all(|(c, t)| self.text.get(c).is_none_or(|v| v == t))
    }

    fn add(&mut self, index: usize, member: &Member, subset: &Subset) {
        self.members.push(index);
        if !self.files.contains(&member.file_id) {
            self.files.push(member.file_id);
        }
        for (g, outline) in &subset.glyphs {
            self.glyphs.entry(*g).or_insert_with(|| outline.clone());
            self.metrics.entry(*g).or_insert(subset.metrics[*g]);
        }
        self.widths.extend(member.widths.iter().map(|(c, w)| (*c, *w)));
        self.width_cids.extend(member.all_widths.iter().copied());
        self.text.extend(member.text.iter().map(|(c, t)| (*c, t.clone())));
    }

    /// /W of the merged font: the widths its members use, the font's advance elsewhere.
    fn final_widths(&self, subsets: &[&Subset], units: u16) -> BTreeMap<u32, f64> {
        let mut out = BTreeMap::new();
        for &cid in &self.width_cids {
            if let Some(w) = self.widths.get(&cid) {
                out.insert(cid, *w);
                continue;
            }
            // from a subset that has the glyph: HarfBuzz zeroes the metrics of
            // the glyphs a subset drops
            let g = cid as usize;
            let metrics = self.metrics.get(&g).or_else(|| subsets.iter().find_map(|s| s.metrics.get(g)));
            if let Some(&(advance, _)) = metrics {
                let width = 1000.0 * advance as f64 / units as f64;
                out.insert(cid, (width * 1e5).round() / 1e5);
            }
        }
        out
    }
}

/// Merge the subsets of each font; returns how many font files were replaced.
pub fn merge_fonts(doc: &mut Document) -> usize {
    let mut files = HashMap::new();
    let members = font_members(doc, &mut files);
    let mut groups: BTreeMap<&(Vec<u8>, u16, u64), Vec<Merged>> = BTreeMap::new();
    for (index, member) in members.iter().enumerate() {
        let subset = files[&member.file_id].as_ref().unwrap();
        let candidates = groups.entry(&member.key).or_default();
        match candidates.iter_mut().find(|m| m.accepts(member, subset)) {
            Some(merged) => merged.add(index, member, subset),
            None => {
                let mut merged = Merged::new();
                merged.add(index, member, subset);
                candidates.push(merged);
            }
        }
    }
    let mut replaced = 0;
    let mut writes = Vec::new();
    for (key, candidates) in &groups {
        for merged in candidates {
            if merged.files.len() > 1 {
                writes.push((key.0.clone(), key.1, merged));
                replaced += merged.files.len();
            }
        }
    }
    let plans: Vec<_> = writes
        .into_iter()
        .map(|(name, units, merged)| {
            let subsets: Vec<&Subset> = merged.files.iter().map(|f| files[f].as_ref().unwrap()).collect();
            (name, merge_subsets(&subsets), merged.final_widths(&subsets, units), merged)
        })
        .collect();
    for (name, data, widths, merged) in plans {
        write_merged(doc, &members, name, data, widths, merged);
    }
    replaced
}

fn write_merged(doc: &mut Document, members: &[Member], name: Vec<u8>, data: Vec<u8>, widths: BTreeMap<u32, f64>, merged: &Merged) {
    let digest = Sha256::digest(&data);
    let mut base_font: Vec<u8> = digest[..6].iter().map(|b| b'A' + b % 26).collect();
    base_font.push(b'+');
    base_font.extend(name);
    let mut file = Stream::new(dictionary! { "Length1" => data.len() as i64 }, data);
    let _ = file.compress();
    let file_id = doc.add_object(file);
    let first = &members[merged.members[0]];
    let mut descriptor = first.descriptor.clone();
    descriptor.set("FontName", Object::Name(base_font.clone()));
    descriptor.set("FontFile2", file_id);
    descriptor.remove(b"CIDSet");
    let boxes: Vec<Vec<f64>> = merged
        .members
        .iter()
        .filter_map(|&i| match get(doc, &members[i].descriptor, b"FontBBox") {
            Some(Object::Array(b)) if b.len() == 4 => b.iter().map(|v| number(v).ok()).collect(),
            _ => None,
        })
        .collect();
    if !boxes.is_empty() {
        let fold = |k: usize, min: bool| {
            boxes.iter().map(|b| b[k]).fold(if min { f64::INFINITY } else { f64::NEG_INFINITY }, |a, v| if min { a.min(v) } else { a.max(v) })
        };
        descriptor.set(
            "FontBBox",
            Object::Array(vec![pdf_number(fold(0, true)), pdf_number(fold(1, true)), pdf_number(fold(2, false)), pdf_number(fold(3, false))]),
        );
    }
    let descriptor_id = doc.add_object(descriptor);
    let mut cid_font = first.cid_font.clone();
    cid_font.set("BaseFont", Object::Name(base_font.clone()));
    cid_font.set("FontDescriptor", descriptor_id);
    cid_font.set("W", Object::Array(write_widths(&widths)));
    let cid_id = doc.add_object(cid_font);
    let to_unicode = (!merged.text.is_empty()).then(|| {
        let mut cmap = Stream::new(Dictionary::new(), write_cmap(&merged.text));
        let _ = cmap.compress();
        doc.add_object(cmap)
    });
    for &i in &merged.members {
        if let Ok(font) = doc.get_dictionary_mut(members[i].font_id) {
            font.set("BaseFont", Object::Name(base_font.clone()));
            font.set("DescendantFonts", Object::Array(vec![Object::Reference(cid_id)]));
            if let Some(id) = to_unicode {
                font.set("ToUnicode", id);
            }
        }
    }
}

// objects whose identity matters: never shared (page tree, outline,
// annotations and form fields, structure tree, optional content)
const DISTINCT_TYPES: [&[u8]; 12] = [
    b"Page", b"Pages", b"Catalog", b"Outlines", b"Annot", b"Sig", b"OCG", b"OCMD", b"StructTreeRoot", b"StructElem", b"MCR", b"OBJR",
];
const DISTINCT_KEYS: [&[u8]; 10] = [b"Parent", b"Kids", b"P", b"First", b"Last", b"Next", b"Prev", b"Rect", b"FT", b"T"];

fn shareable(obj: &Object) -> bool {
    match obj {
        Object::Stream(_) | Object::Array(_) => true,
        Object::Dictionary(d) => {
            let distinct_type = matches!(d.get(b"Type"), Ok(Object::Name(t)) if DISTINCT_TYPES.contains(&t.as_slice()));
            !distinct_type && !DISTINCT_KEYS.iter().any(|k| d.has(k))
        }
        _ => false,
    }
}

fn feed(obj: &Object, h: &mut Sha256, content: Option<&[u8; 32]>) {
    match obj {
        Object::Null => h.update(b"n"),
        Object::Boolean(b) => h.update(if *b { b"T" } else { b"F" }),
        Object::Integer(i) => h.update(format!("i{i} ")),
        Object::Real(r) => h.update(format!("f{} ", r.to_bits())),
        Object::Name(n) => {
            h.update(b"N");
            h.update(n);
            h.update(b" ");
        }
        Object::String(s, _) => {
            h.update(format!("s{}:", s.len()));
            h.update(s);
        }
        Object::Reference(id) => h.update(format!("R{},{};", id.0, id.1)),
        Object::Array(a) => {
            h.update(b"[");
            for item in a {
                feed(item, h, None);
            }
            h.update(b"]");
        }
        Object::Dictionary(d) => feed_dict(d, h, false),
        Object::Stream(s) => {
            feed_dict(&s.dict, h, true);
            h.update(b"stream");
            match content {
                Some(digest) => h.update(digest),
                None => h.update(Sha256::digest(&s.content)),
            }
        }
    }
}

fn feed_dict(d: &Dictionary, h: &mut Sha256, stream: bool) {
    let mut keys: Vec<&Vec<u8>> = d.iter().map(|(k, _)| k).collect();
    keys.sort();
    h.update(b"<<");
    for key in keys {
        if stream && key == b"Length" {
            continue;
        }
        h.update(key);
        h.update(b" ");
        feed(d.get(key).unwrap(), h, None);
    }
    h.update(b">>");
}

fn relink(obj: &mut Object, remap: &HashMap<ObjectId, ObjectId>) {
    match obj {
        Object::Reference(id) => {
            if let Some(new) = remap.get(id) {
                *id = *new;
            }
        }
        Object::Array(a) => a.iter_mut().for_each(|o| relink(o, remap)),
        Object::Dictionary(d) => d.iter_mut().for_each(|(_, o)| relink(o, remap)),
        Object::Stream(s) => s.dict.iter_mut().for_each(|(_, o)| relink(o, remap)),
        _ => {}
    }
}

/// Keep one copy of identical objects; returns how many were dropped.
pub fn share_identical(doc: &mut Document) -> usize {
    let roots: HashSet<ObjectId> =
        [b"Root".as_slice(), b"Info"].iter().filter_map(|k| doc.trailer.get(k).ok()?.as_reference().ok()).collect();
    let mut contents: HashMap<ObjectId, [u8; 32]> = HashMap::new();
    let mut dropped = 0;
    for _pass in 0..8 {
        let mut first: HashMap<[u8; 32], ObjectId> = HashMap::new();
        let mut remap: HashMap<ObjectId, ObjectId> = HashMap::new();
        for (id, obj) in &doc.objects {
            if roots.contains(id) || !shareable(obj) {
                continue;
            }
            let content = match obj {
                Object::Stream(s) => Some(*contents.entry(*id).or_insert_with(|| Sha256::digest(&s.content).into())),
                _ => None,
            };
            let mut h = Sha256::new();
            feed(obj, &mut h, content.as_ref());
            let key: [u8; 32] = h.finalize().into();
            let original = *first.entry(key).or_insert(*id);
            if original != *id {
                remap.insert(*id, original);
            }
        }
        if remap.is_empty() {
            break;
        }
        for id in remap.keys() {
            doc.objects.remove(id);
        }
        for obj in doc.objects.values_mut() {
            relink(obj, &remap);
        }
        let mut trailer = std::mem::take(&mut doc.trailer);
        trailer.iter_mut().for_each(|(_, o)| relink(o, &remap));
        doc.trailer = trailer;
        dropped += remap.len();
    }
    dropped
}

/// Merge font subsets (`fonts`), then share identical objects; drops what is
/// left unreferenced and numbers the objects 1..n. Returns (font files
/// merged, objects shared).
pub fn compact(doc: &mut Document, fonts: bool) -> (usize, usize) {
    let merged = if fonts { merge_fonts(doc) } else { 0 };
    doc.prune_objects();
    let shared = share_identical(doc);
    doc.prune_objects();
    doc.renumber_objects();
    (merged, shared)
}

#[cfg(test)]
mod tests {
    use super::*;

    const METRICS: [(u16, i16); 4] = [(500, 0), (600, 10), (700, 20), (800, 30)];

    fn truetype(glyphs: &[(usize, &[u8])], count: usize, metrics: &[(u16, i16)]) -> Vec<u8> {
        let mut glyf = Vec::new();
        let mut loca = Vec::new();
        for g in 0..count {
            loca.extend(((glyf.len() / 2) as u16).to_be_bytes());
            if let Some((_, data)) = glyphs.iter().find(|(id, _)| *id == g) {
                glyf.extend_from_slice(data);
            }
        }
        loca.extend(((glyf.len() / 2) as u16).to_be_bytes());
        let mut head = vec![0u8; 54];
        head[..4].copy_from_slice(&0x10000u32.to_be_bytes());
        head[12..16].copy_from_slice(&0x5F0F3CF5u32.to_be_bytes());
        head[18..20].copy_from_slice(&1000u16.to_be_bytes());
        head[38..40].copy_from_slice(&(-200i16).to_be_bytes());
        head[40..42].copy_from_slice(&900i16.to_be_bytes());
        head[42..44].copy_from_slice(&800i16.to_be_bytes());
        let mut maxp = vec![0u8; 32];
        maxp[..4].copy_from_slice(&0x10000u32.to_be_bytes());
        maxp[4..6].copy_from_slice(&(count as u16).to_be_bytes());
        let mut hhea = vec![0u8; 36];
        hhea[34..36].copy_from_slice(&(count as u16).to_be_bytes());
        let hmtx: Vec<u8> = metrics[..count].iter().flat_map(|(a, l)| [a.to_be_bytes(), l.to_be_bytes()].concat()).collect();
        let mut post = vec![0u8; 32];
        post[..4].copy_from_slice(&[0, 2, 0, 0]);
        post.extend((count as u16).to_be_bytes());
        post.extend(vec![0u8; 2 * count]);
        let tables = BTreeMap::from([
            (*b"head", head),
            (*b"maxp", maxp),
            (*b"hhea", hhea),
            (*b"hmtx", hmtx),
            (*b"loca", loca),
            (*b"glyf", glyf),
            (*b"post", post),
        ]);
        sfnt(&tables)
    }

    #[test]
    fn subsets_merged() {
        let first = Subset::parse(&truetype(&[(1, b"AAAA"), (2, b"BBBBBB")], 3, &METRICS)).unwrap();
        let second = Subset::parse(&truetype(&[(2, b"BBBBBB"), (3, b"CCCC")], 4, &METRICS)).unwrap();
        let data = merge_subsets(&[&first, &second]);
        assert_eq!(checksum(&data), 0xB1B0AFBA, "checkSumAdjustment set");
        let merged = Subset::parse(&data).unwrap();
        assert_eq!(merged.count, 4);
        let glyphs: BTreeMap<usize, Vec<u8>> =
            merged.glyphs.iter().map(|(g, v)| (*g, v.iter().copied().rev().skip_while(|b| *b == 0).collect::<Vec<_>>().into_iter().rev().collect())).collect();
        assert_eq!(glyphs, BTreeMap::from([(1, b"AAAA".to_vec()), (2, b"BBBBBB".to_vec()), (3, b"CCCC".to_vec())]));
        assert_eq!(merged.metrics, METRICS.to_vec());
        assert_eq!(&merged.tables[b"post"][..4], &[0, 3, 0, 0], "per-subset glyph names dropped");
    }

    #[test]
    fn subsets_in_conflict() {
        let first = Subset::parse(&truetype(&[(1, b"AAAA"), (2, b"BBBBBB")], 3, &METRICS)).unwrap();
        let glyphs: HashMap<usize, Vec<u8>> = first.glyphs.clone().into_iter().collect();
        let metrics: HashMap<usize, (u16, i16)> = first.metrics.iter().copied().enumerate().collect();
        let other = Subset::parse(&truetype(&[(2, b"XXXXXX")], 3, &METRICS)).unwrap();
        assert!(other.conflicts(&glyphs, &metrics), "another outline for glyph 2");
        let moved = Subset::parse(&truetype(&[(2, b"BBBBBB")], 4, &[(500, 0), (600, 10), (700, 20), (999, 0)])).unwrap();
        assert!(!moved.conflicts(&glyphs, &metrics), "glyph 3 has no outline in either");
        assert!(Subset::parse(b"OTTO\0\0\0\0\0\0\0\0").is_err());
    }

    #[test]
    fn cmap() {
        let data = b"/CIDInit /ProcSet findresource begin\n2 beginbfchar\n<0003> <0020>\n<0010> <D83DDE00>\n\
endbfchar\n1 beginbfrange\n<0020> <0022> <0041>\nendbfrange\n\
1 beginbfrange\n<0030> <0031> [<0E01> <0E020E33>]\nendbfrange\nendcmap";
        let mapping = parse_cmap(data).unwrap();
        let expected = BTreeMap::from([
            (3, vec![0x20]),
            (16, vec![0xD83D, 0xDE00]),
            (32, vec![0x41]),
            (33, vec![0x42]),
            (34, vec![0x43]),
            (48, vec![0x0E01]),
            (49, vec![0x0E02, 0x0E33]),
        ]);
        assert_eq!(mapping, expected);
        assert_eq!(parse_cmap(&write_cmap(&mapping)).unwrap(), mapping);
    }

    #[test]
    fn widths() {
        let w = vec![
            Object::Integer(1),
            Object::Array(vec![Object::Integer(500), Object::Real(600.5)]),
            Object::Integer(10),
            Object::Integer(12),
            Object::Integer(300),
        ];
        let parsed = parse_widths(&w).unwrap();
        assert_eq!(parsed, BTreeMap::from([(1, 500.0), (2, 600.5), (10, 300.0), (11, 300.0), (12, 300.0)]));
        assert_eq!(parse_widths(&write_widths(&parsed)).unwrap(), parsed);
    }

    /// A glyph as wide as /DW is left out of the /W of the subset printing it,
    /// and filled with 0 in the /W of a subset that does not.
    #[test]
    fn default_width_kept() {
        type Case<'a> = (&'a [(usize, &'a [u8])], &'a [(u32, f64)], &'a [(u32, &'a str)], &'a [(u16, i16)]);
        fn member(number: u32, (glyphs, widths, text, metrics): Case) -> (Member, Subset) {
            let subset = Subset::parse(&truetype(glyphs, 4, metrics)).unwrap();
            let widths: BTreeMap<u32, f64> = widths.iter().copied().collect();
            let text: BTreeMap<u32, Text> = text.iter().map(|(c, t)| (*c, t.encode_utf16().collect())).collect();
            let member = Member {
                font_id: (number, 0),
                cid_font: Dictionary::new(),
                descriptor: Dictionary::new(),
                file_id: (100 + number, 0),
                widths: used_widths(&widths, &text, &subset.glyphs, 700.0),
                all_widths: widths.keys().copied().collect(),
                text,
                key: (b"Test".to_vec(), 1000, 700f64.to_bits()),
            };
            (member, subset)
        }

        let zeroed = [(500, 0), (600, 10), (0, 0), (800, 30)];
        let without = member(
            1,
            (&[(1, b"AAAA"), (3, b"CCCC")], &[(1, 600.0), (2, 0.0), (3, 800.0)], &[(1, "a"), (3, "c")], &zeroed),
        );
        let with_glyph: &[(usize, &[u8])] = &[(1, b"AAAA"), (2, b"BBBBBB")];
        let printing = member(2, (with_glyph, &[(1, 600.0)], &[(1, "a"), (2, "d")], &METRICS));
        let outline_only = member(3, (with_glyph, &[(1, 600.0)], &[(1, "a")], &METRICS));
        // a space: printed, but no outline to take the advance from
        let space = member(4, (&[(1, b"AAAA")], &[(1, 600.0)], &[(1, "a"), (2, " ")], &METRICS));
        for members in [[&without, &printing], [&printing, &without], [&without, &outline_only], [&without, &space]] {
            let mut merged = Merged::new();
            for (index, (member, subset)) in members.into_iter().enumerate() {
                assert!(merged.accepts(member, subset));
                merged.add(index, member, subset);
            }
            let subsets = members.map(|(_, subset)| subset);
            assert_eq!(merged.final_widths(&subsets, 1000), BTreeMap::from([(1, 600.0), (2, 700.0), (3, 800.0)]));
        }
    }
}
