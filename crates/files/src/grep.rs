use std::borrow::Cow;
use std::sync::Arc;

use globset::{GlobBuilder, GlobMatcher};
use regex::{Regex, RegexBuilder};

use crate::tree::clean;
use crate::{Entry, Error};

/// The most characters of a line shown.
const COLUMNS: usize = 500;

/// A search of the text files of a [`Corpus`], as ripgrep searches a
/// directory.
#[derive(Clone, Debug, Default)]
pub struct Grep {
    /// A regular expression, matched within a line unless `multiline`.
    pub pattern: String,
    /// The file or directory to search, `""` for all.
    pub path: String,
    /// Which files: one with no `/` matches names, and `!` leaves out those
    /// it matches.
    pub glob: Option<String>,
    pub ignore_case: bool,
    /// Matches may span lines, and `.` matches the end of one.
    pub multiline: bool,
    pub show: Show,
    /// How many of the lines it shows are left out first, and the most it
    /// then gives.
    pub skip: usize,
    pub most: usize,
}

impl Grep {
    /// The most lines to give when asked for `limit`: 250 if not said, and
    /// for 0, all.
    pub fn most(limit: Option<usize>) -> usize {
        match limit {
            None => 250,
            Some(0) => usize::MAX - 1,
            Some(limit) => limit,
        }
    }
}

/// What a search shows, a line for each.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Show {
    /// `path:line:text` for a line that matches, and `path-line-text` for
    /// those `before` and `after` it.
    Lines { before: u64, after: u64 },
    /// The path of each file with a match.
    Files,
    /// `path:count`, of the lines that match.
    Counts,
}

