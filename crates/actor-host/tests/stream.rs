mod support;

use std::time::Duration;

use actor_host::{Executors, Update};
use futures_util::StreamExt;
use substructure::Position;
use support::*;
use tempfile::tempdir;

fn position(update: &Update) -> Position {
    match update {
        Update::Event { position, .. } => *position,
        Update::Progress { .. } => panic!("no progress was sent"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_catch_up_longer_than_a_page_sees_every_event_once_and_in_order_as_commits_land() {
    const FORKS: usize = 1500;
    let dir = tempdir().unwrap();
    let host = start(dir.path(), Executors::new(), Executors::new());
    let mut first = host.subscribe(SESSION, 0).await.unwrap();
    let writer = host.clone();
    let writer = tokio::spawn(async move {
        for n in 0..FORKS {
            let branch = n.to_string();
            act(&writer, &branch, fork(&branch)).await;
        }
    });
    while position(&next(&mut first).await) < 700 {}

    let mut updates = host.subscribe(SESSION, 0).await.unwrap();

    let mut read = Vec::new();
    while read.len() < FORKS {
        read.push(next(&mut updates).await);
    }
    writer.await.unwrap();
    let events = host.events(SESSION, 0, Position::MAX, None);
    let events = events.unwrap().into_iter().enumerate();
    let expected = events.map(|(position, event)| Update::Event {
        position,
        event: event.into(),
    });
    assert_eq!(read, expected.collect::<Vec<_>>());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_subscriber_that_never_reads_is_ended_and_the_rest_carry_on() {
    const FORKS: usize = 1100;
    let dir = tempdir().unwrap();
    let host = start(dir.path(), Executors::new(), Executors::new());
    act(&host, "main", fork("main")).await;
    let idle = host.subscribe(SESSION, 0).await.unwrap();
    let mut reading = host.subscribe(SESSION, 0).await.unwrap();
    let reader = tokio::spawn(async move { while position(&next(&mut reading).await) < FORKS {} });

    for n in 0..FORKS {
        let branch = n.to_string();
        act(&host, &branch, fork(&branch)).await;
    }

    reader.await.unwrap();
    let rest = idle.collect::<Vec<_>>();
    let rest = tokio::time::timeout(Duration::from_secs(10), rest).await;
    assert!(rest.expect("the stream ends").len() < FORKS);
    act(&host, "last", fork("last")).await;
}
