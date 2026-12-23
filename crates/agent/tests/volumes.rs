mod support;

use std::sync::Arc;

use axum::Router;
use axum::extract::Path;
use axum::http::StatusCode;
use axum::routing::get;
use flate2::Compression;
use flate2::write::GzEncoder;
use serde_json::json;
use substructure::{BRANCH, Outcome};
use substructure_agent::{Agent, Manifest, Volume};
use support::host::*;
use support::provider::serve;
use support::{LEAD, listen, manifest, masked, results};
use tempfile::tempdir;

/// A tarball of a shop whose README says `about`.
fn shop(about: &str) -> Vec<u8> {
    let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    let readme = format!("# {about}\n");
    for (path, text) in [
        ("shop-1/README.md", &*readme),
        ("shop-1/src/cart.rs", "fn total() {}\nfn tax() {}\n"),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_size(text.len() as u64);
        tar.append_data(&mut header, path, text.as_bytes()).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

/// The URL of a server with the shop at two branches.
async fn shops() -> String {
    let tarball = async |Path(at): Path<String>| match &*at {
        "main" => Ok(shop("Shop")),
        "feat/new" => Ok(shop("New")),
        _ => Err(StatusCode::NOT_FOUND),
    };
    let app = Router::new().route("/shop/{at}", get(tarball));
    format!("{}/shop/{{ref}}", listen(app).await)
}

/// Agent `default`, which reaches volume `shop` of two.
async fn reaching(url: &str) -> Arc<Manifest> {
    let agent = Agent {
        volumes: Some(vec!["shop".into()]),
        ..support::agent(LEAD)
    };
    let mut manifest = manifest(url, vec![("default", agent)], vec![]);
    let volume = Volume {
        description: Some("The shop's code.".into()),
        ..Volume::new(&shops().await)
    };
    manifest.volumes.insert("other".into(), volume.clone());
    manifest.volumes.insert("shop".into(), volume);
    Arc::new(manifest)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_works_on_a_volume_at_a_branch_and_moves_none() {
    let dir = tempdir().unwrap();
    let on = |mut input: serde_json::Value| {
        input["volume"] = json!("shop");
        input
    };
    let call = |n: usize, tool: &str, input| tool_use(n, &format!("t{n}"), tool, input);
    let edits = json!([
        {"path": "README.md", "old_text": "Shop", "new_text": "Mine"},
        {"path": "src/cart.rs", "old_text": "tax", "new_text": "vat"},
    ]);
    let provider = serve(vec![
        asks(&[call(
            0,
            "file_list",
            on(json!({"ref": "main", "glob": "**"})),
        )]),
        asks(&[call(
            0,
            "Grep",
            on(json!({"ref": "main", "pattern": "tax"})),
        )]),
        asks(&[call(
            0,
            "file_read",
            on(json!({"ref": "feat/new", "path": "README.md"})),
        )]),
        asks(&[call(
            0,
            "file_read",
            on(json!({"ref": "nope", "path": "README.md"})),
        )]),
        asks(&[call(
            0,
            "file_edit",
            on(json!({"ref": "main", "edits": edits})),
        )]),
        asks(&[call(
            0,
            "file_diff",
            on(json!({"from": "main", "to": "$REF", "path": "src"})),
        )]),
        asks(&[call(
            0,
            "file_merge",
            on(json!({"from": "$REF", "into": "main"})),
        )]),
        asks(&[call(
            0,
            "file_read",
            on(json!({"ref": "main", "path": "README.md"})),
        )]),
        asks(&[call(
            0,
            "file_list",
            json!({"ref": "main", "volume": "other"}),
        )]),
        asks(&[call(
            0,
            "file_copy",
            json!({"ref": "main", "from": "src", "from_volume": "shop"}),
        )]),
        asks(&[call(0, "file_list", json!({"ref": "$REF", "path": "src"}))]),
        answer("Done."),
    ])
    .await;
    let host = host(dir.path(), reaching(&provider.url).await);

    let mut updates = turn_in(&host, SESSION, "default", json!("Look.")).await;

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    let sent = provider.sent();
    let system = sent[0]["system"].to_string();
    assert!(system.contains("- shop: The shop's code."), "{system}");
    assert!(!system.contains("- other"), "{system}");
    let messages = sent.last().unwrap()["messages"].as_array().unwrap().iter();
    let said = messages.skip(2).step_by(2).flat_map(results);
    let said: Vec<String> = said.map(|said| masked(&said)).collect();
    assert_eq!(
        said,
        [
            "README.md (7 bytes, 1 line)\nsrc/cart.rs (26 bytes, 2 lines)",
            "src/cart.rs:2:fn tax() {}",
            "# New\n",
            "shop can't be read at \"nope\": it does not exist",
            "{\"changed\":[\"README.md (7 bytes, 1 line)\",\"src/cart.rs (26 bytes, 2 lines)\"],\
             \"ref\":\"REF\",\"volume\":\"shop\"}",
            "--- a/src/cart.rs\n+++ b/src/cart.rs\n@@ -1,2 +1,2 @@\n fn total() {}\n-fn tax() {}\n\
             +fn vat() {}\n",
            "you can edit this, not manage it",
            "# Shop\n",
            "no volume is named other. There are: shop. Leave volume out for your own files.",
            "{\"changed\":[\"src/\"],\"ref\":\"REF\"}",
            "src/cart.rs (26 bytes, 2 lines)",
        ]
    );
}
