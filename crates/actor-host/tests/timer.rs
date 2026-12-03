mod support;

use std::time::SystemTime;

use actor_host::Timer;
use serde_json::json;
use substructure::{Action, NewCall, Outcome, Time};
use support::*;
use tempfile::tempdir;
use tokio::runtime::Runtime;

fn now() -> u64 {
    SystemTime::UNIX_EPOCH.elapsed().unwrap().as_millis() as u64
}

fn timer(at: u64) -> NewCall {
    NewCall {
        body: json!({ "at": at }),
        ..call("timer")
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_timer_closes_ok_at_its_time() {
    let dir = tempdir().unwrap();
    let host = start(dir.path(), only("timer", Timer));
    act(&host, "main", fork("main")).await;
    let mut updates = host.subscribe(SESSION, 0).await.unwrap();
    let at = now() + 200;

    act(&host, "main", Action::Send(timer(at))).await;

    assert_eq!(closed(&mut updates, "timer").await, (Outcome::Ok, None));
    assert!(now() >= at);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_timer_in_the_past_closes_at_once() {
    let dir = tempdir().unwrap();
    let host = start(dir.path(), only("timer", Timer));
    act(&host, "main", fork("main")).await;
    let mut updates = host.subscribe(SESSION, 0).await.unwrap();

    act(&host, "main", Action::Send(timer(1))).await;

    assert_eq!(closed(&mut updates, "timer").await, (Outcome::Ok, None));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_timer_past_its_deadline_times_out() {
    let dir = tempdir().unwrap();
    let host = start(dir.path(), only("timer", Timer));
    act(&host, "main", fork("main")).await;
    let mut updates = host.subscribe(SESSION, 0).await.unwrap();
    let late = NewCall {
        deadline: Some(Time(now())),
        ..timer(now() + 60_000)
    };

    act(&host, "main", Action::Send(late)).await;

    let timer = closed(&mut updates, "timer").await;
    assert_eq!(timer, (Outcome::TimedOut, None));
}

#[test]
fn a_restart_before_its_time_still_closes_a_timer_on_time() {
    let dir = tempdir().unwrap();
    let at = now() + 500;
    Runtime::new().unwrap().block_on(async {
        let host = start(dir.path(), only("timer", Timer));
        act(&host, "main", fork("main")).await;
        act(&host, "main", Action::Send(timer(at))).await;
    });

    Runtime::new().unwrap().block_on(async {
        let host = start(dir.path(), only("timer", Timer));
        let mut updates = host.subscribe(SESSION, 0).await.unwrap();

        assert_eq!(closed(&mut updates, "timer").await, (Outcome::Ok, None));
        assert!(now() >= at);
    });
}