impl Default for Show {
    fn default() -> Self {
        Show::Lines {
            before: 0,
            after: 0,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Found {
    pub lines: Vec<String>,
    /// Whether there were more.
    pub more: bool,
}

impl Found {
    /// What a model is told `grep` found, in at most `bytes`, and how to go
    /// on if there is more.
    pub fn said(&self, grep: &Grep, bytes: usize) -> String {
        let mut size = 0;
        let fit = self.lines.iter().take_while(|line| {
            size += line.len() + 1;
            size <= bytes
        });
        let shown = fit.count();
        if shown == self.lines.len() && !self.more {
            return match (shown, grep.skip) {
                (0, 0) => "No matches.".into(),
                (0, _) => "No more matches.".into(),
                _ => self.lines.join("\n"),
            };
        }
        let lines = self.lines.get(..shown).unwrap_or_default().join("\n");
        let next = grep.skip + shown;
        format!("{lines}\n[There is more. Narrow the search, or go on with offset {next}.]")
    }
}

/// A tree's text files in memory, by path, to search again and again.
#[derive(Clone, Default)]
pub struct Corpus {
    docs: Vec<Doc>,
}

#[derive(Clone)]
pub struct Doc {
    pub path: String,
    pub entry: Entry,
    pub text: Arc<str>,
}

impl Corpus {
    pub fn new(mut docs: Vec<Doc>) -> Self {
        docs.sort_by(|one, other| one.path.cmp(&other.path));
        Self { docs }
    }

    pub fn docs(&self) -> &[Doc] {
        &self.docs
    }

    /// The bytes of its text.
    pub fn size(&self) -> usize {
        self.docs.iter().map(|doc| doc.text.len()).sum()
    }

    pub fn grep(&self, grep: &Grep) -> Result<Found, Error> {
        search(&[("", self)], grep)
    }
}

/// What `grep` finds in each of `parts`, in order: the directory its files
/// are in, `""` for the top, and the files.
pub fn search(parts: &[(&str, &Corpus)], grep: &Grep) -> Result<Found, Error> {
    let bad = |error: regex::Error| Error::BadPattern(error.to_string());
    let regex = RegexBuilder::new(&grep.pattern)
        .case_insensitive(grep.ignore_case)
        .multi_line(true)
        .dot_matches_new_line(grep.multiline)
        .build()
        .map_err(bad)?;
    let glob = grep.glob.as_deref().map(Glob::new).transpose()?;
    let under = clean(&grep.path)?;
    let mut shown = Shown {
        lines: Vec::new(),
        left: grep.skip,
        most: grep.most,
    };
    let mut any = under.is_empty();
    let docs = parts
        .iter()
        .flat_map(|(dir, corpus)| corpus.docs.iter().map(move |doc| (*dir, doc)));
    for (dir, doc) in docs {
        let path = match dir {
            "" => Cow::from(&doc.path),
            dir => Cow::from(format!("{dir}/{}", doc.path)),
        };
        let Some(name) = below(&path, &under) else {
            continue;
        };
        any = true;
        if glob.as_ref().is_some_and(|glob| !glob.takes(name)) {
            continue;
        }
        let text = &*doc.text;
        let mut matches = Matches::new(&regex, text, grep.multiline);
        match grep.show {
            Show::Files if matches.next().is_some() => shown.push(|| path.to_string()),
            Show::Files => {}
            Show::Counts => match matches.count() {
                0 => {}
                count => shown.push(|| format!("{path}:{count}")),
            },
            Show::Lines { before, after } => shown.context(&path, text, matches, before, after),
        }
        if shown.full() {
            shown.lines.truncate(grep.most);
            return Ok(Found {
                lines: shown.lines,
                more: true,
            });
        }
    }
    match any {
        true => Ok(Found {
            lines: shown.lines,
            more: false,
        }),
        false => Err(Error::NoText(under)),
    }
}

/// `path` below directory `under`, or its name if it is the file `under`.
fn below<'a>(path: &'a str, under: &str) -> Option<&'a str> {
    match path.strip_prefix(under)? {
        "" => path.rsplit('/').next(),
        rest if under.is_empty() => Some(rest),
        rest => rest.strip_prefix('/'),
    }
}

struct Glob {
    matcher: GlobMatcher,
    leaves_out: bool,
}

impl Glob {
    fn new(glob: &str) -> Result<Self, Error> {
        let bad = |error: globset::Error| Error::BadGlob(glob.to_owned(), error.kind().to_string());
        let (leaves_out, pattern) = match glob.strip_prefix('!') {
            Some(pattern) => (true, pattern),
            None => (false, glob),
        };
        let pattern = match pattern.strip_prefix('/') {
            Some(anchored) => anchored.to_owned(),
            None if pattern.contains('/') => pattern.to_owned(),
            None => format!("**/{pattern}"),
        };
        let glob = GlobBuilder::new(&pattern).literal_separator(true).build();
        Ok(Self {
            matcher: glob.map_err(bad)?.compile_matcher(),
            leaves_out,
        })
    }

    fn takes(&self, path: &str) -> bool {
        self.matcher.is_match(path) != self.leaves_out
    }
}

/// A line of a text: its number, from 1, and where it starts.
#[derive(Clone, Copy)]
struct Line {
    number: u64,
    start: usize,
}

impl Line {
    fn text<'a>(&self, text: &'a str) -> &'a str {
        let rest = text.get(self.start..).unwrap_or_default();
        rest.split('\n').next().unwrap_or_default()
    }

    /// The line after it, if there is one.
    fn next(&self, text: &str) -> Option<Line> {
        let start = self.start + self.text(text).len() + 1;
        (start < text.len()).then_some(Line {
            number: self.number + 1,
            start,
        })
    }
}

/// The lines of a text with a match, in order. The whole text is searched
/// at once, which is much faster than each line. So a match that is found
/// may span lines, and then its first line is searched alone.
struct Matches<'a> {
    regex: &'a Regex,
    text: &'a str,
    multiline: bool,
    /// The first line not yet searched.
    at: Option<Line>,
    /// Where the last match ends, if it goes on past the line given.
    until: usize,
}

