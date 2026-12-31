use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io::Read;

use flate2::read::ZlibDecoder;

/// The most bytes the objects of a PDF may unpack to, and its pages take.
const MOST: usize = 64 << 20;

/// What a page has from the nodes above it, unless it has its own.
const INHERITED: [&[u8]; 4] = [b"/Resources", b"/MediaBox", b"/CropBox", b"/Rotate"];

/// A number and generation, which name an object.
type Id = (u32, u32);

/// A value, as it is written: where it is in one of the buffers of a
/// [`Pdf`].
#[derive(Clone, Copy)]
struct Raw {
    buffer: usize,
    from: usize,
    to: usize,
}

/// A PDF's objects, by number, each with its generation. The first buffer is
/// the file, and each other an object stream, unpacked.
struct Pdf<'a> {
    buffers: Vec<Cow<'a, [u8]>>,
    objects: HashMap<u32, (u32, Raw)>,
    root: Option<Id>,
    encrypted: bool,
}

/// A PDF of only `limit` pages of `file` from page `offset`, or of all from
/// there, with what they use copied as it is.
pub fn pages(file: &[u8], offset: u64, limit: Option<u64>) -> Result<Vec<u8>, String> {
    let pdf = Pdf::read(file)?;
    if pdf.encrypted {
        return Err("it is encrypted, so it can only be read whole.".into());
    }
    let (root, catalog, tree) = pdf.catalog().ok_or("it is not a valid PDF.")?;
    let (nodes, pages) = pdf.pages(tree);
    let total = pages.len() as u64;
    if offset > total {
        return Err(format!("it has {total} pages."));
    }
    let count = limit.map_or(usize::MAX, |limit| {
        usize::try_from(limit).unwrap_or(usize::MAX)
    });
    let from = usize::try_from(offset - 1).unwrap_or(usize::MAX);
    let pages: Vec<_> = pages.into_iter().skip(from).take(count).collect();

    let mut out = Out::default();
    let mut kids = Vec::new();
    let mut left = Vec::new();
    for (id, own, inherited) in &pages {
        kids.extend(format!("{} {} R ", id.0, id.1).bytes());
        if out.has(id.0) {
            continue;
        }
        out.open(*id);
        out.bytes.extend(b"<</Type/Page");
        out.bytes
            .extend(format!("/Parent {} {} R", tree.0, tree.1).bytes());
        let missing = |key: &[u8]| own.iter().all(|(name, _)| *name != key);
        let inherited = INHERITED.iter().zip(inherited);
        let inherited = inherited.filter_map(|(key, value)| Some((*key, (*value)?)));
        let inherited = inherited.filter(|(key, _)| missing(key));
        let own = own.iter().copied();
        let own = own.filter(|(key, _)| *key != b"/Type" && *key != b"/Parent");
        for (key, value) in own.chain(inherited) {
            out.entry(key, pdf.bytes(value));
            left.extend(refs(pdf.bytes(value)));
        }
        out.bytes.extend(b">>");
        out.close()?;
    }
    out.open(tree);
    out.bytes
        .extend(format!("<</Type/Pages/Count {}/Kids[", pages.len()).bytes());
    out.bytes.extend(kids);
    out.bytes.extend(b"]>>");
    out.close()?;
    out.open(root);
    out.bytes.extend(b"<</Type/Catalog");
    out.bytes
        .extend(format!("/Pages {} {} R", tree.0, tree.1).bytes());
    if let Some(layers) = get(&catalog, b"/OCProperties") {
        out.entry(b"/OCProperties", pdf.bytes(layers));
        left.extend(refs(pdf.bytes(layers)));
    }
    out.bytes.extend(b">>");
    out.close()?;
    while let Some(id) = left.pop() {
        // A page left out is not brought back by a link to it.
        if out.has(id.0) || nodes.contains(&id.0) {
            continue;
        }
        let Some((_, value)) = pdf.objects.get(&id.0) else {
            continue;
        };
        out.open(id);
        out.bytes.extend(pdf.bytes(*value));
        out.close()?;
        left.extend(refs(pdf.value(*value)));
    }
    Ok(out.end(root))
}

