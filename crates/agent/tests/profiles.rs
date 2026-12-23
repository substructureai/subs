mod support;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Value, json};
use substructure::{BRANCH, Outcome};
use substructure_agent::{
    Agent, Catalog, Input, Llm, Manifest, Models, Price, Profile, Provider, Usage,
};
use support::host::{SESSION, closed, host, model_closed, reply, send, text, turn_in};
use support::provider::{Answer, serve};
use support::{Changing, FILE_TOOLS, all_tools, assert_extends, listen, llm, tools};
use tempfile::tempdir;

use Input::*;

/// A block at `url`, or the provider's own.
fn block(provider: Provider, url: Option<&str>) -> Llm {
    Llm {
        base_url: url.map(Into::into),
        ..Llm::new(provider)
    }
}

/// `block` with its own profile of `model`.
fn saying(mut block: Llm, model: &str, profile: Profile) -> Llm {
    block.models.insert(model.into(), profile);
    block
}

fn manifest(llms: Vec<(&str, Llm)>) -> Manifest {
    let llms = llms.into_iter().map(|(name, llm)| (name.into(), llm));
    Manifest {
        llms: llms.collect(),
        models: Models::built_in(),
        ..Manifest::default()
    }
}

fn price(input: f64, output: f64, cache_read: f64, cache_write: Option<f64>) -> Option<Price> {
    Some(Price {
        input: Some(input),
        output: Some(output),
        cache_read: Some(cache_read),
        cache_write,
    })
}

#[tokio::test]
async fn a_known_providers_model_is_as_models_dev_says() {
    let manifest = manifest(vec![
        ("claude", block(Provider::Anthropic, None)),
        ("gpt", block(Provider::Openai, None)),
        (
            "router",
            block(Provider::Openai, Some("https://openrouter.ai/api/v1")),
        ),
        (
            "eu",
            block(Provider::Openai, Some("https://eu.openrouter.ai/api/v1")),
        ),
    ]);
    let profile = async |llm, model| manifest.model("local", llm, model).await.unwrap();

    assert_eq!(
        profile("claude", "claude-opus-5-5").await,
        Profile {
            context: Some(1_000_000),
            max_output: Some(128_000),
            inputs: Some(vec![Text, Image, Pdf]),
            cache: Some(vec!["5m".into(), "1h".into()]),
            system_messages: Some(true),
            price: price(4.0, 20.0, 0.2, Some(5.0)),
            ..Profile::default()
        }
    );
    assert_eq!(
        profile("gpt", "gpt-5.1").await,
        Profile {
            context: Some(400_000),
            max_output: Some(128_000),
            inputs: Some(vec![Text, Image, Pdf]),
            price: price(1.25, 10.0, 0.125, None),
            ..Profile::default()
        }
    );
    assert_eq!(
        profile("router", "qwen/qwen3-coder").await,
        Profile {
            context: Some(262_144),
            max_output: Some(65_536),
            inputs: Some(vec![Text]),
            price: price(0.3, 1.0, 0.1, None),
            ..Profile::default()
        }
    );
    assert_eq!(
        profile("eu", "qwen/qwen3-coder").await,
        profile("router", "qwen/qwen3-coder").await
    );
    let unknown = profile("claude", "claude-next").await;
    assert_eq!(
        (unknown.context, unknown.max_output, unknown.price),
        (None, Some(64_000), None)
    );
    let sonnet = profile("claude", "claude-sonnet-5").await;
    assert_eq!(sonnet.system_messages, Some(false));
    assert_eq!(profile("gpt", "gpt-next").await, Profile::default());
    let missing = manifest.model("local", "nowhere", "gpt-5.1").await;
    assert_eq!(missing, Err("no llm is named nowhere".into()));
}

#[tokio::test]
async fn openais_api_takes_pdfs_with_any_model_that_takes_images() {
    let listed: Value = serde_json::from_str(include_str!("../models.json")).unwrap();
    let manifest = manifest(vec![("gpt", block(Provider::Openai, None))]);

    for model in ["gpt-5", "gpt-5.1", "gpt-5.2", "gpt-5.4-mini"] {
        let input = &listed["openai"][model]["modalities"]["input"];
        assert_eq!(*input, json!(["text", "image"]), "{model}");
        let profile = manifest.model("local", "gpt", model).await.unwrap();
        assert_eq!(profile.inputs, Some(vec![Text, Image, Pdf]), "{model}");
    }
    let embedding = manifest
        .model("local", "gpt", "text-embedding-3-small")
        .await;
    assert_eq!(embedding.unwrap().inputs, Some(vec![Text]));
}

