mod support;

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::json;
use substructure_agent::{Input, Llm, Manifest, Profile, Profiles, Provider};
use support::provider::serve_models;

fn llm(provider: Provider, url: &str) -> Llm {
    Llm {
        base_url: Some(url.into()),
        key: "key".into(),
        ..Llm::new(provider)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_profile_is_what_the_provider_says_under_the_catalogs_overrides() {
    let opus = json!({"id": "claude-opus-5-5", "max_input_tokens": 1_000_000, "max_tokens": 128_000,
        "capabilities": {"image_input": {"supported": true}}});
    let reader = json!({"id": "claude-reader", "max_input_tokens": 200_000, "max_tokens": 64_000,
        "capabilities": {"image_input": {"supported": false}}});
    let anthropic = serve_models(Vec::new(), vec![opus, reader]).await;
    let qwen = json!({"id": "qwen/qwen3", "context_length": 262_144,
        "top_provider": {"max_completion_tokens": 32_768},
        "architecture": {"input_modalities": ["text", "file", "audio"]}});
    let openrouter = serve_models(Vec::new(), vec![qwen]).await;
    let none = serve_models(Vec::new(), Vec::new()).await;
    let router_url = openrouter.url.replace("127.0.0.1", "openrouter.ai");
    let manifest = Manifest {
        llms: HashMap::from([
            ("claude".into(), llm(Provider::Anthropic, &anthropic.url)),
            ("router".into(), llm(Provider::Openai, &router_url)),
            ("gpt".into(), llm(Provider::Openai, &none.url)),
            ("lost".into(), llm(Provider::Anthropic, &none.url)),
        ]),
        models: HashMap::from([
            (
                "claude-opus-5-5".into(),
                Profile {
                    max_output: Some(8000),
                    cache: Some(vec!["1h".into()]),
                    ..Profile::default()
                },
            ),
            (
                "qwen/qwen3".into(),
                Profile {
                    context: Some(100_000),
                    ..Profile::default()
                },
            ),
        ]),
        ..Manifest::default()
    };
    let http = reqwest::Client::builder()
        .resolve("openrouter.ai", "127.0.0.1:0".parse().unwrap())
        .build()
        .unwrap();
    let profiles = Profiles::new(Arc::new(manifest), http);
    let profile = async |llm, model| profiles.profile(llm, model).await.unwrap();
    use Input::*;

    assert_eq!(
        profile("claude", "claude-opus-5-5").await,
        Profile {
            model: "claude-opus-5-5".into(),
            context: Some(1_000_000),
            max_output: Some(8000),
            inputs: Some(vec![Text, Image, Pdf]),
            max_request: Some(32 << 20),
            cache: Some(vec!["1h".into()]),
            ..Profile::default()
        }
    );
    let reader = profile("claude", "claude-reader").await;
    assert_eq!(reader.inputs, Some(vec![Text, Pdf]));
    assert_eq!(
        (reader.context, reader.max_output),
        (Some(200_000), Some(64_000))
    );
    assert_eq!(
        profile("router", "qwen/qwen3").await,
        Profile {
            model: "qwen/qwen3".into(),
            context: Some(100_000),
            max_output: Some(32_768),
            inputs: Some(vec![Text, Pdf]),
            ..Profile::default()
        }
    );
    let gpt = profile("gpt", "gpt-5.1").await;
    assert_eq!(
        (gpt.inputs, gpt.max_output),
        (Some(vec![Text, Image, Pdf]), None)
    );
    let lost = profile("lost", "claude-old").await;
    let usual = (None, Some(64_000), Some(32 << 20));
    assert_eq!((lost.context, lost.max_output, lost.max_request), usual);

    profile("claude", "claude-opus-5-5").await;
    profile("lost", "claude-old").await;
    let looked_up =
        |provider: &support::provider::Provider| provider.looked_up.lock().unwrap().clone();
    assert_eq!(
        looked_up(&anthropic),
        ["/v1/models/claude-opus-5-5", "/v1/models/claude-reader"]
    );
    assert_eq!(looked_up(&openrouter), ["/v1/models"]);
    assert_eq!(looked_up(&none), ["/v1/models/claude-old"]);
}
