mod support;

use substructure_volumes::{Artifact, Audience, Can, Error, MAIN, Page, Reach};
use support::*;

const LINK: Audience = Audience::Link;
const PRIVATE: Audience = Audience::Private;

impl Acme {
    async fn publish(&self, of: &str, path: &str, to: Audience) -> Result<Artifact, Error> {
        self.all.publish(&self.ana, of, MAIN, path, None, to).await
    }

    /// The text of the page at `path` of `artifact`, for anyone with the link.
    async fn seen(&self, artifact: &Artifact, path: &str) -> Option<String> {
        match self.all.page(None, &artifact.address, path).await {
            Ok(Page::File { bytes, .. }) => Some(String::from_utf8(bytes).unwrap()),
            Ok(Page::Folder(_)) => panic!("a folder"),
            Err(Error::NotFound(_)) => None,
            Err(error) => panic!("{error}"),
        }
    }
}

#[tokio::test]
async fn a_page_keeps_its_address_and_changes_only_when_published_again() {
    let acme = acme().await;
    let site = acme.anas("site").await;
    let ana = &acme.ana;
    acme.write(ana, &site, "app/index.html", "one").await;
    acme.write(ana, &site, "secret.txt", "not published").await;
    let made = acme.publish(&site, "app", PRIVATE).await.unwrap();
    acme.all
        .set_audience(&acme.dana, &made.address, LINK)
        .await
        .unwrap();
    let edited = acme.change(ana, &site, edit("app/index.html", "one", "two"));
    let edited = edited.await.unwrap().snapshot;
    assert_eq!(
        acme.seen(&made, "").await.unwrap(),
        "one",
        "saving publishes nothing"
    );

    let again = acme.publish(&site, "app/", LINK).await.unwrap();
    assert_eq!(again.address, made.address);
    assert_ne!(again.snapshot, made.snapshot);
    assert_eq!(acme.seen(&made, "").await.unwrap(), "two");
    assert_eq!(acme.publish(&site, "app", LINK).await.unwrap(), again);
    acme.write(ana, &site, "app/index.html", "three").await;
    let at = acme.all.publish(ana, &site, &edited, "app", None, LINK);
    assert_eq!(at.await.unwrap().snapshot, again.snapshot);
    let outside = acme.all.page(None, &made.address, "secret.txt").await;
    assert!(outside.is_err(), "only what was published is there");

    acme.all.set_deleted(ana, &site, true).await.unwrap();
    assert_eq!(
        acme.seen(&made, "").await.unwrap(),
        "two",
        "it outlives its source"
    );
}

#[tokio::test]
async fn a_page_is_private_until_a_person_who_may_opens_it_and_can_be_closed_again() {
    let acme = acme().await;
    let site = acme.anas("site").await;
    acme.write(&acme.ana, &site, "a.html", "hi").await;
    let made = acme.publish(&site, "a.html", PRIVATE).await.unwrap();
    assert_eq!(acme.seen(&made, "").await, None);
    for (who, sees) in [
        (&acme.ana, true),
        (&acme.ben, false),
        (&acme.bot_agent, false),
    ] {
        let page = acme.all.page(Some(who), &made.address, "").await;
        assert_eq!(page.is_ok(), sees);
        let listed = acme.all.artifacts(who).await.unwrap();
        assert_eq!(listed.contains(&made), sees);
    }

    let agent = agent(
        &acme.all,
        &acme.ana,
        id(&acme.ana),
        Can::Manage,
        Reach::Everything,
    )
    .await;
    let open = |by| acme.all.set_audience(by, &made.address, LINK);
    assert!(matches!(open(&agent).await, Err(Error::NotAPerson)));
    assert!(gone(&open(&acme.ben).await, &made.address));
    assert!(
        matches!(open(&acme.ana).await, Err(Error::Refused(_))),
        "Ana is no admin"
    );
    let told = acme
        .all
        .publish(&agent, &site, MAIN, "a.html", None, LINK)
        .await;
    assert!(
        matches!(told, Err(Error::Refused(_))),
        "an agent can't by publishing"
    );
    assert_eq!(acme.seen(&made, "").await, None);

    open(&acme.dana).await.unwrap();
    assert_eq!(acme.seen(&made, "").await.unwrap(), "hi");
    let blind = acme
        .all
        .publish(&agent, &site, MAIN, "a.html", None, PRIVATE)
        .await;
    assert!(
        matches!(blind, Err(Error::Refused(_))),
        "it must know who sees it"
    );
    let close = acme.all.set_audience(&acme.dana, &made.address, PRIVATE);
    close.await.unwrap();
    assert_eq!(acme.seen(&made, "").await, None);
}

#[tokio::test]
async fn only_who_can_edit_a_folder_publishes_it_and_nothing_else_changes_a_page() {
    let acme = acme().await;
    let site = acme.anas("site").await;
    acme.write(&acme.ana, &site, "a.html", "hi").await;
    let ben = id(&acme.ben).to_owned();
    let share = acme.all.share(&acme.ana, &site, "", &ben, Can::Read, None);
    share.await.unwrap();
    let read_only = acme
        .all
        .publish(&acme.ben, &site, MAIN, "a.html", None, PRIVATE)
        .await;
    assert!(matches!(read_only, Err(Error::Denied { .. })));
    let made = acme.publish(&site, "a.html", PRIVATE).await.unwrap();
    for change in [
        edit("a.html", "hi", "bye"),
        write("b", "new"),
        delete("a.html"),
    ] {
        let changed = acme
            .all
            .change(&acme.ana, &made.volume, MAIN, vec![change], none());
        assert!(matches!(changed.await, Err(Error::Refused(_))));
    }
    let import = acme
        .all
        .import(&acme.ana, &made.volume, MAIN, vec![], "import", none());
    assert!(matches!(import.await, Err(Error::Refused(_))));
    let merge = acme.all.merge(&acme.ana, &made.volume, MAIN, MAIN, none());
    assert!(matches!(merge.await, Err(Error::Refused(_))));
    acme.all
        .set_deleted(&acme.ana, &made.volume, true)
        .await
        .unwrap();
    let page = acme.all.page(Some(&acme.ana), &made.address, "").await;
    assert!(gone(&page, &made.address));
    let again = acme.publish(&site, "a.html", PRIVATE).await;
    assert!(
        matches!(again, Err(Error::Refused(_))),
        "what a person took down stays down"
    );
}

#[tokio::test]
async fn a_folder_opens_as_its_index_and_one_without_as_a_list() {
    let acme = acme().await;
    let site = acme.anas("site").await;
    for (path, text) in [
        ("index.html", "top"),
        ("docs/index.html", "docs"),
        ("img/a.svg", "<svg/>"),
    ] {
        acme.write(&acme.ana, &site, path, text).await;
    }
    let made = acme.publish(&site, "", PRIVATE).await.unwrap();
    let page = async |path: &str| {
        acme.all
            .page(Some(&acme.ana), &made.address, path)
            .await
            .unwrap()
    };
    for (path, text, folder) in [
        ("", "top", true),
        ("docs/", "docs", true),
        ("docs/index.html", "docs", false),
    ] {
        let Page::File {
            bytes, of_folder, ..
        } = page(path).await
        else {
            panic!("{path}");
        };
        assert_eq!((bytes, of_folder), (text.as_bytes().to_vec(), folder));
    }
    assert!(matches!(page("img").await, Page::Folder(entries) if entries[0].name == "a.svg"));
}