impl<'a> Matches<'a> {
    fn new(regex: &'a Regex, text: &'a str, multiline: bool) -> Self {
        let first = Line {
            number: 1,
            start: 0,
        };
        Self {
            regex,
            text,
            multiline,
            at: (!text.is_empty()).then_some(first),
            until: 0,
        }
    }
}

impl Matches<'_> {
    /// Sets where the last match that starts on `line`, at `from` or after,
    /// ends.
    fn reach(&mut self, line: Line, mut from: usize) {
        let end = line.start + line.text(self.text).len();
        while from <= end
            && let Some(found) = self.regex.find_at(self.text, from)
            && found.start() <= end
        {
            self.until = self.until.max(found.end());
            let rest = self.text.get(found.end()..).unwrap_or_default();
            let step = match found.is_empty() {
                true => rest.chars().next().map_or(1, char::len_utf8),
                false => 0,
            };
            from = found.end() + step;
        }
    }
}

impl Iterator for Matches<'_> {
    type Item = Line;

    fn next(&mut self) -> Option<Line> {
        loop {
            let at = self.at?;
            if at.start < self.until {
                self.at = at.next(self.text);
                self.reach(at, self.until);
                return Some(at);
            }
            let Some(found) = self.regex.find_at(self.text, at.start) else {
                self.at = None;
                return None;
            };
            let skipped = self.text.get(at.start..found.start())?;
            let line = Line {
                number: at.number + skipped.bytes().filter(|byte| *byte == b'\n').count() as u64,
                start: skipped
                    .rfind('\n')
                    .map_or(at.start, |end| at.start + end + 1),
            };
            // An empty match after the last line's end is on no line.
            if line.start >= self.text.len() {
                self.at = None;
                return None;
            }
            self.at = line.next(self.text);
            if self.multiline {
                self.reach(line, found.start());
                return Some(line);
            }
            let end = line.start + line.text(self.text).len();
            if found.end() <= end || self.regex.is_match(line.text(self.text)) {
                return Some(line);
            }
        }
    }
}

struct Shown {
    lines: Vec<String>,
    /// How many are still to be left out.
    left: usize,
    most: usize,
}

impl Shown {
    fn push(&mut self, line: impl FnOnce() -> String) {
        match self.left {
            0 => self.lines.push(line()),
            _ => self.left -= 1,
        }
    }

    fn full(&self) -> bool {
        self.lines.len() > self.most
    }

    /// Shows `matches` of file `path`, and the lines around each.
    fn context(&mut self, path: &str, text: &str, matches: Matches, before: u64, after: u64) {
        let mut matches = matches.peekable();
        // The last line shown.
        let mut last: Option<Line> = None;
        while let Some(found) = matches.next() {
            let from = found.number.saturating_sub(before).max(1);
            let from = last.map_or(from, |last| from.max(last.number + 1));
            let apart = match last {
                Some(last) => from > last.number + 1,
                None => !self.lines.is_empty(),
            };
            if apart && before + after > 0 {
                self.push(|| "--".to_owned());
            }
            let mut line = found;
            while line.number > from {
                let above = text.get(..line.start - 1).unwrap_or_default();
                line = Line {
                    number: line.number - 1,
                    start: above.rfind('\n').map_or(0, |end| end + 1),
                };
            }
            let next = matches.peek().map_or(u64::MAX, |next| next.number);
            let to = (found.number + after).min(next - 1);
            loop {
                let (number, shown) = (line.number, cut(line.text(text)));
                self.push(|| match number == found.number {
                    true => format!("{path}:{number}:{shown}"),
                    false => format!("{path}-{number}-{shown}"),
                });
                last = Some(line);
                if self.full() {
                    return;
                }
                match line.next(text).filter(|line| line.number <= to) {
                    Some(next) => line = next,
                    None => break,
                }
            }
        }
    }
}

