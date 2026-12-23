mod support;

use substructure_volumes::{Caller, Can, Error, MAIN, Reach};
use support::*;

const PAST: Option<u64> = Some(1);

#[tokio::test]
async fn a_private_volume_does_not_exist_for_anyone_else() {
    let acme = acme().await;
    let notes = acme
        .all
        .create(&acme.ana, "notes", None, none())
        .await
        .unwrap()
        .id;
    acme.write(&acme.ana, &notes, "a.md", "secret").await;

    let (chat, _) = acme.chat().await;
    for caller in [&acme.ben, &acme.dana, &acme.bot_agent, &chat] {
        assert!(acme.hidden(caller, &notes).await, "{caller:?}");
        let write = acme
            .all
            .change(caller, &notes, MAIN, vec![write("b.md", "x")], none())
            .await;
        assert!(gone(&write, &notes));
        assert!(gone(&acme.all.admin_opens(caller, &notes).await, &notes));
    }
    let made_up = acme.all.read(&acme.ben, "vol_0", MAIN, "a.md").await;
    assert!(gone(&made_up, "vol_0"), "it reads as one never made");
}

#[tokio::test]
async fn a_teams_volume_is_private_until_shared_and_its_admin_is_seen_opening_it() {
    let acme = acme().await;
    let plan = acme.anas("plan").await;
    acme.write(&acme.ana, &plan, "a.md", "plan").await;
    assert!(acme.hidden(&acme.ben, &plan).await);
    assert_eq!(acme.all.admin_opens(&acme.ana, &plan).await.unwrap(), []);

    assert_eq!(acme.text(&acme.dana, &plan, "a.md").await.unwrap(), "plan");
    let opens = acme.all.admin_opens(&acme.ana, &plan).await.unwrap();
    assert_eq!(opens.len(), 1);
    assert_eq!(opens[0].person, id(&acme.dana));

    let own = agent(
        &acme.all,
        &acme.dana,
        id(&acme.dana),
        Can::Manage,
        Reach::Everything,
    )
    .await;
    assert!(
        acme.hidden(&own, &plan).await,
        "an admin's agent is no admin"
    );
    let team = acme
        .all
        .list_team(&acme.dana, &acme.team)
        .await
        .unwrap()
        .len();
    assert_eq!(team, 1);
    let by_ana = acme.all.list_team(&acme.ana, &acme.team).await;
    assert!(gone(&by_ana, &acme.team));

    let share = acme
        .all
        .share(&acme.ana, &plan, "", &acme.team, Can::Read, None);
    share.await.unwrap();
    assert_eq!(acme.text(&acme.ben, &plan, "a.md").await.unwrap(), "plan");
    let edit = acme
        .all
        .change(&acme.ben, &plan, MAIN, vec![write("b", "x")], none())
        .await;
    assert!(matches!(
        edit,
        Err(Error::Denied {
            has: Can::Read,
            needs: Can::Edit
        })
    ));
}

#[tokio::test]
async fn a_view_of_a_folder_opens_only_that_folder() {
    let acme = acme().await;
    let plan = acme.anas("plan").await;
    acme.write(&acme.ana, &plan, "open/a.md", "a").await;
    acme.write(&acme.ana, &plan, "opened/b.md", "b").await;
    acme.write(&acme.ana, &plan, "c.md", "c").await;
    let share = acme
        .all
        .share(&acme.ana, &plan, "open", id(&acme.ben), Can::Edit, None);
    share.await.unwrap();

    let ben = &acme.ben;
    assert_eq!(acme.text(ben, &plan, "open/a.md").await.unwrap(), "a");
    assert_eq!(acme.text(ben, &plan, "./open//a.md").await.unwrap(), "a");
    for path in ["opened/b.md", "c.md", ""] {
        assert!(gone(&acme.text(ben, &plan, path).await, &plan), "{path}");
    }
    let up = acme.text(ben, &plan, "open/../c.md").await;
    assert!(matches!(up, Err(Error::Files(_))));
    assert!(gone(
        &acme.all.diff(ben, &plan, MAIN, MAIN, "").await,
        &plan
    ));
    assert!(gone(
        &acme.all.history(ben, &plan, MAIN, "", 9).await,
        &plan
    ));
    let seen = acme.all.history(ben, &plan, MAIN, "open", 9).await.unwrap();
    let seen: Vec<&str> = seen.iter().map(|made| made.what.as_str()).collect();
    assert_eq!(seen, ["write open/a.md"]);

    let main = acme.all.snapshot(&acme.ana, &plan, MAIN).await.unwrap().id;
    for change in [
        copy("c.md", None, "open/c.md"),
        copy("c.md", Some((ben, &plan, &main)), "open/c.md"),
        copy("open/a.md", None, "d.md"),
    ] {
        let both = vec![write("open/a.md", "b"), change];
        let made = acme.all.change(ben, &plan, &main, both, none()).await;
        assert!(gone(&made, &plan), "one it can't make, so none");
    }
    let made = acme
        .all
        .change(ben, &plan, &main, vec![write("open/a.md", "b")], none())
        .await
        .unwrap();
    let merged = acme.all.merge(ben, &plan, &made.snapshot, MAIN, none());
    assert!(
        gone(&merged.await, &plan),
        "a branch is of the whole volume"
    );
    assert!(gone(
        &acme.text_at(ben, &plan, &made.snapshot, "c.md").await,
        &plan
    ));
}

