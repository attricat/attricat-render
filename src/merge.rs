//! One PDF from the PDFs of several documents.
//!
//! Each document's PDF is set on its own, untagged ([`crate::render`]);
//! [`append`] then copies its pages, and the objects they use, into the
//! combined file under new object numbers, and [`finish`] writes the page
//! tree, the catalog and the cross-reference table once every document is
//! in. [`MergeState`] carries what the end needs from one document to the
//! next, so a combined file can be written a piece at a time.
//!
//! It reads the PDFs Typst writes: a classic cross-reference table and
//! objects with generation 0, outside object streams.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// The objects every combined PDF writes last, numbered first.
const PAGES: u32 = 1;
const CATALOG: u32 = 2;
const INFO: u32 = 3;
const FIRST_COPIED: u32 = 4;

const HEADER: &[u8] = b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n";

/// Where a combined PDF stands between documents.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct MergeState {
    /// Bytes written so far.
    pub length: u64,
    /// The byte offset of each copied object, from object [`FIRST_COPIED`].
    pub offsets: Vec<u64>,
    /// The copied pages' object numbers, in order.
    pub pages: Vec<u32>,
}

impl MergeState {
    pub fn page_count(&self) -> usize {
        self.pages.len()
    }
}

/// A source PDF's objects, by number: their bytes between `obj` and
/// `endobj`.
struct Source<'a> {
    bytes: &'a [u8],
    objects: BTreeMap<u32, std::ops::Range<usize>>,
}

fn find(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    haystack
        .get(from..)?
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|at| at + from)
}

fn rfind(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .rposition(|window| window == needle)
}

fn is_white(byte: u8) -> bool {
    matches!(byte, b' ' | b'\n' | b'\r' | b'\t' | b'\x0c' | b'\0')
}

fn is_delimiter(byte: u8) -> bool {
    is_white(byte) || b"()<>[]{}/%".contains(&byte)
}

fn number_at(bytes: &[u8], at: usize) -> Option<(u64, usize)> {
    let digits = bytes[at..]
        .iter()
        .take_while(|b| b.is_ascii_digit())
        .count();
    if digits == 0 {
        return None;
    }
    let value = std::str::from_utf8(&bytes[at..at + digits])
        .ok()?
        .parse()
        .ok()?;
    Some((value, at + digits))
}

fn skip_white(bytes: &[u8], mut at: usize) -> usize {
    while at < bytes.len() && is_white(bytes[at]) {
        at += 1;
    }
    at
}

/// A reference `N 0 R` starting at `at`: its object number and the end.
fn reference_at(bytes: &[u8], at: usize) -> Option<(u32, usize)> {
    if at > 0 && !is_delimiter(bytes[at - 1]) {
        return None;
    }
    let (number, end) = number_at(bytes, at)?;
    let at = skip_white(bytes, end);
    if at == end {
        return None;
    }
    let (generation, end) = number_at(bytes, at)?;
    let at = skip_white(bytes, end);
    if at == end || bytes.get(at) != Some(&b'R') {
        return None;
    }
    if bytes.get(at + 1).is_some_and(|&b| !is_delimiter(b)) {
        return None;
    }
    if generation != 0 {
        return None;
    }
    Some((u32::try_from(number).ok()?, at + 1))
}

