use std::collections::HashMap;

use axum::extract::Form;
use axum::http::{HeaderMap, header};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use tokio::net::TcpListener;

/// An MCP server at `{url}/mcp` whose sign-in server is `{url}/as`, and
/// whose token response names Ana in an ID token; and a server `docs`
/// that takes no sign-in.
pub async fn servers() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let host = |headers: &HeaderMap| format!("http://{}", headers[header::HOST].to_str().unwrap());
    let resource = move |headers: HeaderMap| async move {
        let host = host(&headers);
        Json(
            json!({"resource": format!("{host}/mcp"), "authorization_servers": [format!("{host}/as")]}),
        )
    };
    let metadata = move |headers: HeaderMap| async move {
        let host = host(&headers);
        Json(json!({"issuer": format!("{host}/as"),
            "authorization_endpoint": format!("{host}/as/authorize"),
            "token_endpoint": format!("{host}/as/token"),
            "registration_endpoint": format!("{host}/as/register"),
            "response_types_supported": ["code"], "code_challenge_methods_supported": ["S256"]}))
    };
    let register = |Json(asked): Json<Value>| async move {
        Json(json!({"client_id": "registered", "redirect_uris": asked["redirect_uris"]}))
    };
    let issuer = format!("{url}/as");
    let token = move |Form(_): Form<HashMap<String, String>>| async move {
        let part = |value: Value| URL_SAFE_NO_PAD.encode(value.to_string());
        let exp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        let claims = json!({"iss": issuer, "aud": "registered", "exp": exp.as_secs() + 600,
                            "sub": "u1", "email": "ana@acme.dev"});
        let id_token = format!("{}.{}.sig", part(json!({"alg": "none"})), part(claims));
        Json(
            json!({"access_token": "at-1", "token_type": "Bearer", "expires_in": 3600,
                    "refresh_token": "rt-1", "id_token": id_token}),
        )
    };
    let app = Router::new()
        .route("/.well-known/oauth-protected-resource/mcp", get(resource))
        .route("/.well-known/oauth-authorization-server/as", get(metadata))
        .route("/as/register", post(register))
        .route("/as/token", post(token));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}
