use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reqwest::{RequestBuilder, Url};
use serde::Deserialize;
use serde_json::Value;

use crate::error::say;
use crate::units::some_size;
use crate::{Catalog, Llm, Provider};

/// What a model is, as far as it is known. It only describes it.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    /// Its id. In the catalog, the one it is kept under.
    #[serde(skip)]
    pub model: String,
    /// Its context window, in tokens.
    #[serde(default)]
    pub context: Option<u64>,
    /// The most tokens it writes in one answer.
    #[serde(default)]
    pub max_output: Option<u64>,
    #[serde(default)]
    pub inputs: Option<Vec<Input>>,
    /// The largest image it takes, in bytes.
    #[serde(default, deserialize_with = "some_size")]
    pub max_image: Option<u64>,
    /// The largest PDF it takes, in bytes.
    #[serde(default, deserialize_with = "some_size")]
    pub max_pdf: Option<u64>,
    /// The largest request it takes, in bytes.
    #[serde(default, deserialize_with = "some_size")]
    pub max_request: Option<u64>,
    /// The cache TTLs it takes, such as `5m` and `1h`.
    #[serde(default)]
    pub cache: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Input {
    Text,
    Image,
    Pdf,
}

impl Profile {
    /// It takes `input`, or its inputs are not known.
    pub fn takes(&self, input: Input) -> bool {
        let inputs = self.inputs.as_ref();
        inputs.is_none_or(|inputs| inputs.contains(&input))
    }

    /// Each field this has, else `under`'s.
    fn or(self, under: Profile) -> Profile {
        Profile {
            model: under.model,
            context: self.context.or(under.context),
            max_output: self.max_output.or(under.max_output),
            inputs: self.inputs.or(under.inputs),
            max_image: self.max_image.or(under.max_image),
            max_pdf: self.max_pdf.or(under.max_pdf),
            max_request: self.max_request.or(under.max_request),
            cache: self.cache.or(under.cache),
        }
    }
}

/// The longest looking a model up may take.
const LOOKUP: Duration = Duration::from_secs(10);
/// How long after a failed lookup a model is looked up again.
const RETRY: Duration = Duration::from_secs(60);

/// Models' profiles. Each is its provider's defaults, under what the
/// provider says of the model, under the catalog's overrides. A provider is
/// asked the first time a model is used, and its answer kept. A failed
/// lookup is logged, and tried again when the model is next used, at most
/// once a minute.
pub struct Profiles {
    catalog: Arc<dyn Catalog>,
    http: reqwest::Client,
    found: Mutex<HashMap<(String, String), Profile>>,
    failed: Mutex<HashMap<(String, String), Instant>>,
}

impl Profiles {
    pub fn new(catalog: Arc<dyn Catalog>, http: reqwest::Client) -> Self {
        Self {
            catalog,
            http,
            found: Mutex::default(),
            failed: Mutex::default(),
        }
    }

    /// The profile of `model` on model block `llm`.
    pub async fn profile(&self, llm: &str, model: &str) -> Result<Profile, String> {
        let block = self.catalog.llm(llm).await.map_err(say)?;
        let block = block.ok_or_else(|| format!("no llm is named {llm}"))?;
        let found = self.found(&block, model).await;
        let given = self.catalog.model(llm, model).await.map_err(say)?;
        let profile = given.unwrap_or_default().or(found);
        Ok(Profile {
            model: model.to_owned(),
            ..profile
        })
    }

    async fn found(&self, llm: &Llm, model: &str) -> Profile {
        let key = (llm.url().to_owned(), model.to_owned());
        if let Some(found) = self.found.lock().unwrap().get(&key) {
            return found.clone();
        }
        let defaults = defaults(llm.provider);
        let failed = self.failed.lock().unwrap().get(&key).copied();
        if failed.is_some_and(|at| at.elapsed() < RETRY) {
            return defaults;
        }
        match self.look_up(llm, model, &defaults).await {
            Ok(found) => {
                let found = found.or(defaults);
                self.failed.lock().unwrap().remove(&key);
                self.found.lock().unwrap().insert(key, found.clone());
                found
            }
            Err(reason) => {
                let url = llm.url();
                tracing::warn!(model, url, "could not look the model up: {reason}");
                self.failed.lock().unwrap().insert(key, Instant::now());
                defaults
            }
        }
    }

    /// What the provider says of `model`: Anthropic and OpenRouter say,
    /// and OpenAI doesn't.
    async fn look_up(&self, llm: &Llm, model: &str, defaults: &Profile) -> Result<Profile, String> {
        let url = llm.url();
        match llm.provider {
            Provider::Anthropic => {
                let request = self.http.get(format!("{url}/models/{model}"));
                let request = request
                    .header("x-api-key", &llm.key)
                    .header("anthropic-version", crate::model::VERSION);
                Ok(from_anthropic(&get(request).await?, defaults))
            }
            Provider::Openai if openrouter(url) => {
                let request = self.http.get(format!("{url}/models")).bearer_auth(&llm.key);
                let listed = get(request).await?;
                let models = listed["data"].as_array().into_iter().flatten();
                let found = models.into_iter().find(|listed| listed["id"] == model);
                Ok(from_openrouter(found.ok_or("it is not listed")?))
            }
            Provider::Openai => Ok(Profile::default()),
        }
    }
}

/// What each provider's models take, as its documentation says.
fn defaults(provider: Provider) -> Profile {
    use Input::*;
    match provider {
        Provider::Anthropic => Profile {
            max_output: Some(64_000),
            inputs: Some(vec![Text, Image, Pdf]),
            max_request: Some(32 << 20),
            cache: Some(vec!["5m".into(), "1h".into()]),
            ..Profile::default()
        },
        Provider::Openai => Profile {
            inputs: Some(vec![Text, Image, Pdf]),
            ..Profile::default()
        },
    }
}

fn openrouter(url: &str) -> bool {
    let url = Url::parse(url).ok();
    let host = url.as_ref().and_then(Url::host_str).unwrap_or_default();
    host == "openrouter.ai" || host.ends_with(".openrouter.ai")
}

fn from_anthropic(found: &Value, defaults: &Profile) -> Profile {
    let no_image = found["capabilities"]["image_input"]["supported"] == false;
    let inputs = defaults.inputs.as_ref().filter(|_| no_image).map(|inputs| {
        let inputs = inputs.iter().copied();
        inputs.filter(|input| *input != Input::Image).collect()
    });
    Profile {
        context: found["max_input_tokens"].as_u64(),
        max_output: found["max_tokens"].as_u64(),
        inputs,
        ..Profile::default()
    }
}

/// `file` is a PDF.
fn from_openrouter(found: &Value) -> Profile {
    let inputs = found["architecture"]["input_modalities"].as_array();
    let inputs = inputs.map(|inputs| {
        let inputs = inputs.iter().filter_map(|input| match input.as_str()? {
            "text" => Some(Input::Text),
            "image" => Some(Input::Image),
            "file" => Some(Input::Pdf),
            _ => None,
        });
        inputs.collect()
    });
    Profile {
        context: found["context_length"].as_u64(),
        max_output: found["top_provider"]["max_completion_tokens"].as_u64(),
        inputs,
        ..Profile::default()
    }
}

async fn get(request: RequestBuilder) -> Result<Value, String> {
    let failed = |error: reqwest::Error| say(error.without_url());
    let response = request.timeout(LOOKUP).send().await.map_err(failed)?;
    let response = response.error_for_status().map_err(failed)?;
    response.json().await.map_err(failed)
}