impl<'a> Source<'a> {
    fn read(bytes: &'a [u8]) -> Result<Self, String> {
        let broken = || "A document's PDF could not be read for merging.".to_owned();
        let at = rfind(bytes, b"startxref").ok_or_else(broken)?;
        let (xref, _) = number_at(bytes, skip_white(bytes, at + 9)).ok_or_else(broken)?;
        let mut at = usize::try_from(xref).map_err(|_| broken())?;
        if bytes.get(at..at + 4) != Some(b"xref") {
            return Err(broken());
        }
        at = skip_white(bytes, at + 4);
        let mut starts = BTreeMap::new();
        // Subsections: `first count`, then `count` entries of 20 bytes.
        while let Some((first, end)) = number_at(bytes, at) {
            let (count, end) = number_at(bytes, skip_white(bytes, end)).ok_or_else(broken)?;
            at = skip_white(bytes, end);
            for index in 0..count {
                let entry = bytes.get(at..at + 18).ok_or_else(broken)?;
                if entry[17] == b'n' {
                    let (offset, _) = number_at(entry, 0).ok_or_else(broken)?;
                    let number = u32::try_from(first + index).map_err(|_| broken())?;
                    starts.insert(number, usize::try_from(offset).map_err(|_| broken())?);
                }
                at = skip_white(bytes, at + 18);
            }
        }
        let mut objects = BTreeMap::new();
        for (number, start) in starts {
            let header = find(bytes, b"obj", start).ok_or_else(broken)?;
            let body = header + 3;
            let end = Self::object_end(bytes, body).ok_or_else(broken)?;
            objects.insert(number, body..end);
        }
        Ok(Self { bytes, objects })
    }

    /// Where the object whose body starts at `body` ends: the `endobj`
    /// after its stream, if it has one.
    fn object_end(bytes: &[u8], body: usize) -> Option<usize> {
        let dict_end = Self::dictionary_end(bytes, body);
        let after = skip_white(bytes, dict_end);
        if bytes.get(after..after + 6) == Some(b"stream") {
            let length = Self::direct_length(&bytes[body..dict_end])?;
            let mut data = after + 6;
            if bytes.get(data) == Some(&b'\r') {
                data += 1;
            }
            if bytes.get(data) == Some(&b'\n') {
                data += 1;
            }
            let after_data = data + length;
            return find(bytes, b"endobj", after_data);
        }
        find(bytes, b"endobj", body)
    }

    /// The end of an object's leading value (a dictionary, mostly): where a
    /// `stream` keyword or `endobj` may follow. Strings are skipped whole.
    fn dictionary_end(bytes: &[u8], start: usize) -> usize {
        let mut at = start;
        let mut depth = 0usize;
        let mut seen = false;
        while at < bytes.len() {
            match bytes[at] {
                b'(' => at = skip_string(bytes, at),
                b'<' if bytes.get(at + 1) == Some(&b'<') => {
                    depth += 1;
                    seen = true;
                    at += 2;
                }
                b'>' if bytes.get(at + 1) == Some(&b'>') => {
                    depth = depth.saturating_sub(1);
                    at += 2;
                    if depth == 0 && seen {
                        return at;
                    }
                }
                b'<' => at = find(bytes, b">", at).map_or(bytes.len(), |end| end + 1),
                b'e' if depth == 0 && bytes[at..].starts_with(b"endobj") => return at,
                _ => at += 1,
            }
        }
        at
    }

    /// A stream dictionary's `/Length`, when it is a number written in it.
    fn direct_length(dict: &[u8]) -> Option<usize> {
        let at = find(dict, b"/Length", 0)? + 7;
        let at = skip_white(dict, at);
        let (length, end) = number_at(dict, at)?;
        // `/Length 12 0 R` would be a reference; Typst writes the number.
        if reference_at(dict, at).is_some() || dict.get(end).is_some_and(u8::is_ascii_digit) {
            return None;
        }
        usize::try_from(length).ok()
    }