#[tokio::test]
async fn cancelling_a_view_cancels_those_made_from_it_at_once() {
    let acme = acme().await;
    let notes = acme
        .all
        .create(&acme.ana, "notes", None, none())
        .await
        .unwrap()
        .id;
    let (ana, ben, dana) = (&acme.ana, &acme.ben, &acme.dana);
    let bens = acme
        .all
        .share(ana, &notes, "", id(ben), Can::Manage, None)
        .await;
    let bens = bens.unwrap();
    let danas = acme.all.share(ben, &notes, "", id(dana), Can::Read, None);
    danas.await.unwrap();
    assert_eq!(acme.all.list(dana, none()).await.unwrap().len(), 1);

    let not_hers = acme.all.cancel(dana, &bens).await;
    assert!(matches!(not_hers, Err(Error::Denied { .. })));
    acme.all.cancel(ana, &bens).await.unwrap();
    assert!(acme.hidden(ben, &notes).await);
    assert!(acme.hidden(dana, &notes).await);

    let views = acme.all.views(ana, &notes).await.unwrap();
    let own = acme.all.cancel(ana, &views[0].id).await;
    assert!(matches!(own, Err(Error::Refused(_))));
}

#[tokio::test]
async fn a_view_is_no_stronger_and_lasts_no_longer_than_what_it_is_made_from() {
    let acme = acme().await;
    let notes = acme
        .all
        .create(&acme.ana, "notes", None, none())
        .await
        .unwrap()
        .id;
    let (ana, ben, dana) = (&acme.ana, &acme.ben, &acme.dana);
    let edit = acme.all.share(ana, &notes, "", id(ben), Can::Edit, None);
    edit.await.unwrap();
    let on = acme
        .all
        .share(ben, &notes, "", id(dana), Can::Read, None)
        .await;
    assert!(
        matches!(on, Err(Error::Denied { .. })),
        "only who manages it shares"
    );

    let soon = Some(u64::MAX / 4);
    let manage = acme.all.share(ana, &notes, "", id(ben), Can::Manage, soon);
    manage.await.unwrap();
    acme.all
        .share(ben, &notes, "", id(dana), Can::Read, None)
        .await
        .unwrap();
    let views = acme.all.views(ana, &notes).await.unwrap();
    assert_eq!(views.last().unwrap().expires, soon);

    let over = acme.all.create(ana, "over", None, none()).await.unwrap().id;
    let past = acme.all.share(ana, &over, "", id(ben), Can::Edit, PAST);
    past.await.unwrap();
    assert!(acme.hidden(ben, &over).await);
}

#[tokio::test]
async fn an_agent_can_not_share_cancel_or_see_who_else_can_open_it_unless_it_manages() {
    let acme = acme().await;
    let notes = acme
        .all
        .create(&acme.ana, "notes", None, none())
        .await
        .unwrap()
        .id;
    let ana = id(&acme.ana);
    let claude = agent(&acme.all, &acme.ana, ana, Can::Manage, Reach::Everything).await;
    acme.write(&claude, &notes, "a.md", "x").await;

    let share = acme
        .all
        .share(&claude, &notes, "", id(&acme.ben), Can::Read, None);
    assert!(matches!(share.await, Err(Error::NotAPerson)));
    let view = acme.all.views(&claude, &notes).await.unwrap()[0].id.clone();
    let cancel = acme.all.cancel(&claude, &view).await;
    assert!(matches!(cancel, Err(Error::NotAPerson)));
    let team = acme.all.add_team(&claude, "Mine").await;
    assert!(matches!(team, Err(Error::NotAPerson)));
    let (chat, chats) = acme.chat().await;
    let views = acme.all.views(&chat, &chats).await;
    assert!(matches!(views, Err(Error::Denied { .. })));
}