#[tokio::test]
async fn a_blocks_own_profile_is_over_what_is_built_in_and_its_price_is_whole() {
    let own = Profile {
        max_output: Some(8000),
        price: Some(Price {
            input: Some(3.0),
            ..Price::default()
        }),
        ..Profile::default()
    };
    let opus = "claude-opus-5-5";
    let manifest = manifest(vec![
        ("claude", block(Provider::Anthropic, None)),
        ("deal", saying(block(Provider::Anthropic, None), opus, own)),
    ]);

    let listed = manifest.model("local", "claude", opus).await.unwrap();
    let dealt = manifest.model("local", "deal", opus).await.unwrap();
    assert_eq!(listed.price, price(4.0, 20.0, 0.2, Some(5.0)));
    assert_eq!(
        dealt,
        Profile {
            max_output: Some(8000),
            price: Some(Price {
                input: Some(3.0),
                ..Price::default()
            }),
            ..listed
        }
    );
}

#[tokio::test]
async fn a_custom_url_starts_empty_and_is_what_its_block_says() {
    let local = block(Provider::Openai, Some("http://gpu-box:8000/v1"));
    let own = Profile {
        context: Some(128_000),
        inputs: Some(vec![Text]),
        price: Some(Price {
            input: Some(0.0),
            output: Some(0.0),
            ..Price::default()
        }),
        ..Profile::default()
    };
    let manifest = manifest(vec![
        ("bare", local.clone()),
        ("local", saying(local, "qwen3-coder", own.clone())),
    ]);

    let bare = manifest
        .model("local", "bare", "qwen3-coder")
        .await
        .unwrap();
    assert_eq!(bare, Profile::default());
    assert_eq!(
        manifest
            .model("local", "local", "qwen3-coder")
            .await
            .unwrap(),
        own
    );
    let usage = Usage {
        input: 1000,
        output: 50,
        ..Usage::default()
    };
    assert_eq!(own.price.unwrap().cost(&usage), Some(0.0));
}

#[test]
fn a_cost_needs_a_price_for_every_count_it_has() {
    let usage = Usage {
        input: 10,
        output: 5,
        cache_read: 1000,
        cache_write: 100,
    };
    let opus = price(4.0, 20.0, 0.4, Some(5.0)).unwrap();
    let cost = opus.cost(&usage).unwrap();
    assert!((cost - 0.001_04).abs() < 1e-12, "{cost}");

    let gpt = price(1.25, 10.0, 0.125, None).unwrap();
    assert_eq!(gpt.cost(&usage), None);
    let uncached = Usage {
        cache_write: 0,
        ..usage
    };
    let cost = gpt.cost(&uncached).unwrap();
    assert!((cost - 0.000_187_5).abs() < 1e-12, "{cost}");

    let free = Price {
        input: Some(0.0),
        output: Some(0.0),
        ..Price::default()
    };
    let plain = Usage {
        input: 10,
        output: 5,
        ..Usage::default()
    };
    assert_eq!(free.cost(&plain), Some(0.0));
    assert_eq!(free.cost(&usage), None);
    assert_eq!(Price::default().cost(&plain), None);
    assert_eq!(Price::default().cost(&Usage::default()), Some(0.0));
}

