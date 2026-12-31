use crate::Error;

/// `bytes` as text: valid UTF-8 with no NUL byte.
pub fn as_text(bytes: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(bytes).ok()?;
    (!text.contains('\0')).then_some(text)
}

/// Its lines: each ends with a newline, but a last one need not.
pub fn count_lines(text: &str) -> u64 {
    let ended = text.bytes().filter(|byte| *byte == b'\n').count() as u64;
    ended + u64::from(!text.is_empty() && !text.ends_with('\n'))
}

/// Lines `from` to `to` of a text, from 1, with their line endings.
#[derive(Debug, PartialEq, Eq)]
pub struct Slice<'a> {
    pub text: &'a str,
    pub from: u64,
    pub to: u64,
    pub total: u64,
    /// How many bytes line `from` has, if it is cut.
    pub cut: Option<usize>,
}

impl Slice<'_> {
    pub fn is_whole(&self) -> bool {
        self.from <= 1 && self.to == self.total && self.cut.is_none()
    }
}

/// Lines `from` to `to` of `text`, or to its end, at most `max_lines` of
/// them and `max_bytes`, ending at a whole line. A first line over
/// `max_bytes` is cut at a character. Refused if `from` is past the end.
pub fn slice(
    text: &str,
    from: u64,
    to: Option<u64>,
    max_lines: Option<u64>,
    max_bytes: Option<u64>,
) -> Result<Slice<'_>, Error> {
    let total = count_lines(text);
    let from = from.max(1);
    if from > total.max(1) {
        return Err(Error::PastEnd(total));
    }
    if let Some(to) = to.filter(|to| *to < from) {
        return Err(Error::Backwards(from, to));
    }
    let mut to = to.unwrap_or(total).min(total);
    if let Some(most) = max_lines {
        to = to.min(from.saturating_add(most.max(1) - 1));
    }
    let starts = line_starts(text);
    let at = |line: u64| starts.get(line as usize - 1).copied().unwrap_or(text.len());
    let start = at(from);
    let mut end = if to < from { start } else { at(to + 1) };
    let mut cut = None;
    if let Some(most) = max_bytes.map(|most| most as usize)
        && end - start > most
    {
        let lines = (from..=to).rev().map(|line| (line, at(line + 1)));
        match lines.into_iter().find(|(_, end)| end - start <= most) {
            Some((line, fits)) => (to, end) = (line, fits),
            None => {
                cut = Some(at(from + 1) - start);
                (to, end) = (from, start + most);
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
            }
        }
    }
    Ok(Slice {
        text: &text[start..end],
        from,
        to,
        total,
        cut,
    })
}

/// Where each line of `text` starts.
fn line_starts(text: &str) -> Vec<usize> {
    let ends = text.match_indices('\n').map(|(at, _)| at + 1);
    let starts = std::iter::once(0).chain(ends.filter(|at| *at < text.len()));
    starts.collect()
}

/// `text` with `old` replaced by `new`, and how many times: once, which
/// `old` must match exactly, or with `all`, at every match. Refused if
/// `old` is empty, is not there, or without `all`, is there more than
/// once.
pub fn replace(text: &str, old: &str, new: &str, all: bool) -> Result<(String, usize), Error> {
    if old.is_empty() {
        return Err(Error::EmptyOld);
    }
    match text.matches(old).count() {
        0 => Err(Error::NoMatch),
        1 => Ok((text.replacen(old, new, 1), 1)),
        n if all => Ok((text.replace(old, new), n)),
        n => Err(Error::Matches(n)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_counted_with_or_without_a_last_newline() {
        assert_eq!(count_lines(""), 0);
        assert_eq!(count_lines("a"), 1);
        assert_eq!(count_lines("a\n"), 1);
        assert_eq!(count_lines("a\nb"), 2);
        assert_eq!(count_lines("\n\n"), 2);
    }

    #[test]
    fn text_is_utf8_with_no_nul() {
        assert_eq!(as_text(b"id,total\n"), Some("id,total\n"));
        assert_eq!(as_text(b"a\0b"), None);
        assert_eq!(as_text(&[0xff, 0xfe]), None);
    }

    #[test]
    fn a_slice_keeps_line_endings_and_stops_at_a_whole_line() {
        let text = "one\r\ntwo\nthree\nfour";
        let read = slice(text, 2, Some(3), None, None).unwrap();
        assert_eq!(
            (read.text, read.from, read.to, read.total),
            ("two\nthree\n", 2, 3, 4)
        );
        let read = slice(text, 1, None, None, None).unwrap();
        assert!(read.is_whole());
        assert_eq!(read.text, text);
        let read = slice(text, 1, None, Some(2), None).unwrap();
        assert_eq!((read.text, read.to), ("one\r\ntwo\n", 2));
        let read = slice(text, 2, None, None, Some(12)).unwrap();
        assert_eq!((read.text, read.to), ("two\nthree\n", 3));
        let read = slice(text, 4, Some(9), None, None).unwrap();
        assert_eq!((read.text, read.to), ("four", 4));
    }

    #[test]
    fn a_first_line_over_the_bytes_is_cut_at_a_character() {
        let read = slice("ééé\nx", 1, None, None, Some(3)).unwrap();
        assert_eq!((read.text, read.from, read.to), ("é", 1, 1));
        assert_eq!(read.cut, Some(7));
        let read = slice("ééé", 1, None, None, Some(3)).unwrap();
        assert!(!read.is_whole());
    }

    #[test]
    fn a_slice_past_the_end_is_refused_but_an_empty_text_reads() {
        assert_eq!(slice("a\nb", 3, None, None, None), Err(Error::PastEnd(2)));
        assert_eq!(
            slice("a\nb", 2, Some(1), None, None),
            Err(Error::Backwards(2, 1))
        );
        let read = slice("", 1, None, None, None).unwrap();
        assert_eq!((read.text, read.to, read.total), ("", 0, 0));
    }

    #[test]
    fn replace_takes_one_match_or_all() {
        assert_eq!(replace("a b a", "b", "c", false), Ok(("a c a".into(), 1)));
        assert_eq!(replace("a b a", "a", "c", false), Err(Error::Matches(2)));
        assert_eq!(replace("a b a", "a", "c", true), Ok(("c b c".into(), 2)));
        assert_eq!(replace("a", "z", "c", true), Err(Error::NoMatch));
        assert_eq!(replace("a", "", "c", true), Err(Error::EmptyOld));
    }
}
