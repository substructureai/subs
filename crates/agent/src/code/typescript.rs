use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};

/// How deep a schema is read before the rest is `unknown`.
const DEPTH: usize = 32;

/// A JSON Schema as a TypeScript type. Each schema a local `$ref` points
/// to is declared once in `types`, as `type NAME = …;`, its name the
/// prefix and the pointer's last segment, unless `taken` has it.
pub struct Types<'a> {
    pub types: Vec<String>,
    pub taken: &'a mut HashSet<String>,
    root: &'a Value,
    prefix: String,
    names: HashMap<String, String>,
}

impl<'a> Types<'a> {
    /// Types of `root`'s schemas, named after `prefix`.
    pub fn new(root: &'a Value, prefix: &str, taken: &'a mut HashSet<String>) -> Self {
        Self {
            types: Vec::new(),
            taken,
            root,
            prefix: pascal(prefix),
            names: HashMap::new(),
        }
    }

    /// `schema` as a type.
    pub fn of(&mut self, schema: &Value) -> String {
        self.read(schema, 0)
    }

    fn read(&mut self, schema: &Value, depth: usize) -> String {
        let Value::Object(map) = schema else {
            return match schema {
                Value::Bool(false) => "never".into(),
                _ => "unknown".into(),
            };
        };
        if depth > DEPTH {
            return "unknown".into();
        }
        let depth = depth + 1;
        if let Some(reference) = map.get("$ref").and_then(Value::as_str) {
            return self.named(reference).unwrap_or_else(|| "unknown".into());
        }
        if let Some(value) = map.get("const") {
            return value.to_string();
        }
        if let Some(values) = map.get("enum").and_then(Value::as_array)
            && !values.is_empty()
        {
            let values: Vec<String> = values.iter().map(Value::to_string).collect();
            return values.join(" | ");
        }
        for key in ["anyOf", "oneOf"] {
            if let Some(variants) = map.get(key).and_then(Value::as_array) {
                let variants: Vec<String> = variants.iter().map(|v| self.read(v, depth)).collect();
                if variants.is_empty() || variants.iter().any(|v| v == "unknown") {
                    return "unknown".into();
                }
                return variants.join(" | ");
            }
        }
        if let Some(parts) = map.get("allOf").and_then(Value::as_array) {
            let parts = parts.iter().map(|part| self.read(part, depth));
            let parts: Vec<String> = parts
                .filter(|part| part != "unknown")
                .map(grouped)
                .collect();
            return match parts.is_empty() {
                true => "unknown".into(),
                false => parts.join(" & "),
            };
        }
        match map.get("type") {
            Some(Value::String(kind)) => self.kind(map, kind, depth),
            Some(Value::Array(kinds)) if !kinds.is_empty() => {
                let kinds = kinds.iter().filter_map(Value::as_str);
                let kinds: Vec<String> = kinds.map(|kind| self.kind(map, kind, depth)).collect();
                kinds.join(" | ")
            }
            _ if map.contains_key("properties") => self.object(map, depth),
            _ if map.contains_key("items") => self.array(map, depth),
            _ => "unknown".into(),
        }
    }

    fn kind(&mut self, map: &Map<String, Value>, kind: &str, depth: usize) -> String {
        match kind {
            "string" | "boolean" | "null" => kind.into(),
            "number" | "integer" => "number".into(),
            "array" => self.array(map, depth),
            "object" => self.object(map, depth),
            _ => "unknown".into(),
        }
    }

    fn array(&mut self, map: &Map<String, Value>, depth: usize) -> String {
        match map.get("items") {
            Some(items @ Value::Object(_)) => format!("Array<{}>", self.read(items, depth)),
            _ => "unknown[]".into(),
        }
    }

    /// An object's properties, a line each with its description above it
    /// once any has one.
    fn object(&mut self, map: &Map<String, Value>, depth: usize) -> String {
        let empty = Map::new();
        let properties = map.get("properties").and_then(Value::as_object);
        let properties = properties.unwrap_or(&empty);
        let required = map.get("required").and_then(Value::as_array);
        let required: Vec<&str> = required
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let described = properties.values().any(|p| !description(p).is_empty());
        let mut lines = Vec::new();
        for (name, schema) in properties {
            if described {
                lines.extend(
                    description(schema)
                        .lines()
                        .map(|line| format!("// {}", line.trim())),
                );
            }
            let optional = if required.contains(&name.as_str()) {
                ""
            } else {
                "?"
            };
            let kind = self.read(schema, depth);
            lines.push(format!("{}{optional}: {kind};", key(name)));
        }
        match map.get("additionalProperties") {
            Some(Value::Bool(false)) => {}
            Some(schema @ Value::Object(_)) => {
                lines.push(format!("[key: string]: {};", self.read(schema, depth)))
            }
            Some(_) => lines.push("[key: string]: unknown;".into()),
            None if properties.is_empty() => lines.push("[key: string]: unknown;".into()),
            None => {}
        }
        match described {
            true => format!("{{\n  {}\n}}", lines.join("\n").replace('\n', "\n  ")),
            false if lines.is_empty() => "{}".into(),
            false => format!("{{ {} }}", lines.join(" ")),
        }
    }

    /// The type a local `$ref` names, declared the first time.
    fn named(&mut self, reference: &str) -> Option<String> {
        let pointer = reference.strip_prefix('#')?;
        if let Some(name) = self.names.get(pointer) {
            return Some(name.clone());
        }
        let target = self.root.pointer(pointer)?;
        let last = pointer.rsplit('/').next().unwrap_or_default();
        let last = last.replace("~1", "/").replace("~0", "~");
        let base = match pascal(&last) {
            last if last.is_empty() => format!("{}Input", self.prefix),
            last => format!("{}{last}", self.prefix),
        };
        let base = match base.starts_with(|c: char| c.is_ascii_alphabetic()) {
            true => base,
            false => format!("T{base}"),
        };
        let name = (1..)
            .map(|n| match n {
                1 => base.clone(),
                n => format!("{base}{n}"),
            })
            .find(|name| !self.taken.contains(name))?;
        self.taken.insert(name.clone());
        self.names.insert(pointer.into(), name.clone());
        let kind = self.read(target, 0);
        let said = description(target)
            .lines()
            .map(|line| format!("// {}\n", line.trim()));
        self.types
            .push(format!("{}type {name} = {kind};", said.collect::<String>()));
        Some(name)
    }
}

/// `name` as a property or method name: as it is if an identifier, or
/// else quoted.
pub fn key(name: &str) -> String {
    match identifier(name) {
        true => name.into(),
        false => Value::from(name).to_string(),
    }
}

fn identifier(name: &str) -> bool {
    let mut chars = name.chars();
    let first = chars.next();
    let word = |c: char| c == '_' || c == '$' || c.is_ascii_alphanumeric();
    first.is_some_and(|c| word(c) && !c.is_ascii_digit()) && chars.all(word)
}

fn description(schema: &Value) -> &str {
    schema["description"].as_str().unwrap_or_default().trim()
}

fn grouped(kind: String) -> String {
    match kind.contains(" | ") {
        true => format!("({kind})"),
        false => kind,
    }
}

/// `text` in PascalCase, as `find_customers` is `FindCustomers`.
fn pascal(text: &str) -> String {
    let words = text.split(|c: char| !c.is_ascii_alphanumeric());
    let words = words.filter(|word| !word.is_empty()).map(|word| {
        let (first, rest) = word.split_at(1);
        first.to_ascii_uppercase() + rest
    });
    words.collect()
}