/// An answer that read 1000 tokens from the cache and wrote 100.
fn cached(words: &str) -> Answer {
    let usage = json!({"input_tokens": 10, "cache_read_input_tokens": 1000, "cache_creation_input_tokens": 100});
    reply(usage, &[text(0, words)], "end_turn")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_call_closes_with_its_cost_at_its_blocks_price() {
    let provider = serve(vec![cached("a"), cached("b"), cached("c")]).await;
    let opus = "claude-opus-5-5";
    let at = |price| {
        let block = llm(Provider::Anthropic, &provider.url);
        let own = Profile {
            price,
            ..Profile::default()
        };
        saying(block, opus, own)
    };
    let mut manifest = manifest(vec![
        ("list", at(price(4.0, 20.0, 0.4, Some(5.0)))),
        ("deal", at(price(2.0, 10.0, 0.2, Some(2.5)))),
        ("plain", at(None)),
    ]);
    for name in ["list", "deal", "plain"] {
        let agent = Agent {
            max_tokens: Some(1000),
            ..Agent::new(name, opus)
        };
        manifest.agents.insert(name.into(), agent);
    }
    let dir = tempdir().unwrap();
    let host = host(dir.path(), Arc::new(manifest));
    let mut attributes = HashMap::new();
    for name in ["list", "deal", "plain"] {
        let mut updates = turn_in(&host, name, name, json!("Hi.")).await;
        attributes.insert(name, model_closed(&mut updates).await);
    }

    let usage = json!({"input": 10, "output": 5, "cache_read": 1000, "cache_write": 100});
    for (name, cost) in [("list", 0.001_04), ("deal", 0.000_52)] {
        let said = &attributes[name];
        assert_eq!(said["cache_write"], usage["cache_write"]);
        let said = said["cost"].as_f64().unwrap();
        assert!((said - cost).abs() < 1e-12, "{name}: {said}");
    }
    assert_eq!(
        attributes["plain"],
        json!({"input": 10, "output": 5, "cache_read": 1000, "cache_write": 100, "stop": "end"})
    );
}

/// `catalog`'s profile of `model` on block `claude` is now `profile`.
fn change(catalog: &Changing, model: &str, profile: Profile) {
    let mut manifest = catalog.manifest.lock().unwrap();
    let claude = manifest.llms.get_mut("claude").unwrap();
    claude.models.insert(model.into(), profile);
}

fn writing(max_output: u64) -> Profile {
    Profile {
        context: Some(1_000_000),
        max_output: Some(max_output),
        ..Profile::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_path_keeps_its_configs_limits_until_it_names_its_preset_again() {
    let answers = ["One.", "Two.", "Three.", "Four.", "Five.", "New."];
    let provider = serve(answers.map(cached).into()).await;
    let opus = "claude-opus-5-5";
    let block = saying(llm(Provider::Anthropic, &provider.url), opus, writing(1000));
    let mut manifest = manifest(vec![("claude", block)]);
    let agent = Agent::new("claude", opus);
    manifest.agents.insert("default".into(), agent);
    let catalog = Changing::new(manifest);
    let dir = tempdir().unwrap();
    let host = host(dir.path(), catalog.clone());
    let mut updates = turn_in(&host, SESSION, "default", json!("One?")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let then = Profile {
        max_output: Some(2000),
        ..Profile::default()
    };
    change(&catalog, opus, then);
    let mut ask = async |id: &str, body: Value| {
        send(&host, SESSION, id, body).await;
        assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    };

    ask("two", json!("Two?")).await;
    ask("low", json!({"config": {"effort": "low"}})).await;
    ask("three", json!("Three?")).await;
    ask(
        "sonnet",
        json!({"config": {"llm": "claude", "model": "claude-sonnet-5"}}),
    )
    .await;
    ask("four", json!("Four?")).await;
    ask("read", json!({"agent": "default"})).await;
    ask("five", json!("Five?")).await;
    let mut updates = turn_in(&host, "fresh", "default", json!("New?")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    let sent = provider.sent();
    assert_eq!(all_tools(&sent[0]), FILE_TOOLS);
    assert_eq!(tools(&sent[1]), tools(&sent[0]));
    let requests = provider.requests.lock().unwrap();
    assert_extends(&requests[1], &requests[0]);
    let max_tokens: Vec<&Value> = sent.iter().map(|sent| &sent["max_tokens"]).collect();
    assert_eq!(max_tokens, [1000, 1000, 1000, 64_000, 2000, 2000]);
    assert_eq!(sent[3]["model"], "claude-sonnet-5");
    assert_eq!(tools(&sent[3]), Vec::<&str>::new());
    assert_eq!(tools(&sent[4]), Vec::<&str>::new());
    assert_eq!(tools(&sent[5]), Vec::<&str>::new());
}

/// A server that answers with `body`, and how often it was asked.
async fn says(body: Value) -> (String, Arc<AtomicUsize>) {
    let asked = Arc::new(AtomicUsize::new(0));
    let (body, count) = (axum::Json(body), asked.clone());
    let answer = move || {
        count.fetch_add(1, Ordering::SeqCst);
        std::future::ready(body.clone())
    };
    let app = axum::Router::new().fallback(answer);
    (listen(app).await, asked)
}

#[tokio::test]
async fn models_are_refreshed_once_as_they_are_used_and_none_is_forgotten() {
    let new = json!({
        "limit": {"context": 1000, "output": 0},
        "modalities": {"input": ["text", "image", "video"], "output": ["text"]},
        "cost": {"input": 1, "output": 2, "cache_read": 0.5},
    });
    let listing = |model: &str| json!({"name": "A", "models": {model: new}});
    let mut listed = json!({
        "anthropic": listing("claude-next"),
        "openai": listing("gpt-5.1"),
        "openrouter": listing("a/b"),
        "other": listing("c"),
    });
    let from = |models| Manifest {
        models,
        ..manifest(vec![
            ("claude", block(Provider::Anthropic, None)),
            ("gpt", block(Provider::Openai, None)),
            ("local", block(Provider::Openai, Some("http://127.0.0.1:1"))),
        ])
    };
    let opus = "claude-opus-5-5";
    let (url, asked) = says(listed.clone()).await;
    let manifest = from(Models::from_url(url));
    let profile = async |llm, model| manifest.model("t", llm, model).await.unwrap();

    assert_eq!(profile("local", "m").await, Profile::default());
    assert_eq!(asked.load(Ordering::SeqCst), 0);
    let next = profile("claude", "claude-next").await;
    assert_eq!((next.context, next.max_output), (Some(1000), Some(64_000)));
    assert_eq!(next.inputs, Some(vec![Text, Image]));
    let updated = profile("gpt", "gpt-5.1").await;
    assert_eq!((updated.context, updated.max_output), (Some(1000), None));
    assert_eq!(updated.price, price(1.0, 2.0, 0.5, None));
    let built_in = from(Models::built_in()).model("t", "claude", opus).await;
    assert_eq!(Ok(profile("claude", opus).await), built_in);
    assert_eq!(asked.load(Ordering::SeqCst), 1);

    listed["openrouter"]["models"] = json!({});
    let (url, asked) = says(listed).await;
    let manifest = from(Models::from_url(url));
    for _ in 0..2 {
        let next = manifest.model("t", "claude", "claude-next").await.unwrap();
        assert_eq!(next.context, None);
    }
    assert_eq!(asked.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_costs_what_the_provider_says_it_charged_or_else_its_price() {
    let usage = |more: Value| {
        let mut usage = json!({"prompt_tokens": 1_000_000, "completion_tokens": 0});
        usage
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        Answer::Stream(support::sse(&[
            json!({"choices": [{"delta": {"content": "Hi."}, "finish_reason": "stop"}]}),
            json!({"choices": [], "usage": usage}),
        ]))
    };
    let details = json!({"upstream_inference_cost": 2.0});
    let charged = json!({"cost": 0.25, "is_byok": false, "cost_details": details});
    let own_key = json!({"cost": 0.25, "is_byok": true, "cost_details": details});
    let answers = vec![usage(json!({})), usage(charged), usage(own_key)];
    let provider = serve(answers).await;
    let priced = Profile {
        price: price(3.0, 1.0, 0.1, None),
        ..Profile::default()
    };
    let llm = saying(llm(Provider::Openai, &provider.url), "m", priced);
    let mut manifest = manifest(vec![("router", llm)]);
    manifest
        .agents
        .insert("default".into(), Agent::new("router", "m"));
    let dir = tempdir().unwrap();
    let host = host(dir.path(), Arc::new(manifest));
    let mut updates = turn_in(&host, SESSION, "default", json!("One.")).await;
    assert_eq!(model_closed(&mut updates).await["cost"], 3.0);
    for (id, cost) in [("two", 0.25), ("three", 2.25)] {
        send(&host, SESSION, id, json!("Again.")).await;
        assert_eq!(model_closed(&mut updates).await["cost"], cost);
    }
}
