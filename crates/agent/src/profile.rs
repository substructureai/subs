use std::sync::LazyLock;

use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::units::some_size;
use crate::{Llm, Provider, Usage};

/// What a model is, as far as it is known. It only describes it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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
    /// The largest request it takes, in bytes.
    #[serde(default, deserialize_with = "some_size")]
    pub max_request: Option<u64>,
    /// The cache TTLs it takes, such as `5m` and `1h`.
    #[serde(default)]
    pub cache: Option<Vec<String>>,
    /// It takes `system` messages.
    #[serde(default)]
    pub system_messages: Option<bool>,
    /// It takes tools with `defer_loading`, found by a search.
    #[serde(default)]
    pub defer_loading: Option<bool>,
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
#[serde(deny_unknown_fields)]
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

/// What the default worker keeps of the profile of `model` on `llm`: all
/// but its price.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Limits {
    pub llm: String,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inputs: Option<Vec<Input>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_image: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_pdf: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_request: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_messages: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub defer_loading: Option<bool>,
}

impl Limits {
    /// It takes `input`, or its inputs are not known.
    pub fn takes(&self, input: Input) -> bool {
        let inputs = self.inputs.as_ref();
        inputs.is_none_or(|inputs| inputs.contains(&input))
    }
}

impl Profile {
    /// Its limits, as those of `model` on `llm`.
    pub fn limits(self, llm: &str, model: &str) -> Limits {
        Limits {
            llm: llm.into(),
            model: model.into(),
            context: self.context,
            max_output: self.max_output,
            inputs: self.inputs,
            max_image: self.max_image,
            max_pdf: self.max_pdf,
            max_request: self.max_request,
            cache: self.cache,
            system_messages: self.system_messages,
            defer_loading: self.defer_loading,
        }
    }

    /// Each field this has, else `under`'s. A price is taken whole.
    pub fn or(self, under: Profile) -> Profile {
        Profile {
            context: self.context.or(under.context),
            max_output: self.max_output.or(under.max_output),
            inputs: self.inputs.or(under.inputs),
            max_image: self.max_image.or(under.max_image),
            max_pdf: self.max_pdf.or(under.max_pdf),
            max_request: self.max_request.or(under.max_request),
            cache: self.cache.or(under.cache),
            system_messages: self.system_messages.or(under.system_messages),
            defer_loading: self.defer_loading.or(under.defer_loading),
            price: self.price.or(under.price),
        }
    }

    /// What is known of `model` on `llm` without asking: what models.dev
    /// says of it, if `llm`'s URL is a provider models.dev knows, over
    /// what `llm`'s API takes of any model.
    pub fn built_in(llm: &Llm, model: &str) -> Profile {
        let known = provider(llm.url()).and_then(|provider| KNOWN.get(provider)?.get(model));
        let known = known.map_or_else(Profile::default, from_models_dev);
        with_defaults(llm.provider, model, known)
    }
}

/// A copy of models.dev's data on the providers `provider` names.
static KNOWN: LazyLock<Value> = LazyLock::new(|| {
    let known = serde_json::from_str(include_str!("../models.json"));
    known.unwrap_or_default()
});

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
        let inputs = inputs.iter().cloned().map(serde_json::from_value);
        inputs.filter_map(Result::ok).collect()
    });
    Profile {
        context: known["limit"]["context"].as_u64(),
        max_output: known["limit"]["output"].as_u64(),
        inputs,
        price: serde_json::from_value(known["cost"].clone()).ok(),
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

/// The Anthropic models that take tools with `defer_loading`, by id as
/// for `SYSTEM_MESSAGES`.
const DEFER_LOADING: [&str; 13] = [
    "claude-fable-5",
    "claude-mythos-5",
    "claude-mythos-preview",
    "claude-opus-5",
    "claude-sonnet-5",
    "claude-haiku-5-5",
    "claude-opus-4-8",
    "claude-opus-4-7",
    "claude-opus-4-6",
    "claude-sonnet-4-6",
    "claude-opus-4-5",
    "claude-sonnet-4-5",
    "claude-haiku-4-5",
];

/// `profile` with what each provider's API takes of `model`, as its
/// documentation says. Anthropic needs `max_tokens`, and every current
/// model takes 64,000. OpenAI's takes PDFs with any model that takes
/// images.
fn with_defaults(provider: Provider, model: &str, mut profile: Profile) -> Profile {
    match provider {
        Provider::Anthropic => profile.or(Profile {
            max_output: Some(64_000),
            max_request: Some(32 << 20),
            cache: Some(vec!["5m".into(), "1h".into()]),
            system_messages: Some(SYSTEM_MESSAGES.iter().any(|id| model.starts_with(id))),
            defer_loading: Some(DEFER_LOADING.iter().any(|id| model.starts_with(id))),
            ..Profile::default()
        }),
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
