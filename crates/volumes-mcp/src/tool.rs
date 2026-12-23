use rmcp::model::{CallToolResult, ContentBlock, JsonObject, Tool, ToolAnnotations};
use schemars::generate::SchemaSettings;
use schemars::transform::RecursiveTransform;
use schemars::{JsonSchema, Schema};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use substructure_volumes::Error;

use crate::{Host, Opened};

/// What a tool is given: the tool, and how it answers on the volumes of an
/// `H`.
pub trait Asked<H: Host>: DeserializeOwned + JsonSchema + Send {
    const NAME: &'static str;
    const ABOUT: &'static str;
    /// Whether it changes nothing.
    const READS: bool;

    /// The volume it names, and the refs of it.
    fn on(&self) -> (Option<&str>, Vec<&str>);

    fn answer(
        self,
        host: &H,
        opened: &Opened,
    ) -> impl Future<Output = Result<Vec<ContentBlock>, Failed>> + Send;
}

/// Why a tool did not answer.
pub enum Failed {
    Volumes(Error),
    Said(String),
}

impl From<Error> for Failed {
    fn from(error: Error) -> Self {
        Failed::Volumes(error)
    }
}

impl From<String> for Failed {
    fn from(reason: String) -> Self {
        Failed::Said(reason)
    }
}

/// The tool that is asked with an `A`.
pub fn tool<H: Host, A: Asked<H>>() -> Tool {
    let settings = SchemaSettings::draft2020_12().with(|settings| {
        settings.meta_schema = None;
        settings.inline_subschemas = true;
        settings
            .transforms
            .push(Box::new(RecursiveTransform(required_or_not)));
    });
    let mut schema = settings.into_generator().into_root_schema_for::<A>();
    schema.remove("title");
    let schema = schema.as_object().cloned().unwrap_or_default();
    let hints = match A::READS {
        true => ToolAnnotations::new().read_only(true),
        false => ToolAnnotations::new().destructive(false),
    };
    Tool::new(A::NAME, A::ABOUT, schema).with_annotations(hints.open_world(false))
}

/// A field that may be left out is not also said to take null, nor a
/// number to have a format.
fn required_or_not(schema: &mut Schema) {
    schema.remove("format");
    let kinds = schema.get("type").and_then(Value::as_array);
    let kind = kinds.and_then(|kinds| kinds.iter().find(|kind| *kind != "null").cloned());
    if let Some(kind) = kind {
        schema.insert("type".into(), kind);
    }
}

/// What the tool asked with an `A` answers `arguments` with.
pub async fn answered<H: Host, A: Asked<H>>(host: &H, arguments: JsonObject) -> CallToolResult {
    let result = match given::<H, A>(arguments) {
        Ok(asked) => answer(host, asked).await,
        Err(reason) => Err(reason),
    };
    match result {
        Ok(content) => CallToolResult::success(content),
        Err(reason) => CallToolResult::error(vec![ContentBlock::text(reason)]),
    }
}

fn given<H: Host, A: Asked<H>>(arguments: JsonObject) -> Result<A, String> {
    let arguments = arguments.into_iter().filter(|(_, value)| !value.is_null());
    let arguments = Value::Object(arguments.collect::<Map<_, _>>());
    let asked = A::deserialize(arguments);
    asked.map_err(|error| format!("{}'s arguments are wrong: {error}", A::NAME))
}

async fn answer<H: Host, A: Asked<H>>(host: &H, asked: A) -> Result<Vec<ContentBlock>, String> {
    let (volume, refs) = asked.on();
    let volume = volume.map(str::to_owned);
    let opened = host.open(volume.as_deref(), &refs).await?;
    match asked.answer(host, &opened).await {
        Ok(content) => Ok(content),
        Err(Failed::Said(reason)) => Err(reason),
        Err(Failed::Volumes(error)) => Err(said(&opened, volume.as_deref(), error).await),
    }
}

/// What a model is told of `error` on `opened`, which it named `volume`.
async fn said(opened: &Opened, volume: Option<&str>, error: Error) -> String {
    let named = volume.unwrap_or("your files");
    match error {
        Error::NoRef(at) => {
            let branches = opened.all.branches(&opened.caller, &opened.volume).await;
            let branches = branches.unwrap_or_default().join(", ");
            format!("{named} has no snapshot or branch {at:?}. Its branches: {branches}.")
        }
        Error::NotFound(id) if id == opened.volume => format!("{named} does not exist"),
        error => error.to_string(),
    }
}
