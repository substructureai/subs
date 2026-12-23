use std::sync::{Arc, LazyLock, PoisonError, RwLock};
use std::time::Duration;

use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;
use tokio::time::{Instant, timeout};

use crate::error::say;
use crate::units::some_size;
use crate::{Llm, Provider, Usage};

/// What a model is, as far as it is known. It only describes it. Written,
/// it names every field.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Profile {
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
    /// The cache TTLs it takes, such as `5m` and `1h`.
    #[serde(default)]
    pub cache: Option<Vec<String>>,
    /// It takes `system` messages.
    #[serde(default)]
    pub system_messages: Option<bool>,
    #[serde(default)]
    pub price: Option<Price>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Input {
    Text,
    Image,
    Pdf,
}

/// Dollars per million tokens of each count in [`Usage`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Price {
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
}

impl Price {
    /// What `usage` costs, in dollars, unless a count it has is not priced.
    pub fn cost(&self, usage: &Usage) -> Option<f64> {
        let counts = [
            (usage.input, self.input),
            (usage.output, self.output),
            (usage.cache_read, self.cache_read),
            (usage.cache_write, self.cache_write),
        ];
        let costs = counts.into_iter().map(|(tokens, price)| match tokens {
            0 => Some(0.0),
            tokens => Some(tokens as f64 * price? / 1e6),
        });
        costs.sum()
    }
}

impl Profile {
    /// It takes `input`, or its inputs are not known.
    pub fn takes(&self, input: Input) -> bool {
        let inputs = self.inputs.as_ref();
        inputs.is_none_or(|inputs| inputs.contains(&input))
    }
}

/// Each field `profile` has, else `under`'s. A price is taken whole.
pub fn or(profile: Profile, under: Profile) -> Profile {
    Profile {
        context: profile.context.or(under.context),
        max_output: profile.max_output.or(under.max_output),
        inputs: profile.inputs.or(under.inputs),
        max_image: profile.max_image.or(under.max_image),
        max_pdf: profile.max_pdf.or(under.max_pdf),
        cache: profile.cache.or(under.cache),
        system_messages: profile.system_messages.or(under.system_messages),
        price: profile.price.or(under.price),
    }
}

const MODELS_DEV: &str = "https://models.dev/api.json";

/// The providers of models.dev it keeps the models of.
const PROVIDERS: [&str; 3] = ["anthropic", "openai", "openrouter"];

/// How long after a refresh the next is due, or after one that failed.
const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const HOUR: Duration = Duration::from_secs(60 * 60);

/// How long a refresh may take, and how long it is waited for.
const TIMEOUT: Duration = Duration::from_secs(60);
const PATIENCE: Duration = Duration::from_secs(5);

type Known = Map<String, Value>;

/// The copy of models.dev's data built in.
static BUILT_IN: LazyLock<Arc<Known>> = LazyLock::new(|| {
    let known = serde_json::from_str(include_str!("../models.json"));
    Arc::new(known.unwrap_or_default())
});

/// What models.dev says of models: a copy built in, refreshed once a day
/// as it is used, unless it is [`built_in`](Self::built_in) alone. Its
/// clones are refreshed together.
#[derive(Clone, Debug)]
pub struct Models {
    known: Arc<RwLock<Arc<Known>>>,
    source: Option<Arc<Source>>,
}

#[derive(Debug)]
struct Source {
    url: String,
    /// When the next refresh is due: now, if there was none.
    due: Mutex<Option<Instant>>,
}

impl Default for Models {
    fn default() -> Self {
        Self::from_url(MODELS_DEV)
    }
}

impl Models {
    /// Only the copy built in.
    pub fn built_in() -> Self {
        Self {
            known: Arc::new(RwLock::new(BUILT_IN.clone())),
            source: None,
        }
    }

    /// Refreshed from `url`, which answers as models.dev does.
    pub fn from_url(url: impl Into<String>) -> Self {
        let source = Source {
            url: url.into(),
            due: Mutex::default(),
        };
        Self {
            source: Some(Arc::new(source)),
            ..Self::built_in()
        }
    }

    /// Refreshes what is known, if that is due: a day after the last, or an
    /// hour after one that failed. Waits 5 seconds at most, and a slower
    /// one goes on.
    pub async fn refresh(&self) {
        let Some(source) = &self.source else { return };
        let mut due = source.due.lock().await;
        let now = Instant::now();
        if due.is_some_and(|due| now < due) {
            return;
        }
        *due = Some(now + HOUR);
        let (models, url) = (self.clone(), source.url.clone());
        let taking = tokio::spawn(async move { models.take(&url).await });
        let why = match timeout(PATIENCE, taking).await {
            Ok(Ok(Ok(()))) => {
                *due = Some(now + DAY);
                return;
            }
            Ok(Ok(Err(why))) => why,
            Ok(Err(stopped)) => say(stopped),
            Err(slow) => say(slow),
        };
        tracing::warn!(%why, "what is known of models is not refreshed yet");
    }

