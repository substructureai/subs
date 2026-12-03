mod support;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use actor_host::{Executor, Run, Update, Updates};
use async_trait::async_trait;
use serde_json::{Value, json};
use substructure::{BRANCH, Command, Event, Outcome};
use substructure_agent::{
    Agent, Catalog, Context, Input, Limits, Llm, MODEL, Manifest, Mode, Price, Profile, Provider,
    Rules, State, Subagent, SubagentTools, Usage, Worker,
};
use support::host::{SESSION, closed, delegates, host_with, next, send, turn_in};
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
        (
            "eu",
            block(Provider::Openai, Some("https://eu.openrouter.ai/api/v1")),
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
            system_messages: Some(true),
            defer_loading: Some(true),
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
    let missing = manifest.model("nowhere", "gpt-5.1").await;
    assert_eq!(missing, Err("no llm is named nowhere".into()));
}

#[tokio::test]
async fn openais_api_takes_pdfs_with_any_model_that_takes_images() {
    let listed: Value = serde_json::from_str(include_str!("../models.json")).unwrap();
    let manifest = manifest(vec![("gpt", block(Provider::Openai, None))]);

    for model in ["gpt-5", "gpt-5.1", "gpt-5.2", "gpt-5.4-mini"] {
        let input = &listed["openai"][model]["modalities"]["input"];
        assert_eq!(*input, json!(["text", "image"]), "{model}");
        let profile = manifest.model("gpt", model).await.unwrap();
        assert_eq!(profile.inputs, Some(vec![Text, Image, Pdf]), "{model}");
    }
    let embedding = manifest.model("gpt", "text-embedding-3-small").await;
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

/// A host whose default worker runs on `catalog`.
fn host_on(dir: &std::path::Path, catalog: Arc<dyn Catalog>) -> Arc<actor_host::Host> {
    host_with(
        dir,
        catalog,
        |toolbox| Arc::new(Worker(toolbox)),
        Vec::new(),
    )
}

/// `catalog`'s profile of `model` on block `claude` is now `profile`.
fn change(catalog: &Changing, model: &str, profile: Profile) {
    let mut manifest = catalog.0.lock().unwrap();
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
async fn a_branch_keeps_its_limits_until_its_model_changes() {
    let answers = ["One.", "Two.", "Three.", "Four.", "Five.", "New."];
    let provider = serve(answers.map(cached).into()).await;
    let opus = "claude-opus-5-5";
    let block = saying(llm(Provider::Anthropic, &provider.url), opus, writing(1000));
    let mut manifest = manifest(vec![("claude", block)]);
    let agent = Agent::new("claude", opus);
    manifest.agents.insert("default".into(), agent);
    let catalog = Arc::new(Changing(Mutex::new(manifest)));
    let dir = tempdir().unwrap();
    let host = host_on(dir.path(), catalog.clone());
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
    ask("sonnet", json!({"config": {"model": "claude-sonnet-5"}})).await;
    ask("four", json!("Four?")).await;
    ask("back", json!({"config": {"model": null}})).await;
    ask("five", json!("Five?")).await;
    let mut updates = turn_in(&host, "fresh", "default", json!("New?")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    let sent = provider.sent();
    assert_eq!(tools(&sent[0]), ["read_attachment"]);
    assert_eq!(tools(&sent[1]), tools(&sent[0]));
    let requests = provider.requests.lock().unwrap();
    assert_extends(&requests[1], &requests[0]);
    let max_tokens: Vec<&Value> = sent.iter().map(|sent| &sent["max_tokens"]).collect();
    assert_eq!(max_tokens, [1000, 1000, 1000, 64_000, 2000, 2000]);
    assert_eq!(tools(&sent[5]), Vec::<&str>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_forked_subagent_on_its_callers_model_keeps_its_callers_limits() {
    let provider = serve(vec![
        cached("One."),
        delegates("default", "Look."),
        cached("Looked."),
        cached("Done."),
    ])
    .await;
    let opus = "claude-opus-5-5";
    let block = saying(llm(Provider::Anthropic, &provider.url), opus, writing(1000));
    let mut manifest = manifest(vec![("claude", block)]);
    let itself = Subagent {
        agent: "default".into(),
        description: None,
        context: Context::Fork,
        mode: Mode::Blocking,
    };
    let agent = Agent {
        subagents: vec![itself],
        ..Agent::new("claude", opus)
    };
    manifest.agents.insert("default".into(), agent);
    let catalog = Arc::new(Changing(Mutex::new(manifest)));
    let dir = tempdir().unwrap();
    let host = host_on(dir.path(), catalog.clone());
    let mut updates = turn_in(&host, SESSION, "default", json!("One?")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    change(&catalog, opus, writing(2000));

    send(&host, SESSION, "two", json!("Look at it.")).await;
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);

    let sent = provider.sent();
    let max_tokens: Vec<&Value> = sent.iter().map(|sent| &sent["max_tokens"]).collect();
    assert_eq!(max_tokens, [1000, 1000, 1000, 1000]);
    assert_eq!(tools(&sent[2]), tools(&sent[1]));
}

#[test]
fn a_kept_state_holds_limits_as_plain_numbers_and_reads_fields_it_does_not_know() {
    let state = State {
        rules: Some(Rules {
            limits: Limits {
                llm: "claude".into(),
                model: "claude-opus-5-5".into(),
                max_image: Some(5 << 20),
                max_request: Some(32 << 20),
                ..Limits::default()
            },
            text: Some(4000),
            max_depth: 2,
            subagent_tools: SubagentTools::Single,
            compact_at: 0.8,
        }),
        depth: 1,
        ..State::default()
    };
    let saved = serde_json::to_value(&state).unwrap();
    assert_eq!(
        saved["rules"]["limits"],
        json!({"llm": "claude", "model": "claude-opus-5-5", "max_image": 5 << 20, "max_request": 32 << 20})
    );
    assert_eq!(saved["rules"]["subagent_tools"], "single");
    assert_eq!(serde_json::from_value::<State>(saved).unwrap(), state);

    let later = json!({
        "config": {"effort": "high"},
        "depth": 2,
        "working": ["h1"],
        "rules": {
            "limits": {"context": 1000, "max_audio": 100, "price": {"input": 1.0, "reasoning": 2.0}},
            "max_depth": 2,
            "subagent_tools": "per_agent",
            "compact_at": 0.8,
            "max_lines": 10,
        },
    });
    let state: State = serde_json::from_value(later).unwrap();
    assert_eq!((state.depth, state.working), (2, vec!["h1".to_owned()]));
    assert_eq!(state.config.0["effort"], "high");
    assert_eq!(state.rules.unwrap().limits.context, Some(1000));
}

/// The default worker, whose every state it spoils.
struct Spoils(Worker);

#[async_trait]
impl Executor for Spoils {
    async fn run(&self, run: Run) -> Command {
        match self.0.run(run).await {
            Command::Decide { call, actions, .. } => Command::Decide {
                call,
                actions,
                state: Some(json!({"depth": "two"})),
            },
            failed => failed,
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_state_that_cant_be_read_fails_the_decision() {
    let provider = serve(vec![cached("One.")]).await;
    let mut manifest = manifest(vec![("claude", llm(Provider::Anthropic, &provider.url))]);
    let agent = Agent::new("claude", "claude-opus-5-5");
    manifest.agents.insert("default".into(), agent);
    let dir = tempdir().unwrap();
    let host = host_with(
        dir.path(),
        Arc::new(manifest),
        |toolbox| Arc::new(Spoils(Worker(toolbox))),
        Vec::new(),
    );

    let mut updates = turn_in(&host, SESSION, "default", json!("One?")).await;

    let (outcome, reason) = closed(&mut updates, BRANCH).await;
    assert_eq!(outcome, Outcome::Error);
    let reason = reason.unwrap();
    let reason = reason["message"].as_str().unwrap();
    assert!(
        reason.starts_with("the branch's state can't be read: invalid type"),
        "{reason}"
    );
}