impl<'a> Pdf<'a> {
    /// Finds the objects where they are, and not by the file's own table of
    /// them, which may be packed, or wrong. Of two with one number, the later
    /// is the newer.
    fn read(file: &'a [u8]) -> Result<Self, String> {
        let mut pdf = Self {
            buffers: vec![Cow::Borrowed(file)],
            objects: HashMap::new(),
            root: None,
            encrypted: false,
        };
        let (mut at, mut unpacked) = (0, 0);
        while at < file.len() {
            let rest = &file[at..];
            if rest.starts_with(b"trailer") {
                let from = at + 7;
                let Some(to) = value_end(file, from) else {
                    break;
                };
                pdf.trailer(
                    file,
                    Raw {
                        buffer: 0,
                        from,
                        to,
                    },
                );
                at = to;
                continue;
            }
            let named = rest.starts_with(b"obj").then(|| id_before(file, at));
            let Some(id) = named.flatten() else {
                at += 1;
                continue;
            };
            let from = at + 3;
            let Some(end) = value_end(file, from) else {
                break;
            };
            let value = Raw {
                buffer: 0,
                from,
                to: end,
            };
            let entries = entries(file, value);
            let stream = stream(file, end, &entries);
            at = stream.map_or(end, |(_, _, after)| after);
            pdf.objects.insert(id.0, (id.1, Raw { to: at, ..value }));
            let (Some((from, to, _)), Some(kind)) = (stream, get(&entries, b"/Type")) else {
                continue;
            };
            match kind.of(file) {
                b"/XRef" => pdf.trailer(file, value),
                b"/ObjStm" => {
                    let data = unpack(file, &file[from..to], &entries, MOST - unpacked)?;
                    unpacked += data.len();
                    let number = |key| get(&entries, key).and_then(|at| number(at.of(file)));
                    let first = number(b"/First").unwrap_or_default() as usize;
                    pdf.unpacked(data, first);
                }
                _ => {}
            }
        }
        Ok(pdf)
    }

    /// Takes the root that `value`, a trailer, names, and whether the file is
    /// encrypted.
    fn trailer(&mut self, file: &[u8], value: Raw) {
        let entries = entries(file, value);
        let root = get(&entries, b"/Root").and_then(|root| refs(root.of(file)).next());
        self.root = root.or(self.root);
        self.encrypted |= get(&entries, b"/Encrypt").is_some();
    }

    /// Adds the objects of `data`, an object stream: the number and place of
    /// each, and from `first`, the objects, in order.
    fn unpacked(&mut self, data: Vec<u8>, first: usize) {
        let buffer = self.buffers.len();
        let numbers = Tokens::of(data.get(..first).unwrap_or_default());
        let numbers: Vec<_> = numbers
            .map_while(|(from, to)| number(&data[from..to]))
            .collect();
        let places: Vec<_> = numbers
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| (pair[0], pair[1]))
            .collect();
        for (at, (id, from)) in places.iter().enumerate() {
            let end = places.get(at + 1).map(|(_, next)| first + *next as usize);
            let (from, to) = (first + *from as usize, end.unwrap_or(data.len()));
            if from <= to && to <= data.len() {
                self.objects.insert(*id, (0, Raw { buffer, from, to }));
            }
        }
        self.buffers.push(Cow::Owned(data));
    }

    fn bytes(&self, raw: Raw) -> &[u8] {
        raw.of(&self.buffers[raw.buffer])
    }

    /// `raw` with no stream after it.
    fn value(&self, raw: Raw) -> &[u8] {
        let bytes = self.bytes(raw);
        &bytes[..value_end(bytes, 0).unwrap_or(bytes.len())]
    }

    fn reference(&self, raw: Raw) -> Option<Id> {
        refs(self.bytes(raw)).next()
    }

    /// The object `raw` refers to, or itself if it is an array.
    fn resolved(&self, raw: Raw) -> Option<Raw> {
        match self.bytes(raw).starts_with(b"[") {
            true => Some(raw),
            false => Some(self.objects.get(&self.reference(raw)?.0)?.1),
        }
    }

    fn entries(&self, raw: Raw) -> Vec<Entry<'_>> {
        entries(&self.buffers[raw.buffer], raw)
    }

    /// The catalog, what it has, and the root of its page tree.
    fn catalog(&self) -> Option<(Id, Vec<Entry<'_>>, Id)> {
        let root = self.root?;
        let catalog = self.entries(self.objects.get(&root.0)?.1);
        let tree = self.reference(get(&catalog, b"/Pages")?)?;
        Some((root, catalog, tree))
    }

    /// Every node of the tree under `root`, by number, and its pages in
    /// order, each with its entries and what it inherits.
    fn pages(&self, root: Id) -> (HashSet<u32>, Vec<Page<'_>>) {
        let (mut nodes, mut pages) = (HashSet::new(), Vec::new());
        let mut left = vec![(root, [None; 4])];
        while let Some((id, mut inherited)) = left.pop() {
            let Some((_, node)) = self.objects.get(&id.0) else {
                continue;
            };
            if !nodes.insert(id.0) {
                continue;
            }
            let entries = self.entries(*node);
            let kids = get(&entries, b"/Kids").and_then(|kids| self.resolved(kids));
            let Some(kids) = kids else {
                pages.push((id, entries, inherited));
                continue;
            };
            for (key, value) in INHERITED.iter().zip(&mut inherited) {
                *value = get(&entries, key).or(*value);
            }
            let kids: Vec<_> = refs(self.value(kids)).collect();
            left.extend(kids.into_iter().rev().map(|kid| (kid, inherited)));
        }
        (nodes, pages)
    }
}