    /// The profile of `model` on `llm`: the block's own, over what
    /// models.dev says of it, if the block's URL is a provider models.dev
    /// knows, over what its API takes of any model.
    pub fn profile(&self, llm: &Llm, model: &str) -> Profile {
        let known = self.now();
        let known = provider(llm.url()).and_then(|provider| known.get(provider)?.get(model));
        let known = known.map_or_else(Profile::default, from_models_dev);
        let own = llm.models.get(model).cloned().unwrap_or_default();
        or(own, with_defaults(llm.provider, model, known))
    }

    /// Takes what `url` says of each model, as models.dev says it, over
    /// what was known. A model it no longer lists stays known. If it lists
    /// none of a provider's, nothing changes.
    async fn take(&self, url: &str) -> Result<(), String> {
        let http = reqwest::Client::builder().timeout(TIMEOUT).build();
        let answer = http.map_err(say)?.get(url).send().await.map_err(say)?;
        let answer = answer.error_for_status().map_err(say)?;
        let mut listed: Known = answer.json().await.map_err(say)?;
        let mut known = Known::clone(&self.now());
        for provider in PROVIDERS {
            let models = listed.get_mut(provider).map(|it| it["models"].take());
            let Some(Value::Object(models)) = models.filter(|models| models != &json!({})) else {
                return Err(format!("{url} lists no models of {provider}"));
            };
            let models = models.into_iter().map(|(id, model)| (id, kept(&model)));
            match known.get_mut(provider).and_then(Value::as_object_mut) {
                Some(known) => known.extend(models),
                None => _ = known.insert(provider.into(), Value::Object(models.collect())),
            }
        }
        *self.known.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(known);
        Ok(())
    }

    fn now(&self) -> Arc<Known> {
        self.known
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// What is read of a model of models.dev's.
fn kept(model: &Value) -> Value {
    json!({"limit": model["limit"], "modalities": model["modalities"], "cost": model["cost"]})
}

/// The provider models.dev knows at `url`.
pub fn provider(url: &str) -> Option<&'static str> {
    match Url::parse(url).ok()?.host_str()? {
        "api.anthropic.com" => Some("anthropic"),
        "api.openai.com" => Some("openai"),
        host if host == "openrouter.ai" || host.ends_with(".openrouter.ai") => Some("openrouter"),
        _ => None,
    }
}

fn from_models_dev(known: &Value) -> Profile {
    let inputs = known["modalities"]["input"].as_array().map(|inputs| {
        let inputs = inputs.iter().map(Input::deserialize);
        inputs.filter_map(Result::ok).collect()
    });
    // It says 0 of a limit it does not know.
    let limit = |name| known["limit"][name].as_u64().filter(|limit| *limit > 0);
    Profile {
        context: limit("context"),
        max_output: limit("output"),
        inputs,
        price: Price::deserialize(&known["cost"]).ok(),
        ..Profile::default()
    }
}

/// The Anthropic models that take `system` messages: any id that starts
/// with one of these, such as a later version or a dated one.
const SYSTEM_MESSAGES: [&str; 6] = [
    "claude-opus-4-8",
    "claude-opus-5",
    "claude-fable-5",
    "claude-mythos-5",
    "claude-sonnet-5-5",
    "claude-haiku-5-5",
];

/// `profile` with what each provider's API takes of `model`, as its
/// documentation says. Anthropic needs `max_tokens`, and every current
/// model takes 64,000. OpenAI's takes PDFs with any model that takes
/// images.
fn with_defaults(provider: Provider, model: &str, mut profile: Profile) -> Profile {
    match provider {
        Provider::Anthropic => or(
            profile,
            Profile {
                max_output: Some(64_000),
                cache: Some(vec!["5m".into(), "1h".into()]),
                system_messages: Some(SYSTEM_MESSAGES.iter().any(|id| model.starts_with(id))),
                ..Profile::default()
            },
        ),
        Provider::Openai => {
            if let Some(inputs) = &mut profile.inputs
                && inputs.contains(&Input::Image)
                && !inputs.contains(&Input::Pdf)
            {
                inputs.push(Input::Pdf);
            }
            profile
        }
    }
}
