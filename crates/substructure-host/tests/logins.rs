use substructure::Time;
use substructure_host::Logins;

const SECOND: u64 = 1000;
const DAY: u64 = 24 * 60 * 60 * SECOND;

async fn logins(dir: &tempfile::TempDir) -> Logins {
    let logins = Logins::open(dir.path().join("sessions.db")).unwrap();
    logins.start("l1", Time(DAY)).await.unwrap();
    logins
}

#[tokio::test(flavor = "multi_thread")]
async fn each_refresh_takes_the_last_turn_and_a_lost_reply_can_be_asked_for_again() {
    let dir = tempfile::tempdir().unwrap();
    let logins = logins(&dir).await;
    let refresh = async |turn, at| logins.refresh("l1", turn, Time(DAY + at)).await.unwrap();

    assert_eq!(refresh(0, 0).await, Some(1));
    assert_eq!(refresh(0, 59 * SECOND).await, Some(1));
    assert_eq!(refresh(1, 60 * SECOND).await, Some(2));
    assert_eq!(logins.refresh("l2", 0, Time(DAY)).await.unwrap(), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_used_twice_ends_the_login() {
    let dir = tempfile::tempdir().unwrap();
    let logins = logins(&dir).await;
    let refresh = async |turn, at| logins.refresh("l1", turn, Time(DAY + at)).await.unwrap();

    assert_eq!(refresh(0, 0).await, Some(1));
    assert_eq!(refresh(0, 61 * SECOND).await, None);
    assert_eq!(refresh(1, 61 * SECOND).await, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_login_unused_for_30_days_has_ended() {
    let dir = tempfile::tempdir().unwrap();
    let logins = logins(&dir).await;

    let used = logins.refresh("l1", 0, Time(31 * DAY)).await.unwrap();
    let late = logins.refresh("l1", 1, Time(61 * DAY + 1)).await.unwrap();

    assert_eq!((used, late), (Some(1), None));
}
