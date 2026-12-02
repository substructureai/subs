use actor_host::{BlobError, Blobs, MAX_BLOB, SqliteBlobs};

#[tokio::test(flavor = "multi_thread")]
async fn blobs_are_stored_once_by_their_bytes_and_at_most_32_mb() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let blobs = SqliteBlobs::open(&path).unwrap();

    let blob = blobs.put(b"hello".to_vec(), "text/plain").await.unwrap();
    let again = blobs.put(b"hello".to_vec(), "text/plain").await.unwrap();
    let too_big = blobs.put(vec![0; MAX_BLOB + 1], "text/plain").await;

    assert_eq!(
        blob.hash,
        "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
    );
    assert_eq!((blob.mime.as_str(), blob.size), ("text/plain", 5));
    assert_eq!(again, blob);
    let found = blobs.get(&blob.hash).await.unwrap();
    assert_eq!(found, Some((b"hello".to_vec(), "text/plain".to_owned())));
    assert_eq!(blobs.get("missing").await.unwrap(), None);
    let db = rusqlite::Connection::open(&path).unwrap();
    let rows: u32 = db
        .query_row("SELECT COUNT(*) FROM blobs", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 1);
    assert!(matches!(too_big, Err(BlobError::TooBig)));
}
