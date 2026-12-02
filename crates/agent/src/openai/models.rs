/// Reasoning models refuse a temperature, except GPT-5.1 and later at
/// effort `none`.
pub fn takes_temperature(model: &str, effort: Option<&str>) -> bool {
    match effort {
        None => !reasons(model),
        Some("none") => gpt(model).is_some_and(|(major, minor, _)| (major, minor) >= (5, 1)),
        Some(_) => false,
    }
}

/// The o-series, and GPT-5 and later but for `gpt-5-chat`.
fn reasons(model: &str) -> bool {
    if let Some(rest) = model.strip_prefix('o') {
        let (major, rest) = digits(rest);
        if !major.is_empty() && (rest.is_empty() || rest.starts_with('-')) {
            return true;
        }
    }
    gpt(model).is_some_and(|(major, minor, variant)| {
        major >= 5 && !(minor == 0 && variant.starts_with("-chat"))
    })
}

/// `gpt-5.1-mini` is (5, 1, "-mini").
fn gpt(model: &str) -> Option<(u32, u32, &str)> {
    let (major, rest) = digits(model.strip_prefix("gpt-")?);
    let major = major.parse().ok()?;
    let Some(rest) = rest.strip_prefix('.') else {
        return Some((major, 0, rest));
    };
    let (minor, rest) = digits(rest);
    Some((major, minor.parse().ok()?, rest))
}

fn digits(s: &str) -> (&str, &str) {
    s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()))
}