impl Raw {
    fn of(self, buffer: &[u8]) -> &[u8] {
        trim(&buffer[self.from..self.to])
    }
}

/// `data`, an object stream of `file` with `entries`, unpacked to at most
/// `most` bytes.
fn unpack(file: &[u8], data: &[u8], entries: &[Entry], most: usize) -> Result<Vec<u8>, String> {
    let is = |key, wanted: &[&[u8]]| {
        get(entries, key).is_none_or(|value| wanted.contains(&value.of(file)))
    };
    if !is(
        b"/Filter",
        &[b"/FlateDecode", b"[/FlateDecode]", b"[ /FlateDecode ]"],
    ) || !is(b"/DecodeParms", &[b"null", b"[null]"])
    {
        return Err("it is packed in a way that lets it only be read whole.".into());
    }
    let mut unpacked = Vec::new();
    let limit = most as u64 + 1;
    // What a damaged stream gives before the damage is kept.
    let _ = match get(entries, b"/Filter") {
        None => data.take(limit).read_to_end(&mut unpacked),
        Some(_) => ZlibDecoder::new(data)
            .take(limit)
            .read_to_end(&mut unpacked),
    };
    match unpacked.len() > most {
        true => Err("it is too large to take pages from.".into()),
        false => Ok(unpacked),
    }
}

type Entry<'a> = (&'a [u8], Raw);
type Page<'a> = (Id, Vec<Entry<'a>>, [Option<Raw>; 4]);

/// The entries of the dictionary `raw` is in `buffer`, or none if it is
/// something else.
fn entries(buffer: &[u8], raw: Raw) -> Vec<Entry<'_>> {
    let bytes = &buffer[raw.from..raw.to];
    let mut tokens = Tokens::of(bytes);
    let mut entries = Vec::new();
    if tokens
        .next()
        .is_none_or(|(from, to)| &bytes[from..to] != b"<<")
    {
        return entries;
    }
    while let Some((from, to)) = tokens.next()
        && bytes[from] == b'/'
    {
        let Some(end) = value_end(bytes, to) else {
            break;
        };
        let value = Raw {
            from: raw.from + to,
            to: raw.from + end,
            ..raw
        };
        entries.push((&bytes[from..to], value));
        tokens.at = end;
    }
    entries
}

fn get(entries: &[Entry], key: &[u8]) -> Option<Raw> {
    let found = entries.iter().find(|(name, _)| *name == key);
    found.map(|(_, value)| *value)
}

/// Where the stream after a dictionary that ends at `end` starts and ends,
/// and where its object goes on.
fn stream(file: &[u8], end: usize, entries: &[Entry]) -> Option<(usize, usize, usize)> {
    const END: &[u8] = b"endstream";
    let (word, from) = Tokens::from(file, end).next()?;
    if &file[word..from] != b"stream" {
        return None;
    }
    let from = match &file[from..] {
        [b'\r', b'\n', ..] => from + 2,
        [b'\r' | b'\n', ..] => from + 1,
        _ => from,
    };
    let length = get(entries, b"/Length").and_then(|length| number(length.of(file)));
    let said = length.map(|length| from.saturating_add(length as usize));
    let said = said.filter(|to| {
        let next = Tokens::from(file, *to).next();
        next.is_some_and(|(at, _)| file[at..].starts_with(END))
    });
    let found = || file[from..].windows(END.len()).position(|part| part == END);
    let to = said.or_else(|| Some(from + found()?)).unwrap_or(file.len());
    let after = Tokens::from(file, to).next().map_or(to, |(_, after)| after);
    Some((from, to, after))
}

/// The name before the `obj` at `at`.
fn id_before(file: &[u8], at: usize) -> Option<Id> {
    let line = &file[at.saturating_sub(24)..at];
    let mut words = line.rsplit(|byte| byte.is_ascii_whitespace());
    let mut next = || words.find(|word| !word.is_empty()).and_then(number);
    let generation = next()?;
    // Bytes that are no part of it may come right before the number.
    Some((next()?, generation))
}

