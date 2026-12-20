use substructure_host::{BlobError, Blobs, SqliteBlobs};

#[tokio::test(flavor = "multi_thread")]
async fn blobs_are_stored_once_for_each_tenant_by_their_bytes_and_at_most_the_largest_given() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let blobs = SqliteBlobs::open(&path, 8).unwrap();

    let blob = blobs.put("a", b"hello".to_vec()).await.unwrap();
    let again = blobs.put("a", b"hello".to_vec()).await.unwrap();
    let too_big = blobs.put("a", vec![0; 9]).await;

    assert_eq!(
        blob.hash,
        "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
    );
    assert_eq!(blob.size, 5);
    assert_eq!(again, blob);
    assert_eq!(
        blobs.get("a", &blob.hash).await.unwrap(),
        Some(b"hello".to_vec())
    );
    assert_eq!(blobs.get("b", &blob.hash).await.unwrap(), None);
    assert_eq!(blobs.get("a", "missing").await.unwrap(), None);
    blobs.put("b", b"hello".to_vec()).await.unwrap();
    let db = rusqlite::Connection::open(&path).unwrap();
    let rows: u32 = db
        .query_row("SELECT COUNT(*) FROM blobs", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 2);
    assert!(matches!(too_big, Err(BlobError::TooBig(8))));
}
