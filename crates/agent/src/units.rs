use std::time::Duration;

use serde::{Deserialize, Deserializer, de::Error};

const SIZES: [(&str, u64); 4] = [("B", 1), ("KB", 1 << 10), ("MB", 1 << 20), ("GB", 1 << 30)];
const MILLIS: [(&str, u64); 4] = [("ms", 1), ("s", 1000), ("m", 60_000), ("h", 3_600_000)];

/// `T` from `deserializer`, refused if it has a field `T` does not.
pub fn strict<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<T, D::Error> {
    let mut unknown = None;
    let read = serde_ignored::deserialize(deserializer, |path| {
        if let serde_ignored::Path::Map { key, .. } = path {
            unknown.get_or_insert(key);
        }
    })?;
    match unknown {
        Some(field) => Err(D::Error::custom(format!("unknown field `{field}`"))),
        None => Ok(read),
    }
}

/// A size in bytes, written as `"200KB"` or `"32MB"`, a KB being 1024 B.
pub fn size<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    read_size(String::deserialize(deserializer)?)
}

/// A size in bytes, or written as [`size`] reads it, or null.
pub fn some_size<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u64>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Size {
        Bytes(u64),
        Text(String),
    }
    match Option::<Size>::deserialize(deserializer)? {
        Some(Size::Bytes(bytes)) => Ok(Some(bytes)),
        Some(Size::Text(text)) => read_size(text).map(Some),
        None => Ok(None),
    }
}

fn read_size<E: Error>(text: String) -> Result<u64, E> {
    let size = number(&text, &SIZES);
    size.ok_or_else(|| E::custom(format!("{text:?} is not a size, such as \"32MB\"")))
}

/// A size in bytes, or written as [`size`] reads it.
pub fn bytes<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    some_size(deserializer)?.ok_or_else(|| D::Error::custom("a size, such as \"32MB\""))
}

/// A duration in ms, or written as [`duration`] reads it.
pub fn millis<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Millis {
        Number(u64),
        Text(String),
    }
    match Millis::deserialize(deserializer)? {
        Millis::Number(ms) => Ok(ms),
        Millis::Text(text) => {
            let millis = number(&text, &MILLIS);
            millis.ok_or_else(|| {
                D::Error::custom(format!("{text:?} is not a duration, such as \"30s\""))
            })
        }
    }
}

/// A duration written as `"500ms"`, `"30s"`, `"10m"` or `"1h"`.
pub fn duration<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Duration, D::Error> {
    let text = String::deserialize(deserializer)?;
    let millis = number(&text, &MILLIS).map(Duration::from_millis);
    millis.ok_or_else(|| D::Error::custom(format!("{text:?} is not a duration, such as \"30s\"")))
}

/// Digits, then one of `units`.
fn number(text: &str, units: &[(&str, u64)]) -> Option<u64> {
    let (digits, unit) = text.split_at(text.find(|c: char| !c.is_ascii_digit())?);
    let (_, times) = units.iter().find(|(name, _)| *name == unit)?;
    digits.parse::<u64>().ok()?.checked_mul(*times)
}