fn number(bytes: &[u8]) -> Option<u32> {
    std::str::from_utf8(trim(bytes)).ok()?.parse().ok()
}

fn trim(bytes: &[u8]) -> &[u8] {
    bytes.trim_ascii()
}

/// The objects `bytes`, a value, refers to.
fn refs(bytes: &[u8]) -> impl Iterator<Item = Id> {
    let mut before = (None, None);
    Tokens::of(bytes).filter_map(move |(from, to)| {
        let token = &bytes[from..to];
        let found = match before {
            (Some(id), Some(generation)) if token == b"R" => Some((id, generation)),
            _ => None,
        };
        before = (before.1, number(token));
        found
    })
}

/// Where the value that starts at `at` ends, if it does.
fn value_end(bytes: &[u8], at: usize) -> Option<usize> {
    let mut tokens = Tokens::from(bytes, at);
    let mut depth = 0usize;
    loop {
        let (from, to) = tokens.next()?;
        match &bytes[from..to] {
            b"<<" | b"[" => depth += 1,
            b">>" | b"]" => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth > 0 {
            continue;
        }
        // `12 0 R` is one value.
        let mut next = tokens.clone();
        let mut word = || next.next().map(|(from, to)| &bytes[from..to]);
        let reference = number(&bytes[from..to]).is_some()
            && word().and_then(number).is_some()
            && word() == Some(b"R");
        return Some(if reference { next.at } else { to });
    }
}

/// The tokens of PDF's syntax: where each starts and ends.
#[derive(Clone)]
struct Tokens<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Tokens<'a> {
    fn of(bytes: &'a [u8]) -> Self {
        Self::from(bytes, 0)
    }

    fn from(bytes: &'a [u8], at: usize) -> Self {
        Self { bytes, at }
    }

    /// Where the first byte from `at` that `is` so is, or the end.
    fn until(&self, at: usize, is: impl Fn(u8) -> bool) -> usize {
        let rest = self.bytes.get(at..).unwrap_or_default();
        let found = rest.iter().position(|byte| is(*byte));
        found.map_or(self.bytes.len(), |found| at + found)
    }

    /// Where the text in parentheses that opens at `at` ends.
    fn text_end(&self, at: usize) -> usize {
        let (mut depth, mut escaped) = (0usize, false);
        for (n, byte) in self.bytes[at..].iter().enumerate() {
            match byte {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'(' => depth += 1,
                b')' if depth == 1 => return at + n + 1,
                b')' => depth -= 1,
                _ => {}
            }
        }
        self.bytes.len()
    }
}

impl Iterator for Tokens<'_> {
    type Item = (usize, usize);

    fn next(&mut self) -> Option<Self::Item> {
        let space = |byte: u8| byte.is_ascii_whitespace() || byte == 0;
        let mut from = self.until(self.at, |byte| !space(byte));
        while self.bytes.get(from) == Some(&b'%') {
            from = self.until(from, |byte| byte == b'\n' || byte == b'\r');
            from = self.until(from, |byte| !space(byte));
        }
        let rest = self.bytes.get(from..)?;
        let to = match rest {
            [] => return None,
            [b'<', b'<', ..] | [b'>', b'>', ..] => from + 2,
            [b'(', ..] => self.text_end(from),
            [b'<', ..] => (self.until(from, |byte| byte == b'>') + 1).min(self.bytes.len()),
            [b'[' | b']' | b'>' | b')' | b'{' | b'}', ..] => from + 1,
            _ => self.until(from + 1, |byte| {
                space(byte) || b"()<>[]{}/%".contains(&byte)
            }),
        };
        self.at = to;
        Some((from, to))
    }
}

/// A PDF as it is written, and where each of its objects is.
#[derive(Default)]
struct Out {
    bytes: Vec<u8>,
    places: HashMap<u32, (u32, usize)>,
}

impl Out {
    fn has(&self, id: u32) -> bool {
        self.places.contains_key(&id)
    }

    fn open(&mut self, id: Id) {
        if self.bytes.is_empty() {
            self.bytes.extend(b"%PDF-1.7\n");
        }
        self.places.insert(id.0, (id.1, self.bytes.len()));
        self.bytes
            .extend(format!("{} {} obj\n", id.0, id.1).bytes());
    }

    fn entry(&mut self, key: &[u8], value: &[u8]) {
        self.bytes.extend(key);
        self.bytes.push(b' ');
        self.bytes.extend(value);
    }