#[tokio::test]
async fn a_chat_reaches_its_own_volume_and_no_other_chats() {
    let acme = acme().await;
    let (one, first) = acme.chat().await;
    let (two, second) = acme.chat().await;
    acme.write(&one, &first, "a.md", "one").await;

    assert!(
        acme.hidden(&two, &first).await,
        "the same channel, another chat"
    );
    assert_eq!(acme.text(&one, &first, "a.md").await.unwrap(), "one");
    assert_eq!(acme.text(&acme.ana, &first, "a.md").await.unwrap(), "one");
    let owner = acme.all.list(&one, none()).await.unwrap()[0].owner.clone();
    assert_eq!(owner, acme.team);

    let only = Reach::Only(vec![second.clone()]);
    let wider = connect(&acme.channel, Can::Edit, only);
    assert!(gone(&acme.all.connect(&one, wider).await, &second));
    let wider = connect(&acme.channel, Can::Edit, Reach::Everything);
    let wider = acme.all.connect(&one, wider).await;
    assert!(matches!(wider, Err(Error::Refused(_))));
    let as_bot = connect(&acme.bot, Can::Edit, Reach::Only(Vec::new()));
    assert!(gone(&acme.all.connect(&one, as_bot).await, &acme.bot));

    let resumed = Reach::Only(vec![first.clone()]);
    let resumed = agent(
        &acme.all,
        &acme.bot_agent,
        &acme.channel,
        Can::Edit,
        resumed,
    )
    .await;
    assert_eq!(acme.text(&resumed, &first, "a.md").await.unwrap(), "one");
}

#[tokio::test]
async fn who_leaves_the_channel_loses_it_in_every_agent() {
    let acme = acme().await;
    let (chat, chats) = acme.chat().await;
    acme.write(&chat, &chats, "a.md", "x").await;
    let ben = id(&acme.ben);
    let bens = agent(&acme.all, &acme.ben, ben, Can::Edit, Reach::Everything).await;
    assert_eq!(acme.text(&bens, &chats, "a.md").await.unwrap(), "x");

    let set = acme
        .all
        .set_group(&acme.bot_agent, "C1", "#support", &["slack:U1"]);
    assert_eq!(set.await.unwrap(), acme.channel, "it is the same group");

    assert!(acme.hidden(&acme.ben, &chats).await);
    assert!(acme.hidden(&bens, &chats).await);
    assert_eq!(acme.text(&acme.ana, &chats, "a.md").await.unwrap(), "x");

    let (all, bot) = (&acme.all, &acme.bot);
    let weak = agent(all, &acme.bot_agent, bot, Can::Edit, Reach::Everything).await;
    let back = all.set_group(&weak, "C1", "#support", &["slack:U2"]).await;
    assert!(matches!(back, Err(Error::Denied { .. })));
}

#[tokio::test]
async fn a_teams_files_and_shares_outlast_who_made_them() {
    let acme = acme().await;
    let plan = acme.anas("plan").await;
    acme.write(&acme.ana, &plan, "a.md", "plan").await;
    let own = acme
        .all
        .create(&acme.ana, "own", None, none())
        .await
        .unwrap()
        .id;
    let share = acme
        .all
        .share(&acme.ana, &plan, "", id(&acme.ben), Can::Edit, None);
    share.await.unwrap();

    let ana = id(&acme.ana);
    let leave = acme.all.set_member(&acme.dana, &acme.team, ana, None);
    leave.await.unwrap();

    assert!(acme.hidden(&acme.ana, &plan).await);
    assert_eq!(acme.text(&acme.ben, &plan, "a.md").await.unwrap(), "plan");
    let kept = acme.all.list(&acme.ana, none()).await.unwrap();
    let kept: Vec<&str> = kept.iter().map(|found| found.id.as_str()).collect();
    assert_eq!(kept, [own], "nor the channel's, now she is not in the team");
}

