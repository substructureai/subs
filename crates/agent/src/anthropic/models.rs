/// What a model accepts.
#[derive(Clone, Copy)]
pub struct Rules {
    pub max_output: u64,
    pub temperature: bool,
    /// Thinks with `{"type": "adaptive"}` when given an effort.
    pub adaptive: bool,
    /// Thinks unless sent `{"type": "disabled"}`.
    pub thinks_unasked: bool,
}

const DEFAULT_ON: Rules = Rules::new(128_000, false, true, true);
const CURRENT: Rules = Rules::new(128_000, false, true, false);
const SAMPLING: Rules = Rules::new(128_000, true, true, false);
const LEGACY: Rules = Rules::new(64_000, true, false, false);
const UNKNOWN: Rules = Rules::new(u64::MAX, false, true, false);

#[rustfmt::skip]
const MODELS: &[(&str, (u32, u32), Rules)] = &[
    ("fable",  (0, 0), CURRENT),
    ("mythos", (0, 0), CURRENT),
    ("opus",   (5, 0), DEFAULT_ON),
    ("opus",   (4, 7), CURRENT),
    ("opus",   (4, 6), SAMPLING),
    ("opus",   (4, 5), LEGACY),
    ("sonnet", (5, 0), DEFAULT_ON),
    ("sonnet", (4, 6), SAMPLING),
    ("sonnet", (4, 5), LEGACY),
    ("haiku",  (4, 5), LEGACY),
];

impl Rules {
    const fn new(max_output: u64, temperature: bool, adaptive: bool, thinks_unasked: bool) -> Self {
        Self {
            max_output,
            temperature,
            adaptive,
            thinks_unasked,
        }
    }

    pub fn of(model: &str) -> Self {
        MODELS
            .iter()
            .find(|(family, since, _)| version(model, family).is_some_and(|v| v >= *since))
            .map_or(UNKNOWN, |(_, _, rules)| *rules)
    }
}

/// `claude-opus-4-5-20251101` is (4, 5); a date is not a minor version.
fn version(model: &str, family: &str) -> Option<(u32, u32)> {
    let prefix = format!("claude-{family}-");
    let at = model.find(&prefix)?;
    let mut parts = model[at + prefix.len()..].split('-');
    let major = parts.next()?.parse().ok()?;
    let minor = parts
        .next()
        .filter(|p| p.len() <= 2)
        .and_then(|p| p.parse().ok())
        .unwrap_or(0);
    Some((major, minor))
}
