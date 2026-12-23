mod support;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::json;
use substructure::{Action, BRANCH, CallId, Close, Command, Event, NewCall, Outcome};
use substructure_agent::{
    Actions, Agent, INTERRUPT, MCP, McpServer, Message, Role, Turn, Worker, command,
};
use substructure_host::{Executor, Run};
use support::host::*;
use support::provider::serve;
use support::{LEAD, manifest, mcp};
use tempfile::tempdir;

/// The default worker, but each MCP call it makes for the model is first an
/// interrupt that asks about it, and is made once that closes `ok`.
struct Asks(Worker, Mutex<HashMap<CallId, NewCall>>);

#[async_trait]
impl Executor for Asks {
    async fn run(&self, run: Run) -> Command {
        command(&run, self.decide(&run).await)
    }
}

impl Asks {
    async fn decide(&self, run: &Run) -> Result<Actions, String> {
        let turn = Turn::read(run).await?;
        let mut actions = self.0.decide(run).await?;
        let mut held = self.1.lock().unwrap();
        for action in &mut actions.list {
            if let Action::Call(call) = action
                && call.kind == MCP
                && call.body.get("tool_call_id").is_some()
            {
                let asked = CallId(format!("ask-{}", call.id.0));
                held.insert(asked.clone(), call.clone());
                call.id = asked;
                call.kind = INTERRUPT.into();
            }
        }
        for closed in &turn.closed {
            if closed.call.kind == INTERRUPT && closed.outcome == Outcome::Ok {
                let call = held.remove(&closed.call.id).ok_or("no call is held")?;
                actions.list.push(Action::Call(call));
            }
        }
        Ok(actions)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_that_closes_ok_answers_nothing_and_one_that_fails_refuses_the_call() {
    let reads = |index, id, path| tool_use(index, id, "read", json!({ "path": path }));
    let provider = serve(vec![
        asks(&[reads(0, "t1", "a"), reads(1, "t2", "b")]),
        answer("Read a."),
    ])
    .await;
    let dir = tempdir().unwrap();
    let agent = Agent {
        mcp: Some(vec!["disk".into()]),
        ..support::agent(LEAD)
    };
    let files = vec![("disk", McpServer::new(&mcp::serve().await))];
    let catalog = Arc::new(manifest(&provider.url, vec![("default", agent)], files));
    let worker = |toolbox| Arc::new(Asks(Worker(toolbox), Mutex::default())) as Arc<dyn Executor>;
    let host = host_with(dir.path(), catalog, worker, vec![]);
    let mut updates = turn_in(&host, SESSION, "default", json!("Read a and b.")).await;

    for (path, outcome) in [("a", Outcome::Ok), ("b", Outcome::Error)] {
        let asked: CallId = until(&mut updates, |event| match event {
            Event::CallOpened { call, body, .. } if call.kind == INTERRUPT => {
                assert_eq!(body["arguments"]["path"], path);
                Some(call.id)
            }
            _ => None,
        })
        .await;
        let answer = Close {
            body: Some(json!({"message": "No."})),
            ..Close::new(asked, outcome)
        };
        host.apply(SESSION, &"main".into(), Command::Act(Action::Close(answer)))
            .await
            .unwrap();
    }

    assert_eq!(closed(&mut updates, BRANCH).await.0, Outcome::Ok);
    assert_eq!(provider.sent().len(), 2);
    let path = path(&host, SESSION).await;
    let roles: Vec<Role> = path.iter().map(|message| message.role).collect();
    use Role::*;
    assert_eq!(roles, [User, Assistant, Tool, Tool, Assistant]);
    assert_eq!(path[2], Message::failed("t2", "No."));
    assert_eq!(path[3].tool_call_id.as_deref(), Some("t1"));
    assert_eq!(
        path[3].content[0],
        Message::user("contents of a").content[0]
    );
}
