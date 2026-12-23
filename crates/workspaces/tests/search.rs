mod support;

use substructure_files::{Error as Files, Grep};
use substructure_workspaces::{Caller, Can, Change, Error, Reach};
use support::*;

impl Acme {
    async fn found(&self, by: &Caller, of: &str, path: &str) -> Result<Vec<String>, Error> {
        self.found_at(by, of, path, None).await
    }

    /// The lines with an `x` at `path`.
    async fn found_at(
        &self,
        by: &Caller,
        of: &str,
        path: &str,
        version: Option<u64>,
    ) -> Result<Vec<String>, Error> {
        let grep = Grep {
            pattern: "x".into(),
            path: path.into(),
            most: 10,
            ..Default::default()
        };
        Ok(self.all.grep(by, of, grep, version).await?.lines)
    }
}

#[tokio::test]
async fn a_search_sees_each_change_at_once_and_old_versions_as_they_were() {
    let acme = acme().await;
    let (ana, notes) = (&acme.ana, acme.anas("notes").await);
    assert!(acme.found(ana, &notes, "").await.unwrap().is_empty());
    acme.write(ana, &notes, "a/one", "x1\n").await;
    assert_eq!(acme.found(ana, &notes, "").await.unwrap(), ["a/one:1:x1"]);
    acme.write(ana, &notes, "two", "no\nx2").await;
    let both = ["a/one:1:x1", "two:2:x2"];
    assert_eq!(acme.found(ana, &notes, "").await.unwrap(), both);
    let change = edit("a/one", "x1", "gone");
    acme.all
        .change(ana, &notes, change, none(), None)
        .await
        .unwrap();
    assert_eq!(acme.found(ana, &notes, "").await.unwrap(), ["two:2:x2"]);
    let delete = Change::Delete { path: "two".into() };
    acme.all
        .change(ana, &notes, delete, none(), None)
        .await
        .unwrap();
    assert!(acme.found(ana, &notes, "").await.unwrap().is_empty());
    assert_eq!(acme.found_at(ana, &notes, "", Some(2)).await.unwrap(), both);
    let missing = acme.found(ana, &notes, "nope").await;
    assert!(matches!(missing, Err(Error::Files(Files::NoText(path))) if path == "nope"));
}

#[tokio::test]
async fn a_search_reads_only_what_its_caller_can_though_all_is_in_memory() {
    let acme = acme().await;
    let notes = acme.anas("notes").await;
    acme.write(&acme.ana, &notes, "open/a", "x open").await;
    acme.write(&acme.ana, &notes, "opened/b", "x secret").await;
    acme.found(&acme.ana, &notes, "").await.unwrap();
    let hidden = acme.found(&acme.ben, &notes, "").await;
    assert!(gone(&hidden, &notes));

    let ben = id(&acme.ben).to_owned();
    let share = acme
        .all
        .share(&acme.ana, &notes, "open", &ben, Can::Read, None);
    let view = share.await.unwrap();
    assert_eq!(
        acme.found(&acme.ben, &notes, "open").await.unwrap(),
        ["open/a:1:x open"]
    );
    for path in ["", "opened", "open/../opened", "opened/b"] {
        assert!(acme.found(&acme.ben, &notes, path).await.is_err(), "{path}");
    }
    assert!(acme.all.corpus(&acme.ben, &notes, None).await.is_err());
    acme.all.cancel(&acme.ana, &view).await.unwrap();
    assert!(gone(&acme.found(&acme.ben, &notes, "open").await, &notes));
    let elsewhere = agent(
        &acme.all,
        &acme.ana,
        id(&acme.ana),
        Can::Read,
        Reach::Only(vec![]),
    );
    assert!(gone(
        &acme.found(&elsewhere.await, &notes, "").await,
        &notes
    ));
}