#[tokio::test]
async fn a_guest_in_a_channel_opens_its_files_themselves_only_if_an_admin_allows() {
    let acme = acme().await;
    let guest = person(&acme.all, "Gus").await;
    acme.all.link(id(&guest), "slack:U9").await.unwrap();
    let members = ["slack:U1", "slack:U9"];
    let set = acme
        .all
        .set_group(&acme.bot_agent, "C1", "#support", &members);
    set.await.unwrap();
    let (chat, chats) = acme.chat().await;
    acme.write(&chat, &chats, "a.md", "x").await;

    assert!(acme.hidden(&guest, &chats).await);
    let by_ana = acme.all.allow_guests(&acme.ana, &acme.channel, true).await;
    assert!(gone(&by_ana, &acme.channel));
    let allow = acme.all.allow_guests(&acme.dana, &acme.channel, true);
    allow.await.unwrap();
    assert_eq!(acme.text(&guest, &chats, "a.md").await.unwrap(), "x");

    let plan = acme.anas("plan").await;
    let share = acme
        .all
        .share(&acme.ana, &plan, "", id(&guest), Can::Read, None);
    assert!(matches!(share.await, Err(Error::Refused(_))));
    let share = acme
        .all
        .share(&acme.dana, &plan, "", id(&guest), Can::Read, None);
    share.await.unwrap();
    assert_eq!(acme.all.list(&guest, none()).await.unwrap().len(), 2);
}

#[tokio::test]
async fn a_connection_is_never_more_than_its_holder_and_ends_with_what_made_it() {
    let acme = acme().await;
    let notes = acme
        .all
        .create(&acme.ana, "notes", None, none())
        .await
        .unwrap()
        .id;
    let ana = id(&acme.ana);
    let reads = agent(&acme.all, &acme.ana, ana, Can::Read, Reach::Everything).await;
    let change = acme
        .all
        .change(&reads, &notes, MAIN, vec![write("a", "x")], none())
        .await;
    assert!(matches!(change, Err(Error::Denied { .. })));
    let create = acme.all.create(&reads, "more", None, none()).await;
    assert!(matches!(create, Err(Error::Denied { .. })));
    let more = connect(ana, Can::Edit, Reach::Everything);
    let more = acme.all.connect(&reads, more).await;
    assert!(matches!(more, Err(Error::Denied { .. })));
    let as_ana = connect(ana, Can::Read, Reach::Everything);
    assert!(gone(&acme.all.connect(&acme.ben, as_ana).await, ana));
    let as_bot = connect(&acme.bot, Can::Read, Reach::Everything);
    assert!(gone(&acme.all.connect(&acme.ana, as_bot).await, &acme.bot));

    let own = Reach::Only(Vec::new());
    let limited = agent(&acme.all, &acme.ana, ana, Can::Edit, own.clone()).await;
    assert!(acme.hidden(&limited, &notes).await);
    let inner = agent(&acme.all, &limited, ana, Can::Edit, own).await;
    let made = acme
        .all
        .create(&inner, "made", None, none())
        .await
        .unwrap()
        .id;
    acme.write(&inner, &made, "a", "x").await;
    assert_eq!(acme.text(&limited, &made, "a").await.unwrap(), "x");

    let not_bens = acme.all.disconnect(&acme.ben, id(&limited)).await;
    assert!(gone(&not_bens, id(&limited)));
    acme.all.disconnect(&acme.ana, id(&limited)).await.unwrap();
    for ended in [&limited, &inner, &Caller::Person("person_0".into())] {
        assert!(matches!(
            acme.all.list(ended, none()).await,
            Err(Error::SignedOut)
        ));
    }
    let mut over = connect(ana, Can::Read, Reach::Everything);
    over.expires = PAST;
    let over = acme.all.connect(&acme.ana, over).await.unwrap();
    let over = acme.all.agent(&over.secret).await;
    assert!(matches!(over, Err(Error::SignedOut)));
    assert!(matches!(
        acme.all.agent("guess").await,
        Err(Error::SignedOut)
    ));
}

#[tokio::test]
async fn only_admins_run_a_team_and_it_keeps_one() {
    let acme = acme().await;
    let (team, dana, ben) = (&acme.team, id(&acme.dana), id(&acme.ben));
    let up = acme.all.set_member(&acme.ben, team, ben, Some(true)).await;
    assert!(gone(&up, team));
    let bot = acme.all.add_bot(&acme.ben, "own", team).await;
    assert!(gone(&bot, team));
    let last = acme.all.set_member(&acme.dana, team, dana, None).await;
    assert!(matches!(last, Err(Error::Refused(_))));
    assert_eq!(acme.all.list_team(&acme.dana, team).await.unwrap().len(), 0);
    let bot = acme
        .all
        .set_member(&acme.dana, team, &acme.bot, Some(true))
        .await;
    assert!(matches!(bot, Err(Error::Refused(_))));
    let leave = acme.all.set_member(&acme.ben, team, ben, None);
    leave.await.unwrap();
    let group = acme.all.set_group(&acme.ana, "C2", "#x", &[]).await;
    assert!(matches!(group, Err(Error::Refused(_))));
}
