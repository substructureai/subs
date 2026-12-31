use std::num::NonZeroU64;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use rmcp::model::{ContentBlock, EmbeddedResource, ResourceContents};
use schemars::JsonSchema;
use serde::Deserialize;
use substructure_files::{Entry, Show, as_text, slice};
use substructure_volumes::{Error, Snapshot};
use tokio::task::spawn_blocking;

use crate::pdf::pages;
use crate::tool::{Asked, Failed};
use crate::{Host, Opened};

/// The most entries one `file_list` lists.
const LISTED: usize = 1000;

/// The largest image shown, in bytes.
const IMAGE: u64 = 4 << 20;

/// The images a model can be shown.
const IMAGES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];

/// What a PDF starts with.
const PDF: &[u8] = b"%PDF-";

/// The largest PDF given at once, in bytes: in base64, an answer MCP clients
/// take.
const LARGEST_PDF: usize = 11 << 20;

/// The most snapshots one `file_history` lists.
const SNAPSHOTS: usize = 50;

pub const VOLUME: &str = "The volume the files are in. Your own files if left out.";
const REF: &str = "Which files: a snapshot's id, such as 4f0b8d31, or a branch, such as main. \
    After an edit, the ref its result gave.";

#[derive(Deserialize, JsonSchema)]
pub struct List {
    #[schemars(description = VOLUME)]
    pub volume: Option<String>,
    #[schemars(description = REF)]
    pub r#ref: String,
    /// The folder to list. The top one if left out.
    pub path: Option<String>,
    /// Which files, such as "*.csv" or "**/*.md": `*` matches within a name, and `**` across
    /// folders.
    pub glob: Option<String>,
}

impl<H: Host> Asked<H> for List {
    const NAME: &str = "file_list";
    const ABOUT: &str = "List a folder, or with glob, the files below it whose paths match.";
    const READS: bool = true;

