use substructure::{Node, NodeId};

use crate::{Config, File, Input, Kind, prompts};

impl Config {
    /// Where the path `nodes` is compacted before the model is asked again,
    /// if it is: at its tip once its last answer's `tokens` are more than
    /// `compact_at` of the model's context and, if its first answer's are
    /// known and were too, at least a quarter of the context more than
    /// those; and after an `overflow`, at the last answer's parent, whose
    /// request fit, if another answer comes before it. Never if
    /// `compact_at` is 0.
    pub fn compacts(&self, nodes: &[Node], overflow: bool) -> Option<NodeId> {
        if self.compact_at == 0.0 {
            return None;
        }
        let mut answers = nodes.iter().filter(|node| node.body["role"] == "assistant");
        let first = answers.next()?;
        let last = answers.next_back();
        if overflow {
            return last?.parent.clone();
        }
        let tokens = |node: &Node| node.body["tokens"].as_u64();
        let last = tokens(last.unwrap_or(first))?;
        let context = self.limits.context?;
        let over = |tokens: u64| tokens as f64 > self.compact_at * context as f64;
        let grown = tokens(first)
            .is_none_or(|first| !over(first) || last >= first.saturating_add(context / 4));
        let compacts = over(last) && grown;
        nodes.last().filter(|_| compacts).map(|tip| tip.id.clone())
    }

    /// `file` is sent to the model whole: text, if not over `limit` bytes,
    /// or a file of a type the model takes, within its limits. Never one
    /// that is empty.
    pub fn shows(&self, file: &File, limit: Option<u64>) -> bool {
        let size = file.bytes.len() as u64;
        match Kind::of(file.mime) {
            _ if size == 0 => false,
            Some(Kind::Text) => limit.is_none_or(|max| size <= max),
            Some(Kind::Image | Kind::Pdf) => self.refuses(file).is_none(),
            None => false,
        }
    }

    /// Why the model can't be sent `file`, an image or a PDF. None for any
    /// other file.
    pub fn refuses(&self, file: &File) -> Option<String> {
        let (input, max, named) = match Kind::of(file.mime)? {
            Kind::Image => (Input::Image, self.limits.max_image, "image"),
            Kind::Pdf => (Input::Pdf, self.limits.max_pdf, "PDF"),
            Kind::Text => return None,
        };
        let size = file.bytes.len() as u64;
        if !self.limits.takes(input) {
            Some(prompts::no_input(named))
        } else if max.is_some_and(|max| size.div_ceil(3) * 4 > max) {
            Some(prompts::TOO_LARGE.into())
        } else if !file.looks_right() {
            Some(prompts::not_a(file.mime))
        } else {
            None
        }
    }
}
