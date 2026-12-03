mod support;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use actor_host::{Update, Updates};
use serde_json::{Value, json};
use substructure::{BRANCH, Event, Outcome};
use substructure_agent::{
    Agent, Catalog, Input, Llm, MODEL, Manifest, Price, Profile, Provider, Usage, Worker,
};
use support::host::{SESSION, closed, host_with, next, send, turn_in};
use support::provider::{Answer, serve};
use support::{Changing, assert_extends, llm, sse, tools};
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
    ]);
    let profile = async |llm, model| manifest.model(llm, model).await.unwrap();

    assert_eq!(
        profile("claude", "claude-opus-5-5").await,
        Profile {
            context: Some(1_000_000),
            max_output: Some(128_000),
            inputs: Some(vec![Text, Image, Pdf]),
            max_request: Some(32 << 20),
            cache: Some(vec!["5m".into(), "1h".into()]),
            price: price(4.0, 20.0, 0.2, Some(5.0)),
            ..Profile::default()
        }
    );
    assert_eq!(
        profile("gpt", "gpt-5.1").await,
        Profile {
            context: Some(400_000),
            max_output: Some(128_000),
            inputs: Some(vec![Text, Image]),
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
    let unknown = profile("claude", "claude-next").await;
    assert_eq!(
        (unknown.context, unknown.max_output, unknown.price),
        (None, Some(64_000), None)
    );
    assert_eq!(profile("gpt", "gpt-next").await, Profile::default());
    let missing = manifest.model("nowhere", "gpt-5.1").await;
    assert_eq!(missing, Err("no llm is named nowhere".into()));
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

    let listed = manifest.model("claude", opus).await.unwrap();
    let dealt = manifest.model("deal", opus).await.unwrap();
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

    let bare = manifest.model("bare", "qwen3-coder").await.unwrap();
    assert_eq!(bare, Profile::default());
    assert_eq!(manifest.model("local", "qwen3-coder").await.unwrap(), own);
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
fn cached(text: &str) -> Answer {
    Answer::Stream(sse(&[
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 10,
            "cache_read_input_tokens": 1000, "cache_creation_input_tokens": 100}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 5}}),
        json!({"type": "message_stop"}),
    ]))
}

/// The attributes of the next model call to close.
async fn model_closed(updates: &mut Updates) -> Value {
    loop {
        if let Update::Event { event, .. } = next(updates).await
            && let Event::CallClosed {
                call, attributes, ..
            } = *event
            && call.kind == MODEL
        {
            return attributes.unwrap();
        }
    }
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
    let host = host_with(
        dir.path(),
        Arc::new(manifest),
        |toolbox| Arc::new(Worker(toolbox)),
        Vec::new(),
    );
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

#[tokio::test(flavor = "multi_thread")]
async fn a_branch_keeps_its_profile_when_the_catalogs_changes() {
    let provider = serve(vec![cached("One."), cached("Two."), cached("New.")]).await;
    let opus = "claude-opus-5-5";
    let first = Profile {
        context: Some(1_000_000),
        max_output: Some(1000),
        ..Profile::default()
    };
    let block = saying(llm(Provider::Anthropic, &provider.url), opus, first);
    let mut manifest = manifest(vec![("claude", block)]);
    let agent = Agent::new("claude", opus);
    manifest.agents.insert("default".into(), agent);
    let catalog = Arc::new(Changing(Mutex::new(manifest)));
    let dir = tempdir().unwrap();
    let host = host_with(
        dir.path(),
        catalog.clone(),
        |toolbox| Arc::new(Worker(toolbox)),
        Vec::new(),
    );

    let mut updates = turn_in(&host, SESSION, "default", json!("One?")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let then = Profile {
        max_output: Some(2000),
        ..Profile::default()
    };
    {
        let mut manifest = catalog.0.lock().unwrap();
        let claude = manifest.llms.get_mut("claude").unwrap();
        claude.models.insert(opus.into(), then);
    }
    send(&host, SESSION, "two", json!("Two?")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let mut updates = turn_in(&host, "fresh", "default", json!("New?")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    let sent = provider.sent();
    assert_eq!(tools(&sent[0]), ["read_attachment"]);
    assert_eq!(tools(&sent[1]), tools(&sent[0]));
    assert_eq!(sent[1]["max_tokens"], 1000);
    let requests = provider.requests.lock().unwrap();
    assert_extends(&requests[1], &requests[0]);
    assert_eq!(
        (tools(&sent[2]), &sent[2]["max_tokens"]),
        (Vec::<&str>::new(), &json!(2000))
    );
}