    fn body(&self, number: u32) -> Option<&'a [u8]> {
        self.objects
            .get(&number)
            .map(|range| &self.bytes[range.clone()])
    }

    /// The part of an object's body references can be in: everything but
    /// its stream data.
    fn value_part(&self, number: u32) -> &'a [u8] {
        let body = self.body(number).unwrap_or_default();
        &body[..Self::dictionary_end(body, 0)]
    }

    /// The references in an object's value, in order.
    fn references(&self, number: u32) -> Vec<u32> {
        let value = self.value_part(number);
        let mut found = Vec::new();
        let mut at = 0;
        while at < value.len() {
            match value[at] {
                b'(' => at = skip_string(value, at),
                b'<' if value.get(at + 1) == Some(&b'<') => at += 2,
                b'<' => at = find(value, b">", at).map_or(value.len(), |end| end + 1),
                b'0'..=b'9' => match reference_at(value, at) {
                    Some((number, end)) => {
                        found.push(number);
                        at = end;
                    }
                    None => at += 1,
                },
                _ => at += 1,
            }
        }
        found
    }

    /// The value of `/key` in an object's dictionary, as a reference.
    fn reference_of(&self, number: u32, key: &[u8]) -> Option<u32> {
        let value = self.value_part(number);
        let mut at = 0;
        while let Some(found) = find(value, key, at) {
            let end = found + key.len();
            if value.get(end).is_some_and(|&b| !is_delimiter(b)) {
                at = end;
                continue;
            }
            return reference_at(value, skip_white(value, end)).map(|(number, _)| number);
        }
        None
    }

    fn references_after(&self, number: u32, key: &[u8]) -> Vec<u32> {
        let value = self.value_part(number);
        let Some(found) = find(value, key, 0) else {
            return Vec::new();
        };
        let start = find(value, b"[", found).unwrap_or(value.len());
        let end = find(value, b"]", start).unwrap_or(value.len());
        let list = &value[start.min(end)..end];
        let mut found = Vec::new();
        let mut at = 0;
        while at < list.len() {
            match reference_at(list, at) {
                Some((number, end)) => {
                    found.push(number);
                    at = end;
                }
                None => at += 1,
            }
        }
        found
    }

    fn is_type(&self, number: u32, kind: &[u8]) -> bool {
        let value = self.value_part(number);
        find(value, b"/Type", 0).is_some_and(|at| {
            let rest = &value[skip_white(value, at + 5)..];
            rest.starts_with(kind) && rest.get(kind.len()).is_none_or(|&b| is_delimiter(b))
        })
    }

    /// The pages in order, and the page tree's own objects.
    fn pages(&self) -> Result<(Vec<u32>, BTreeSet<u32>), String> {
        let broken = || "A document's PDF has no pages to merge.".to_owned();
        let trailer = rfind(self.bytes, b"trailer").ok_or_else(broken)?;
        let root = {
            let tail = &self.bytes[trailer..];
            let at = find(tail, b"/Root", 0).ok_or_else(broken)? + 5;
            reference_at(tail, skip_white(tail, at))
                .ok_or_else(broken)?
                .0
        };
        let tree = self.reference_of(root, b"/Pages").ok_or_else(broken)?;
        let mut pages = Vec::new();
        let mut nodes = BTreeSet::from([root]);
        let mut seen = BTreeSet::new();
        let mut stack = vec![tree];
        while let Some(node) = stack.pop() {
            if !self.objects.contains_key(&node) || !seen.insert(node) {
                continue;
            }
            if self.is_type(node, b"/Pages") {
                nodes.insert(node);
                let kids = self.references_after(node, b"/Kids");
                stack.extend(kids.into_iter().rev());
            } else {
                pages.push(node);
            }
        }
        if pages.is_empty() {
            return Err(broken());
        }
        Ok((pages, nodes))
    }
}

/// The number of pages in a PDF this module can read: one Typst writes, or
/// one [`finish`] ends.
pub fn page_count(pdf: &[u8]) -> Result<usize, String> {
    Ok(Source::read(pdf)?.pages()?.0.len())
}

/// The end of a literal string that starts at `at`, past its `)`.
fn skip_string(bytes: &[u8], mut at: usize) -> usize {
    let mut depth = 0usize;
    while at < bytes.len() {
        match bytes[at] {
            b'\\' => at += 1,
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return at + 1;
                }
            }
            _ => {}
        }
        at += 1;
    }
    at
}