    fn close(&mut self) -> Result<(), String> {
        self.bytes.extend(b"\nendobj\n");
        match self.bytes.len() > MOST {
            true => Err("those pages are too large.".into()),
            false => Ok(()),
        }
    }

    fn end(mut self, root: Id) -> Vec<u8> {
        let at = self.bytes.len();
        let mut places: Vec<_> = self.places.into_iter().collect();
        places.sort_unstable();
        self.bytes.extend(b"xref\n0 1\n0000000000 65535 f \n");
        for (id, (generation, place)) in &places {
            let line = format!("{id} 1\n{place:010} {generation:05} n \n");
            self.bytes.extend(line.bytes());
        }
        let size = places.last().map_or(0, |(id, _)| u64::from(*id) + 1);
        let trailer = format!("trailer\n<</Size {size}/Root {} {} R>>\n", root.0, root.1);
        self.bytes.extend(trailer.bytes());
        self.bytes
            .extend(format!("startxref\n{at}\n%%EOF\n").bytes());
        self.bytes
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::Compression;
    use flate2::write::ZlibEncoder;

    use super::*;

    /// A PDF whose pages, 61 and 62 wide, are in an object stream that
    /// starts with `pad` spaces, and inherit what they use.
    fn packed(pad: usize) -> Vec<u8> {
        let objects = [
            "<</Type/Pages/Kids[3 0 R 6 0 R]/Count 2/Resources<</Font<</F 5 0 R>>>>>>",
            "<</Type/Page/Parent 2 0 R/MediaBox[0 0 61 9]/Annots[<</P 6 0 R/T(\\) 7 0 R)>>]>>",
            "<</Type/Font/Name/F>>",
            "<</Type/Page/Parent 2 0 R/MediaBox[0 0 62 9]/Contents 7 0 R>>",
        ];
        let (mut table, mut body) = (String::new(), " ".repeat(pad));
        for (id, object) in [2, 3, 5, 6].iter().zip(objects) {
            table += &format!("{id} {} ", body.len());
            body += object;
        }
        let mut data = ZlibEncoder::new(Vec::new(), Compression::fast());
        data.write_all((table.clone() + &body).as_bytes()).unwrap();
        let data = data.finish().unwrap();
        let mut pdf = b"%PDF-1.5\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n".to_vec();
        pdf.extend(b"7 0 obj<</Length 8 0 R>>stream\nq Q\nendstream endobj 8 0 obj 3 endobj\n");
        let (first, length) = (table.len(), data.len());
        let head = format!("/N 4/First {first}/Filter/FlateDecode/Length {length}");
        pdf.extend(format!("4 0 obj<</Type/ObjStm{head}>>stream\n").bytes());
        pdf.extend(data);
        pdf.extend(b"\nendstream endobj\n9 0 obj<</Type/XRef/Root 1 0 R>>stream\n\nendstream");
        pdf
    }

    fn has(pdf: &[u8], wanted: &str) -> bool {
        String::from_utf8_lossy(pdf).contains(wanted)
    }

    #[test]
    fn a_page_keeps_what_it_uses_and_inherits_and_no_other_page() {
        let first = pages(&packed(0), 1, Some(1)).unwrap();
        assert!(has(&first, "/Count 1/Kids[3 0 R ]"));
        assert!(has(&first, "/Resources <</Font<</F 5 0 R>>>>"));
        assert!(has(&first, "5 0 obj\n<</Type/Font"));
        assert!(!has(&first, "\n6 0 obj") && !has(&first, "\n7 0 obj"));

        let second = pages(&packed(0), 2, None).unwrap();
        assert!(has(&second, "/Kids[6 0 R ]") && has(&second, "stream\nq Q\nendstream"));
        assert!(has(&second, "\n8 0 obj"), "the length of its content");
        assert_eq!(pages(&second, 1, None).unwrap(), second);
    }

    #[test]
    fn a_pdf_that_cannot_be_cut_says_why() {
        let why = |pdf: &[u8]| pages(pdf, 1, None).unwrap_err();
        assert_eq!(why(&packed(MOST)), "it is too large to take pages from.");
        assert_eq!(why(b"%PDF-1.7 1 0 obj<<"), "it is not a valid PDF.");
        let locked = [&packed(0), &b" trailer<</Encrypt 9 0 R>>"[..]].concat();
        assert_eq!(
            why(&locked),
            "it is encrypted, so it can only be read whole."
        );
        let looped = b"1 0 obj<</Pages 2 0 R>>2 0 obj<</Kids[2 0 R]>>trailer<</Root 1 0 R>>";
        assert_eq!(why(looped), "it has 0 pages.");
    }
}