    fn on(&self) -> (Option<&str>, Vec<&str>) {
        (named(&self.volume), vec![&self.r#ref])
    }

    async fn answer(self, _: &H, on: &Opened) -> Result<Vec<ContentBlock>, Failed> {
        let path = self.path.unwrap_or_default();
        let glob = self.glob.as_deref();
        let listed = on
            .all
            .files_in(&on.caller, &on.volume, &self.r#ref, &path, glob)
            .await?;
        let under = |name: &str| match path.trim_matches('/') {
            "" | "." => name.to_owned(),
            dir => format!("{dir}/{name}"),
        };
        let lines = listed.iter().take(LISTED);
        let mut lines: Vec<String> = lines
            .map(|(name, entry)| entry.described(&under(name)))
            .collect();
        match listed.len() {
            0 => lines.push("No files.".into()),
            total if total > LISTED => lines.push(format!(
                "[The first {LISTED} of {total}. List a folder below, or use a glob.]"
            )),
            _ => {}
        }
        text(lines.join("\n"))
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Read {
    #[schemars(description = VOLUME)]
    pub volume: Option<String>,
    #[schemars(description = REF)]
    pub r#ref: String,
    /// The file's path, such as notes/plan.md.
    pub path: String,
    /// The line of a text, or page of a PDF, to start from. The first is 1.
    pub offset: Option<NonZeroU64>,
    /// How many lines or pages to read. As many as fit if left out.
    pub limit: Option<NonZeroU64>,
}

impl<H: Host> Asked<H> for Read {
    const NAME: &str = "file_read";
    const ABOUT: &str = "Read a file: a text, an image, or a PDF.";
    const READS: bool = true;

    fn on(&self) -> (Option<&str>, Vec<&str>) {
        (named(&self.volume), vec![&self.r#ref])
    }

    async fn answer(self, _: &H, on: &Opened) -> Result<Vec<ContentBlock>, Failed> {
        let path = &self.path;
        let found = on
            .all
            .read(&on.caller, &on.volume, &self.r#ref, path)
            .await?;
        let from = self.offset.map_or(1, NonZeroU64::get);
        let limit = self.limit.map(NonZeroU64::get);
        let whole = self.offset.or(self.limit).is_none();
        if found.bytes.starts_with(PDF) {
            return document(path, found.bytes, (!whole).then_some((from, limit))).await;
        }
        let Some(text) = as_text(&found.bytes) else {
            if !whole {
                let why = "has no lines or pages. Leave out offset and limit.";
                return Err(format!("{path} {why}").into());
            }
            return image(path, &found.entry, &found.bytes);
        };
        lines(on, path, text, from, limit)
    }
}

/// `limit` lines of `whole`, the text at `path`, from line `from`, or as
/// many as fit, and a note if they are not all of those asked for.
fn lines(
    on: &Opened,
    path: &str,
    whole: &str,
    from: u64,
    limit: Option<u64>,
) -> Result<Vec<ContentBlock>, Failed> {
    let last = limit.map(|limit| from.saturating_add(limit - 1));
    let read = slice(whole, from, last, on.lines, Some(on.bytes));
    let read = read.map_err(|error| format!("{path}: {error}"))?;
    let more = read.to < last.map_or(read.total, |last| last.min(read.total));
    let (to, total, most) = (read.to, read.total, on.bytes);
    let scripted = on.lines.is_none();
    if let Some(size) = read.cut {
        if scripted {
            return Err(format!(
                "line {from} of {path} is {size} bytes, and a script reads at most {most} at once"
            )
            .into());
        }
        let next = match more {
            true => format!(" Read on from offset {}.", to + 1),
            false => String::new(),
        };
        let shown = read.text.len();
        return text(format!(
            "{}\n[Line {from} is cut: these are the first {shown} of its {size} bytes.{next}]",
            read.text
        ));
    }
    if more && scripted {
        return Err(format!(
            "{path} is {} bytes, and a script reads at most {most} at once. Read it in parts, \
             with offset and limit. It has {total} lines.",
            whole.len()
        )
        .into());
    }
    text(match total {
        0 => "[The file is empty.]".into(),
        _ if more => format!(
            "{}\n[Lines {from}-{to} of {total}. Read on from offset {}.]",
            read.text.trim_end_matches('\n'),
            to + 1
        ),
        _ => read.text.to_owned(),
    })
}

/// The PDF at `path`, or if `part` is given, only `limit` pages of it from
/// `offset`.
async fn document(
    path: &str,
    pdf: Vec<u8>,
    part: Option<(u64, Option<u64>)>,
) -> Result<Vec<ContentBlock>, Failed> {
    let pdf = match part {
        Some((offset, limit)) => {
            let cut = spawn_blocking(move || pages(&pdf, offset, limit)).await;
            let cut = cut.unwrap_or_else(|_| Err("its pages can't be read.".into()));
            cut.map_err(|why| format!("Cannot read {path}: {why}"))?
        }
        None => pdf,
    };
    if pdf.len() > LARGEST_PDF {
        let (size, most) = (pdf.len(), LARGEST_PDF);
        return Err(format!(
            "{path} is {size} bytes, and at most {most} are given at once. Read fewer pages, \
             with offset and limit."
        )
        .into());
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    let pdf = ResourceContents::blob(STANDARD.encode(pdf), name);
    let pdf = EmbeddedResource::new(pdf.with_mime_type("application/pdf"));
    Ok(vec![ContentBlock::Resource(pdf)])
}

#[derive(Deserialize, JsonSchema)]
pub struct Grep {
    #[schemars(description = VOLUME)]
    pub volume: Option<String>,
    #[schemars(description = REF)]
    pub r#ref: String,
    /// The regular expression to search for, in ripgrep's syntax.
    pub pattern: String,
    /// The file or folder to search. Everything if left out.
    pub path: Option<String>,
    /// Which files, such as "*.ts", "*.{js,tsx}" or "src/**".
    pub glob: Option<String>,
    /// content shows the lines that match, files_with_matches the paths of the files, and count
    /// how many lines match in each. content if left out.
    #[serde(default)]
    pub output_mode: Output,
    /// Lines to show before each match.
    #[serde(rename = "-B")]
    pub before: Option<u64>,
    /// Lines to show after each match.
    #[serde(rename = "-A")]
    pub after: Option<u64>,
    /// Lines to show before and after each match.
    #[serde(rename = "-C")]
    pub context: Option<u64>,
    /// Ignore case.
    #[serde(rename = "-i", default)]
    pub ignore_case: bool,
    /// Let a match span lines, where . matches line breaks too.
    #[serde(default)]
    pub multiline: bool,
    /// The most lines of output. 250 if left out, and 0 for no limit.
    pub head_limit: Option<usize>,
    /// How many lines of output to leave out first.
    #[serde(default)]
    pub offset: usize,
}

#[derive(Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Output {
    #[default]
    Content,
    FilesWithMatches,
    Count,
}

impl<H: Host> Asked<H> for Grep {
    const NAME: &str = "Grep";
    const ABOUT: &str = "Search the text of files with a regular expression, as ripgrep does.";
    const READS: bool = true;

    fn on(&self) -> (Option<&str>, Vec<&str>) {
        (named(&self.volume), vec![&self.r#ref])
    }

    async fn answer(self, _: &H, on: &Opened) -> Result<Vec<ContentBlock>, Failed> {
        let around = self.context.unwrap_or(0);
        let grep = substructure_files::Grep {
            pattern: self.pattern,
            path: self.path.unwrap_or_default(),
            glob: self.glob,
            ignore_case: self.ignore_case,
            multiline: self.multiline,
            show: match self.output_mode {
                Output::Content => Show::Lines {
                    before: self.before.unwrap_or(around),
                    after: self.after.unwrap_or(around),
                },
                Output::FilesWithMatches => Show::Files,
                Output::Count => Show::Counts,
            },
            skip: self.offset,
            most: substructure_files::Grep::most(self.head_limit),
        };
        let found = on
            .all
            .grep(&on.caller, &on.volume, &self.r#ref, grep.clone())
            .await?;
        text(found.said(&grep, on.bytes as usize))
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct History {
    #[schemars(description = VOLUME)]
    pub volume: Option<String>,
    /// The last snapshot to list: its id, or a branch, such as main.
    pub r#ref: String,
    /// The file or folder. Every file if left out.
    pub path: Option<String>,
}

impl<H: Host> Asked<H> for History {
    const NAME: &str = "file_history";
    const ABOUT: &str = "List the snapshots that changed a file or folder, latest first.";
    const READS: bool = true;

    fn on(&self) -> (Option<&str>, Vec<&str>) {
        (named(&self.volume), vec![&self.r#ref])
    }

    async fn answer(self, _: &H, on: &Opened) -> Result<Vec<ContentBlock>, Failed> {
        let path = self.path.unwrap_or_default();
        let snapshots = on
            .all
            .history(&on.caller, &on.volume, &self.r#ref, &path, SNAPSHOTS + 1)
            .await?;
        let lines = snapshots.iter().take(SNAPSHOTS);
        let mut lines: Vec<String> = lines.map(Snapshot::to_string).collect();
        match snapshots.len() {
            0 => lines.push("No changes.".into()),
            some if some > SNAPSHOTS => lines.push("[Older ones are left out.]".into()),
            _ => {}
        }
        text(lines.join("\n"))
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct Diff {
    #[schemars(description = VOLUME)]
    pub volume: Option<String>,
    /// The ref with the files before.
    pub from: String,
    /// The ref with the files after.
    pub to: String,
    /// The file or folder. Every file if left out.
    pub path: Option<String>,
}

impl<H: Host> Asked<H> for Diff {
    const NAME: &str = "file_diff";
    const ABOUT: &str = "Show how files differ between two refs, as a unified diff.";
    const READS: bool = true;

    fn on(&self) -> (Option<&str>, Vec<&str>) {
        (named(&self.volume), vec![&self.from, &self.to])
    }

    async fn answer(self, _: &H, on: &Opened) -> Result<Vec<ContentBlock>, Failed> {
        let path = self.path.unwrap_or_default();
        let files = on
            .all
            .diff(&on.caller, &on.volume, &self.from, &self.to, &path)
            .await?;
        let whole: String = files.iter().map(|(_, said)| said.as_str()).collect();
        if whole.is_empty() {
            return text("No differences.".into());
        }
        let shown = slice(&whole, 1, None, on.lines, Some(on.bytes)).map_err(Error::Files)?;
        if shown.is_whole() {
            return text(whole);
        }
        let paths: Vec<&str> = files.iter().map(|(path, _)| path.as_str()).collect();
        if on.lines.is_none() {
            return Err(format!(
                "the diff is {} bytes, and a script gets at most {} at once. Give a path to see \
                 less. {} files differ: {}",
                whole.len(),
                on.bytes,
                paths.len(),
                paths.join(", ")
            )
            .into());
        }
        text(format!(
            "{}[Lines 1-{} of {}. Give a path to see less. The files that differ: {}]",
            shown.text,
            shown.to,
            shown.total,
            paths.join(", ")
        ))
    }
}

/// An image, for a model to look at.
fn image(path: &str, entry: &Entry, bytes: &[u8]) -> Result<Vec<ContentBlock>, Failed> {
    let about = entry.described(path);
    let mime = entry.mime.as_deref();
    match mime.filter(|mime| IMAGES.contains(mime)) {
        Some(mime) if entry.size <= IMAGE => {
            Ok(vec![ContentBlock::image(STANDARD.encode(bytes), mime)])
        }
        Some(_) => Err(format!("{about} is too large to show").into()),
        None => Err(format!("{about} is not text, or an image that can be shown").into()),
    }
}

/// A volume's name, if one is given.
pub fn named(volume: &Option<String>) -> Option<&str> {
    volume.as_deref().filter(|name| !name.is_empty())
}

pub fn text(text: String) -> Result<Vec<ContentBlock>, Failed> {
    Ok(vec![ContentBlock::text(text)])
}