/// An object's value with its references renumbered. `renumber` gives the
/// new number for an old one.
fn rewrite(value: &[u8], renumber: &dyn Fn(u32) -> Option<u32>) -> Vec<u8> {
    let mut out = Vec::with_capacity(value.len());
    let mut at = 0;
    while at < value.len() {
        match value[at] {
            b'(' => {
                let end = skip_string(value, at);
                out.extend_from_slice(&value[at..end]);
                at = end;
            }
            b'<' if value.get(at + 1) == Some(&b'<') => {
                out.extend_from_slice(b"<<");
                at += 2;
            }
            b'<' => {
                let end = find(value, b">", at).map_or(value.len(), |end| end + 1);
                out.extend_from_slice(&value[at..end]);
                at = end;
            }
            b'0'..=b'9' => match reference_at(value, at) {
                Some((number, end)) => {
                    match renumber(number) {
                        Some(new) => out.extend_from_slice(format!("{new} 0 R").as_bytes()),
                        None => out.extend_from_slice(b"null"),
                    }
                    at = end;
                }
                None => {
                    out.push(value[at]);
                    at += 1;
                }
            },
            byte => {
                out.push(byte);
                at += 1;
            }
        }
    }
    out
}

/// Copies a document's pages into the combined PDF. Returns the bytes to
/// append and the state to continue from once they are written; the first
/// document's bytes start the file. The same state and PDF always give the
/// same bytes.
pub fn append(state: &MergeState, pdf: &[u8]) -> Result<(Vec<u8>, MergeState), String> {
    let source = Source::read(pdf)?;
    let (pages, tree) = source.pages()?;
    // Everything the pages use, but not the page tree or the catalog: a
    // page's `/Parent` becomes the combined page tree.
    let mut keep = BTreeSet::new();
    let mut stack = pages.clone();
    while let Some(number) = stack.pop() {
        if tree.contains(&number) || !source.objects.contains_key(&number) || !keep.insert(number) {
            continue;
        }
        stack.extend(source.references(number));
    }
    let next = FIRST_COPIED + state.offsets.len() as u32;
    let numbers: BTreeMap<u32, u32> = keep
        .iter()
        .enumerate()
        .map(|(index, &old)| (old, next + index as u32))
        .collect();
    let renumber = |old: u32| {
        if tree.contains(&old) {
            Some(PAGES)
        } else {
            numbers.get(&old).copied()
        }
    };

    let mut out = Vec::new();
    if state.length == 0 {
        out.extend_from_slice(HEADER);
    }
    let mut next_state = state.clone();
    for (&old, &new) in &numbers {
        next_state.offsets.push(state.length + out.len() as u64);
        let body = source.body(old).unwrap_or_default();
        let value_end = Source::dictionary_end(body, 0);
        out.extend_from_slice(format!("{new} 0 obj").as_bytes());
        out.extend_from_slice(&rewrite(&body[..value_end], &renumber));
        out.extend_from_slice(&body[value_end..]);
        out.extend_from_slice(b"endobj\n");
    }
    next_state.length = state.length + out.len() as u64;
    next_state
        .pages
        .extend(pages.iter().filter_map(|page| numbers.get(page)));
    Ok((out, next_state))
}

/// A PDF text string: UTF-16 with a byte order mark, as hex.
fn text_string(text: &str) -> String {
    let mut out = String::from("<FEFF");
    for unit in text.encode_utf16() {
        out.push_str(&format!("{unit:04X}"));
    }
    out.push('>');
    out
}

