mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Json;
use axum::Router;
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use serde_json::{Value, json};
use substructure_agent::{Connections, Headers, Manifest, McpServer};
use substructure_host::Owner;
use support::listen;

/// A host serving `documents`, each `(path, body)` with its `{host}` the
/// host it was asked at, and counting what it is asked.
async fn documents(documents: Vec<(&'static str, Value)>) -> (String, Arc<AtomicUsize>) {
    let asked = Arc::new(AtomicUsize::new(0));
    let serve = move |State(asked): State<Arc<AtomicUsize>>, request: Request| {
        let documents = documents.clone();
        async move {
            asked.fetch_add(1, Ordering::SeqCst);
            let host = request.headers()[header::HOST].to_str().unwrap().to_owned();
            let found = documents
                .iter()
                .find(|(path, _)| *path == request.uri().path());
            match found {
                Some((_, body)) => {
                    let body = body.to_string().replace("{host}", &host);
                    Json(serde_json::from_str::<Value>(&body).unwrap()).into_response()
                }
                None => StatusCode::NOT_FOUND.into_response(),
            }
        }
    };
    let app = Router::new().fallback(serve).with_state(asked.clone());
    (listen(app).await, asked)
}

fn owner() -> Owner {
    Owner {
        tenant: "tenant".into(),
        id: "ana".into(),
    }
}

fn connections(servers: Vec<(&str, McpServer)>) -> Connections {
    let manifest = Manifest {
        mcp: servers
            .into_iter()
            .map(|(name, server)| (name.into(), server))
            .collect(),
        ..Manifest::default()
    };
    Connections::new(Arc::new(manifest), 1 << 20, None).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_takes_its_config_its_resource_metadatas_oauth_or_nothing_and_shows_its_card() {
    let metadata = |resource: &str| {
        json!({"resource": resource, "authorization_servers": ["https://auth.example"],
               "scopes_supported": ["repo"]})
    };
    let (host, asked) = documents(vec![
        (
            "/.well-known/oauth-protected-resource/mcp",
            metadata("http://{host}/mcp"),
        ),
        (
            "/.well-known/oauth-protected-resource/other",
            metadata("http://{host}/elsewhere"),
        ),
        (
            "/mcp/server-card",
            json!({"name": "io.github/mcp", "title": "GitHub", "version": "1.0",
            "icons": [{"src": "https://github.com/icon.png"}], "repository": {"url": "…"}}),
        ),
    ])
    .await;
    let (root, _) = documents(vec![(
        "/.well-known/oauth-protected-resource",
        json!({"resource": "http://{host}/", "authorization_servers": ["https://login.example"]}),
    )])
    .await;
    let mut keyed = McpServer::new(&format!("{host}/mcp"));
    keyed.headers = Headers([("Authorization".into(), "Bearer k1".into())].into());
    let connections = connections(vec![
        ("github", McpServer::new(&format!("{host}/mcp/"))),
        ("keyed", keyed),
        ("other", McpServer::new(&format!("{host}/other"))),
        ("plain", McpServer::new(&format!("{host}/plain"))),
        ("rooted", McpServer::new(&format!("{root}/v1/mcp"))),
    ]);

    let read = connections.of(&owner()).await.unwrap();
    let before = asked.load(Ordering::SeqCst);
    let again = connections.of(&owner()).await.unwrap();

    let card = json!({"name": "io.github/mcp", "title": "GitHub",
                      "icons": [{"src": "https://github.com/icon.png"}]});
    assert_eq!(
        read["github"],
        json!({"url": format!("{host}/mcp/"), "auth": "oauth",
        "issuer": "https://auth.example", "scopes_supported": ["repo"], "card": card})
    );
    assert_eq!(
        read["keyed"],
        json!({"url": format!("{host}/mcp"), "auth": "config", "card": card})
    );
    assert_eq!(
        read["other"],
        json!({"url": format!("{host}/other"), "auth": "none"})
    );
    assert_eq!(
        read["plain"],
        json!({"url": format!("{host}/plain"), "auth": "none"})
    );
    assert_eq!(
        read["rooted"],
        json!({"url": format!("{root}/v1/mcp"), "auth": "oauth",
        "issuer": "https://login.example"})
    );
    assert_eq!(read, again);
    assert_eq!(asked.load(Ordering::SeqCst), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_cant_be_reached_takes_nothing_this_time_and_is_asked_again() {
    let busy = |State(asked): State<Arc<AtomicUsize>>| async move {
        asked.fetch_add(1, Ordering::SeqCst);
        StatusCode::SERVICE_UNAVAILABLE
    };
    let asked = Arc::new(AtomicUsize::new(0));
    let host = listen(Router::new().fallback(busy).with_state(asked.clone())).await;
    let connections = connections(vec![("busy", McpServer::new(&format!("{host}/mcp")))]);

    let read = connections.of(&owner()).await.unwrap();
    let once = asked.load(Ordering::SeqCst);
    connections.of(&owner()).await.unwrap();

    assert_eq!(
        read["busy"],
        json!({"url": format!("{host}/mcp"), "auth": "none"})
    );
    assert!(asked.load(Ordering::SeqCst) > once);
}
