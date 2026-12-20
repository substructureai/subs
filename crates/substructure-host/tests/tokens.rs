use rusqlite::Connection;
use serde_json::json;
use substructure_host::{Owner, SqliteTokens, StoreError, Tokens};

fn owner(id: &str) -> Owner {
    Owner {
        tenant: "acme".into(),
        id: id.into(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tokens_are_sealed_to_their_owner_and_server_and_open_only_with_their_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let tokens = SqliteTokens::open(&path, &[1; 32]).unwrap();
    let (ana, bo) = (owner("ana"), owner("bo"));
    let login = json!({"access_token": "at-secret"});

    tokens.put(&ana, "github", &login).await.unwrap();

    assert_eq!(tokens.get(&ana, "github").await.unwrap(), Some(login));
    assert_eq!(tokens.get(&bo, "github").await.unwrap(), None);
    assert_eq!(tokens.get(&ana, "gmail").await.unwrap(), None);
    let db = Connection::open(&path).unwrap();
    let sealed: Vec<u8> = db
        .query_row("SELECT sealed FROM tokens", [], |row| row.get(0))
        .unwrap();
    assert!(!sealed.windows(9).any(|bytes| bytes == b"at-secret"));
    let other_key = SqliteTokens::open(&path, &[2; 32]).unwrap();
    let other_key = other_key.get(&ana, "github").await;
    assert!(matches!(other_key, Err(StoreError::Sealed)));
    db.execute("UPDATE tokens SET owner = 'bo'", []).unwrap();
    assert!(matches!(
        tokens.get(&bo, "github").await,
        Err(StoreError::Sealed)
    ));

    tokens.delete(&bo, "github").await.unwrap();
    assert_eq!(tokens.get(&bo, "github").await.unwrap(), None);
}