/// The end of a combined PDF, after its last document: the page tree, the
/// catalog, the document information and the cross-reference table.
pub fn finish(state: &MergeState, title: Option<&str>) -> Vec<u8> {
    let mut out = Vec::new();
    if state.length == 0 {
        out.extend_from_slice(HEADER);
    }
    let mut ends = BTreeMap::new();
    let mut object = |out: &mut Vec<u8>, number: u32, value: String| {
        ends.insert(number, state.length + out.len() as u64);
        out.extend_from_slice(format!("{number} 0 obj\n{value}\nendobj\n").as_bytes());
    };
    let kids: Vec<String> = state
        .pages
        .iter()
        .map(|page| format!("{page} 0 R"))
        .collect();
    object(
        &mut out,
        PAGES,
        format!(
            "<< /Type /Pages /Kids [{}] /Count {} >>",
            kids.join(" "),
            state.pages.len()
        ),
    );
    object(
        &mut out,
        CATALOG,
        format!("<< /Type /Catalog /Pages {PAGES} 0 R >>"),
    );
    object(
        &mut out,
        INFO,
        match title {
            Some(title) => format!(
                "<< /Title {} /Creator (attricat-render) /Producer (attricat-render) >>",
                text_string(title)
            ),
            None => "<< /Creator (attricat-render) /Producer (attricat-render) >>".to_owned(),
        },
    );
    let xref = state.length + out.len() as u64;
    let size = FIRST_COPIED as usize + state.offsets.len();
    out.extend_from_slice(format!("xref\n0 {size}\n0000000000 65535 f \n").as_bytes());
    for number in 1..FIRST_COPIED {
        out.extend_from_slice(format!("{:010} 00000 n \n", ends[&number]).as_bytes());
    }
    for offset in &state.offsets {
        out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {size} /Root {CATALOG} 0 R /Info {INFO} 0 R >>\nstartxref\n{xref}\n%%EOF\n"
        )
        .as_bytes(),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::tests::part;

    fn count(bytes: &[u8], needle: &str) -> usize {
        bytes
            .windows(needle.len())
            .filter(|w| *w == needle.as_bytes())
            .count()
    }

    #[test]
    fn references_skip_strings_and_need_a_delimiter() {
        assert_eq!(reference_at(b"12 0 R>>", 0), Some((12, 6)));
        assert_eq!(reference_at(b"12 0 RG", 0), None);
        assert_eq!(reference_at(b"12 1 R", 0), None);
        let renumbered = rewrite(b"<</A 1 0 R/B (1 0 R)/C [2 0 R 9 0 R]>>", &|old| {
            (old != 9).then_some(old + 10)
        });
        assert_eq!(renumbered, b"<</A 11 0 R/B (1 0 R)/C [12 0 R null]>>");
    }

    #[test]
    fn documents_merge_into_one_pdf() {
        let short = "#set text(font: \"IBM Plex Sans\")\n= Short\nOne page.";
        let long = "#set text(font: \"IBM Plex Sans\")\n= Long\n".to_owned()
            + &"A line of text.\n\n".repeat(150);
        let mut bytes = Vec::new();
        let mut state = MergeState::default();
        let mut expected = 0;
        for source in [short, &long, short] {
            let pdf = part(source);
            expected += count(&pdf, "/Type/Page/");
            let (piece, next) = append(&state, &pdf).unwrap();
            // A replayed step appends the same bytes.
            assert_eq!(append(&state, &pdf).unwrap().0, piece);
            bytes.extend_from_slice(&piece);
            state = next;
        }
        assert_eq!(state.length, bytes.len() as u64);
        assert_eq!(state.page_count(), expected);
        bytes.extend_from_slice(&finish(&state, Some("Arkusz")));
        assert!(bytes.starts_with(b"%PDF-1.7"));
        assert!(bytes.ends_with(b"%%EOF\n"));
        assert_eq!(count(&bytes, &format!("/Count {expected}")), 1);
        // Every object the table lists is where it says.
        let source = Source::read(&bytes).unwrap();
        assert_eq!(
            source.objects.len(),
            FIRST_COPIED as usize - 1 + state.offsets.len()
        );
        let (merged_pages, _) = source.pages().unwrap();
        assert_eq!(merged_pages.len(), expected);
        for page in merged_pages {
            assert_eq!(source.reference_of(page, b"/Parent"), Some(PAGES));
        }
        assert_eq!(page_count(&bytes).unwrap(), expected);
        // What the pages use came along: each document's fonts and contents.
        assert_eq!(
            count(&bytes, "/FontFile2"),
            count(&part(short), "/FontFile2") * 2 + count(&part(&long), "/FontFile2")
        );
        for (index, offset) in state.offsets.iter().enumerate() {
            let header = format!("{} 0 obj", FIRST_COPIED as usize + index);
            assert!(
                bytes[*offset as usize..].starts_with(header.as_bytes()),
                "{header}"
            );
        }
    }
}