fn cut(line: &str) -> String {
    let line = line.strip_suffix('\r').unwrap_or(line);
    match line.char_indices().nth(COLUMNS) {
        Some((end, _)) => format!("{}…", line.get(..end).unwrap_or_default()),
        None => line.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn corpus(files: &[(&str, &str)]) -> Corpus {
        let docs = files.iter().map(|(path, text)| Doc {
            path: path.to_string(),
            entry: Entry::file("", text.as_bytes(), None),
            text: (*text).into(),
        });
        Corpus::new(docs.collect())
    }

    fn found(files: &[(&str, &str)], grep: Grep) -> Vec<String> {
        corpus(files)
            .grep(&Grep { most: 100, ..grep })
            .unwrap()
            .lines
    }

    fn pattern(pattern: &str) -> Grep {
        Grep {
            pattern: pattern.into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_match_is_within_a_line_unless_multiline() {
        let files = [("a", "foo\nbar\nfoo bar\n")];
        assert_eq!(found(&files, pattern(r"foo\s+bar")), ["a:3:foo bar"]);
        assert_eq!(
            found(&files, pattern("^$")),
            [""; 0],
            "no line after the last"
        );
        let spans = Grep {
            multiline: true,
            ..pattern(r"foo\s+bar")
        };
        assert_eq!(found(&files, spans), ["a:1:foo", "a:2:bar", "a:3:foo bar"]);
    }

    #[test]
    fn a_match_that_starts_where_another_ends_is_found() {
        let spans = Grep {
            multiline: true,
            ..pattern(r"\{\n.*return")
        };
        let files = [("a", "f {\n return {\n return 1\nend\n")];
        let lines = ["a:1:f {", "a:2: return {", "a:3: return 1"];
        assert_eq!(found(&files, spans), lines);
    }

    #[test]
    fn lines_around_matches_are_shown_once_and_gaps_marked() {
        let files = [("a", "1\nx\n3\nx\n5\n6\n7\nx"), ("b", "x\n")];
        let around = Grep {
            show: Show::Lines {
                before: 1,
                after: 1,
            },
            ..pattern("x")
        };
        let lines = [
            "a-1-1", "a:2:x", "a-3-3", "a:4:x", "a-5-5", "--", "a-7-7", "a:8:x", "--", "b:1:x",
        ];
        assert_eq!(found(&files, around), lines);
    }

    #[test]
    fn a_path_and_a_glob_say_which_files() {
        let files = [
            ("a.ts", "x"),
            ("src/b.ts", "x"),
            ("src/c.md", "x"),
            ("src2/d.ts", "x"),
        ];
        let paths = |path: &str, glob: Option<&str>| {
            let grep = Grep {
                path: path.into(),
                glob: glob.map(str::to_owned),
                show: Show::Files,
                ..pattern("x")
            };
            found(&files, grep)
        };
        assert_eq!(paths("src", None), ["src/b.ts", "src/c.md"]);
        assert_eq!(paths("src/b.ts", None), ["src/b.ts"]);
        assert_eq!(paths("", Some("*.ts")), ["a.ts", "src/b.ts", "src2/d.ts"]);
        assert_eq!(paths("", Some("src/*.{ts,md}")), ["src/b.ts", "src/c.md"]);
        assert_eq!(paths("", Some("!*.ts")), ["src/c.md"]);
    }

    #[test]
    fn a_page_of_results_goes_on_from_the_last() {
        let files = [("a", "x\nx\nx\n"), ("b", "x\n")];
        let page = |skip| {
            let grep = Grep {
                skip,
                most: 2,
                ..pattern("x")
            };
            corpus(&files).grep(&grep).unwrap()
        };
        assert_eq!((page(0).lines.len(), page(0).more), (2, true));
        assert_eq!(
            (page(2).lines, page(2).more),
            (vec!["a:3:x".into(), "b:1:x".into()], false)
        );
    }
}
