use super::*;
use crate::decision::{BranchConfig, BranchFrom, BranchStart};
use crate::protocol::{BranchMode, DecisionAction, ErrorCode, ToolCall, ToolCallFunction, Usage};

fn configured() -> Session {
    create_session_with_config("sess-b", "tenant-a", "user-1", Some(agent_config("m1")))
}

fn user_turn(agg: &mut Session, id: &str, text: &str, turn: &str) -> Vec<EventPayload> {
    dispatch(
        agg,
        CommandPayload::SubmitClientPayload {
            payload: ClientPayload::Message(ClientMessage {
                message: node_msg(id, Role::User, text),
                stream: false,
            }),
            turn: TurnTarget::Open(turn.to_string()),
            queue: QueueMode::Refuse,
            metadata: Default::default(),
        },
        &system(),
    )
}

fn tree_call(id: &str) -> Action {
    Action::CallLlm {
        id: id.to_string(),
        llm: "claude".to_string(),
        request: request_with(vec![]),
        stream: false,
        retry: RetryPolicy::no_retry(),
        handler: LlmHandler::Server,
        format: None,
        branch: None,
    }
}

fn start(id: &str, from: BranchFrom, mode: BranchMode) -> BranchStart {
    BranchStart {
        id: id.to_string(),
        from,
        agent: BranchConfig::Inherit,
        name: Some(id.to_string()),
        mode,
    }
}

fn branch_call(id: &str, start: BranchStart, messages: Vec<DraftMessage>) -> Action {
    Action::CallLlm {
        id: id.to_string(),
        llm: "claude".to_string(),
        request: request_with(messages),
        stream: false,
        retry: RetryPolicy::no_retry(),
        handler: LlmHandler::Server,
        format: None,
        branch: Some(start),
    }
}

fn reply(agg: &mut Session, id: &str, response: LlmResponse) -> Vec<EventPayload> {
    let attempt = agg
        .view
        .tracking(WorkKind::LlmCall, id)
        .map(|t| t.retry.attempts);
    dispatch(
        agg,
        CommandPayload::settle(
            WorkKind::LlmCall,
            id.to_string(),
            attempt,
            Outcome::Llm(Box::new(response)),
        ),
        &system(),
    )
}

fn said(text: &str, input_tokens: u64) -> LlmResponse {
    LlmResponse {
        usage: Some(Usage::new(input_tokens, 0, 0, 5)),
        cost: Some(rust_decimal::Decimal::new(1, 2)),
        ..llm_response(text)
    }
}

fn calling(tool: &str, call_id: &str) -> LlmResponse {
    LlmResponse {
        content: None,
        tool_calls: vec![ToolCall {
            id: call_id.to_string(),
            call_type: "function".to_string(),
            function: ToolCallFunction {
                name: tool.to_string(),
                arguments: "{}".to_string(),
            },
        }],
        finish_reason: Some("tool_calls".to_string()),
        ..llm_response("")
    }
}

fn echo(agg: &mut Session) -> Vec<EventPayload> {
    let (id, _) = live_decision(agg);
    let proposed = proposed_for(agg, &id);
    let actions = proposed.actions.into_iter().filter_map(lower).collect();
    submit_decision(agg, id, proposed.messages, actions)
}

fn lower(action: DecisionAction) -> Option<Action> {
    Some(match action {
        DecisionAction::CallLlm {
            id,
            messages,
            tools,
            model,
            ..
        } => Action::CallLlm {
            id: id.unwrap_or_else(|| uuid::Uuid::now_v7().to_string()),
            llm: "claude".to_string(),
            request: LlmRequest {
                tools,
                model: model.unwrap_or_else(|| "test-model".to_string()),
                ..request_with(messages.clone().unwrap_or_default())
            },
            stream: false,
            retry: RetryPolicy::no_retry(),
            handler: LlmHandler::Server,
            format: None,
            branch: None,
        },
        DecisionAction::CallTool {
            id,
            name,
            arguments,
            ..
        } => Action::CallTool {
            id: id.unwrap_or_default(),
            name,
            arguments: match arguments {
                serde_json::Value::String(s) => s,
                other => other.to_string(),
            },
            retry: None,
        },
        DecisionAction::ToolError { id, error, .. } => Action::ToolError {
            id: id.unwrap_or_default(),
            attempt: None,
            error: ErrorInfo::handler(error),
            retryable: false,
        },
        DecisionAction::ToolResult {
            id: Some(id),
            attempt,
            result: Some(result),
            ..
        } => Action::ToolResult {
            id,
            attempt,
            result: serde_json::from_value(result).expect("a stored result"),
        },
        DecisionAction::Done { data } => Action::Done { data },
        DecisionAction::Fail { error } => Action::Fail { error },
        DecisionAction::SpawnSubagent {
            session_id,
            agent_id,
            tool_call_id,
            message,
            mode,
            ..
        } => Action::SpawnSubagent {
            config: (agent_id == "poet").then(|| {
                Box::new(AgentConfig {
                    system: Some("You write poems.".to_string()),
                    ..agent_config("m-poet")
                })
            }),
            session_id,
            agent_id,
            tool_call_id,
            message,
            retry: RetryPolicy::no_retry(),
            mode,
        },
        other => panic!("not lowered here: {other:?}"),
    })
}

fn text_of(message: &Message) -> String {
    message
        .content
        .as_ref()
        .map(Content::text_owned)
        .unwrap_or_default()
}

fn prompt_texts(agg: &Session, call: &str) -> Vec<String> {
    agg.view
        .prompt(call)
        .expect("the call builds a prompt")
        .iter()
        .map(text_of)
        .collect()
}

fn branch_closed(events: &[EventPayload], id: &str) -> Option<RunEnd> {
    events.iter().find_map(|e| match e {
        EventPayload::BranchFinished(c) if c.id == id => Some(c.outcome),
        _ => None,
    })
}

fn branch_finished(events: &[EventPayload]) -> Option<(Trigger, Option<String>)> {
    events.iter().find_map(|e| match e {
        EventPayload::DecisionQueued(q) if matches!(q.trigger, Trigger::BranchFinished { .. }) => {
            Some((q.trigger.clone(), q.branch.clone()))
        }
        _ => None,
    })
}

fn turn_with_side_call(mode: BranchMode) -> Session {
    let mut agg = configured();
    user_turn(&mut agg, "u1", "what is the weather in Paris?", "turn-1");
    let (d, _) = live_decision(&agg);
    submit_decision(
        &mut agg,
        d,
        vec![node_msg("u1", Role::User, "what is the weather in Paris?")],
        vec![
            tree_call("c1"),
            branch_call(
                "t1",
                start("title", BranchFrom::Head, mode),
                vec![node_msg("", Role::User, "Write a short title.")],
            ),
        ],
    );
    agg
}

#[test]
fn a_fork_reads_the_conversation_and_then_its_own_messages() {
    let agg = turn_with_side_call(BranchMode::Detached);
    let branch = agg
        .view
        .open_run(&BranchId::from("title"))
        .expect("the branch started");
    assert_eq!(
        agg.view.tree.message_at(branch.from.as_deref()).as_deref(),
        Some("u1")
    );
    assert_eq!(
        agg.view
            .on(&BranchId::MAIN)
            .message_tree()
            .head_id
            .as_deref(),
        Some("u1"),
        "the head stays"
    );
    let own = agg
        .view
        .tree
        .message_at(agg.view.leaf(&BranchId::from("title")))
        .expect("its message is its own node");
    assert_eq!(agg.view.node_branch(&own).name(), Some("title"));

    let call = agg.view.effect(WorkKind::LlmCall, "t1").unwrap();
    assert_eq!(call.branch.name(), Some("title"));
    assert_eq!(call.asked_at.as_deref(), Some(own.as_str()));

    let chat = prompt_texts(&agg, "c1");
    let side = prompt_texts(&agg, "t1");
    assert_eq!(
        side[..chat.len()],
        chat[..],
        "the fork keeps the cached prefix"
    );
    assert_eq!(
        side.last().map(String::as_str),
        Some("Write a short title.")
    );
}

#[test]
fn a_detached_branch_reports_back_without_a_turn() {
    let mut agg = turn_with_side_call(BranchMode::Detached);
    reply(&mut agg, "c1", said("Sunny.", 100));
    let events = echo(&mut agg);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, EventPayload::DecisionQueued(q) if matches!(q.trigger, Trigger::TurnFinished { .. }))),
        "the detached branch does not hold the turn: {events:?}"
    );
    echo(&mut agg);
    assert!(agg.view.open_turn().is_none(), "the turn ended");
    assert!(
        agg.view.open_run(&BranchId::from("title")).is_some(),
        "and the branch lives on"
    );

    reply(&mut agg, "t1", said("Paris weather", 120));
    let (d, _) = live_decision(&agg);
    assert_eq!(agg.view.decision_branch(&d).name(), Some("title"));
    let proposed = proposed_for(&agg, &d);
    assert!(matches!(
        proposed.actions.as_slice(),
        [DecisionAction::Done { data }] if data == &serde_json::json!("Paris weather")
    ));
    let events = echo(&mut agg);
    assert_eq!(branch_closed(&events, "title"), Some(RunEnd::Done));
    let (finished, on) = branch_finished(&events).expect("its parent hears");
    assert_eq!(on, None, "the conversation started it");
    assert!(matches!(
        finished,
        Trigger::BranchFinished { ok: true, ref data, .. } if data == &serde_json::json!("Paris weather")
    ));
    assert_eq!(
        head_message(&agg).as_deref(),
        Some("c1"),
        "the reply never reached the chat"
    );

    let (d, _) = live_decision(&agg);
    assert!(agg.view.worker_decision(&d).unwrap().turn.is_none());
    assert!(proposed_for(&agg, &d).actions.is_empty());
}

#[test]
fn a_blocking_branch_holds_the_turn_until_it_reports() {
    let mut agg = turn_with_side_call(BranchMode::Blocking);
    reply(&mut agg, "c1", said("Sunny.", 100));
    let (d, _) = live_decision(&agg);
    assert!(
        proposed_for(&agg, &d).actions.is_empty(),
        "the reply waits for the branch"
    );
    echo(&mut agg);
    assert!(agg.view.active_turn_id().is_some());

    reply(&mut agg, "t1", said("Paris weather", 120));
    echo(&mut agg);
    let (d, trigger) = live_decision(&agg);
    assert!(matches!(trigger, Trigger::BranchFinished { .. }));
    assert_eq!(
        agg.view
            .worker_decision(&d)
            .unwrap()
            .turn
            .as_ref()
            .map(|t| t.id.as_str()),
        Some("turn-1")
    );
    assert!(matches!(
        proposed_for(&agg, &d).actions.as_slice(),
        [DecisionAction::Done { data }] if data == &serde_json::json!("Sunny.")
    ));
    let events = echo(&mut agg);
    assert!(events
        .iter()
        .any(|e| matches!(e, EventPayload::DecisionQueued(q) if matches!(q.trigger, Trigger::TurnFinished { .. }))));
}

#[test]
fn a_turn_that_ends_takes_its_blocking_branches_with_it() {
    let mut agg = turn_with_side_call(BranchMode::Blocking);
    reply(&mut agg, "c1", said("Sunny.", 100));
    let (d, _) = live_decision(&agg);
    let view = delivered_transcript(&agg);
    let events = submit_decision(
        &mut agg,
        d,
        view,
        vec![Action::Done {
            data: serde_json::Value::Null,
        }],
    );
    assert_eq!(branch_closed(&events, "title"), Some(RunEnd::Voided));
    assert!(branch_finished(&events).is_none(), "nobody waits for it");
    assert_eq!(
        agg.view.ended(WorkKind::LlmCall, "t1"),
        Some(crate::tree::Outcome::Left)
    );
}

#[test]
fn a_detached_branch_outlives_a_cancel() {
    let mut agg = turn_with_side_call(BranchMode::Detached);
    dispatch(
        &mut agg,
        CommandPayload::CancelSession { drop_queued: false },
        &frontend(),
    );
    assert!(agg.view.open_turn().is_none());
    assert!(agg.view.open_run(&BranchId::from("title")).is_some());
    assert!(agg
        .view
        .tracking(WorkKind::LlmCall, "t1")
        .unwrap()
        .is_unsettled());
    assert_eq!(
        agg.view.ended(WorkKind::LlmCall, "c1"),
        Some(crate::tree::Outcome::Cancelled)
    );
}

#[test]
fn a_branch_runs_its_tools_on_itself() {
    let mut agg = turn_with_side_call(BranchMode::Detached);
    reply(&mut agg, "c1", said("Sunny.", 100));
    echo(&mut agg);
    echo(&mut agg);

    reply(&mut agg, "t1", calling("lookup", "tc-b"));
    echo(&mut agg);
    let tool = agg.view.effect(WorkKind::ToolCall, "tc-b").unwrap();
    assert_eq!(tool.branch.name(), Some("title"));
    while live_decision_kind(&agg).is_some_and(|t| matches!(t, Trigger::ToolExecute { .. })) {
        let (d, _) = live_decision(&agg);
        submit_decision(&mut agg, d, vec![], vec![tool_result_action("tc-b")]);
    }
    let (d, trigger) = live_decision(&agg);
    assert!(matches!(trigger, Trigger::ToolFinished { .. }));
    assert_eq!(agg.view.decision_branch(&d).name(), Some("title"));
    echo(&mut agg);

    let next = agg
        .view
        .effects_of(WorkKind::LlmCall)
        .find(|e| e.id != "c1" && e.id != "t1")
        .expect("the branch calls the model again");
    assert_eq!(next.branch.name(), Some("title"));
    let leaf = agg.view.leaf(&BranchId::from("title")).unwrap().to_string();
    assert_eq!(
        next.asked_at,
        agg.view.tree.message_at(Some(&leaf)),
        "it reads the branch, tool result included"
    );
    assert_eq!(head_message(&agg).as_deref(), Some("c1"));
}

fn live_decision_kind(agg: &Session) -> Option<Trigger> {
    agg.view
        .effects_of(WorkKind::Decision)
        .filter(|d| d.tracking.status() == EffectStatus::Pending)
        .find_map(|e| e.decision().map(|d| d.trigger.clone()))
}

#[test]
fn a_side_call_neither_counts_as_the_conversations_read_nor_its_turn() {
    let mut agg = turn_with_side_call(BranchMode::Detached);
    reply(&mut agg, "c1", said("Sunny.", 9_000));
    reply(&mut agg, "t1", said("Paris weather", 50));
    let read = agg
        .view
        .on(&BranchId::MAIN)
        .last_read()
        .expect("the conversation's read");
    assert_eq!((read.call_id.as_str(), read.tokens), ("c1", 9_000));
    assert_eq!(
        agg.view.turn.as_ref().unwrap().calls.llm.count,
        1,
        "the detached call is not the turn's"
    );
    assert_eq!(
        agg.view.turn.as_ref().unwrap().cost,
        rust_decimal::Decimal::new(1, 2)
    );
    assert_eq!(
        agg.view.cost,
        rust_decimal::Decimal::new(2, 2),
        "the session pays for both"
    );
}

#[test]
fn a_root_branch_with_no_config_sends_its_messages_as_written() {
    let mut agg = configured();
    user_turn(&mut agg, "u1", "hi", "turn-1");
    let (d, _) = live_decision(&agg);
    submit_decision(
        &mut agg,
        d,
        vec![node_msg("u1", Role::User, "hi")],
        vec![branch_call(
            "j1",
            start("judge", BranchFrom::Root, BranchMode::Blocking),
            vec![
                node_msg("", Role::System, "You judge."),
                node_msg("", Role::User, "Is 2+2=4?"),
            ],
        )],
    );
    assert_eq!(prompt_texts(&agg, "j1"), vec!["You judge.", "Is 2+2=4?"]);
    assert_eq!(
        agg.view.on(&BranchId::from(Some("judge"))).config(),
        None,
        "a root runs with no config"
    );
}

#[test]
fn a_fork_reads_the_config_as_it_was_when_it_started() {
    let mut agg = turn_with_side_call(BranchMode::Detached);
    let (d, _) = {
        reply(&mut agg, "c1", said("Sunny.", 100));
        live_decision(&agg)
    };
    let transcript = delivered_transcript(&agg)
        .into_iter()
        .chain([node_msg("c1", Role::Assistant, "Sunny.")])
        .collect();
    dispatch(
        &mut agg,
        CommandPayload::SubmitWorkerDecision {
            decision_id: d,
            transcript,
            actions: vec![],
            state: None,
            agent: Some(agent_config("m2")),
        },
        &machine(),
    );
    assert_eq!(
        agg.view.on(&BranchId::MAIN).config().map(|c| c.model),
        Some("m2".to_string())
    );
    assert_eq!(
        agg.view
            .on(&BranchId::from(Some("title")))
            .config()
            .map(|c| c.model),
        Some("m1".to_string()),
        "a later write on the conversation does not reach the branch"
    );
}

#[test]
fn the_conversation_cannot_land_on_an_open_branch() {
    let mut agg = turn_with_side_call(BranchMode::Detached);
    let own = agg.view.leaf(&BranchId::from("title")).unwrap().to_string();
    reply(&mut agg, "c1", said("Sunny.", 100));
    let (d, _) = live_decision(&agg);
    let landing: Vec<DraftMessage> = agg
        .view
        .on(&BranchId::MAIN)
        .message_tree()
        .path_to(&own)
        .into_iter()
        .map(DraftMessage::from)
        .collect();
    submit_decision(&mut agg, d, landing, vec![]);
    assert_ne!(agg.view.leaf(&BranchId::MAIN), Some(own.as_str()));
}

#[test]
fn a_branch_with_work_out_cannot_be_promoted() {
    let mut agg = turn_with_side_call(BranchMode::Blocking);
    reply(&mut agg, "c1", said("Draft A", 100));
    let (d, _) = live_decision(&agg);
    submit_decision(
        &mut agg,
        d,
        vec![],
        vec![Action::PromoteBranch {
            id: "title".to_string(),
        }],
    );
    assert_eq!(
        agg.view
            .on(&BranchId::MAIN)
            .message_tree()
            .head_id
            .as_deref(),
        Some("u1")
    );
    assert!(agg.view.open_run(&BranchId::from("title")).is_some());
}

#[test]
fn an_open_branch_stays_loaded_when_the_conversation_moves_on() {
    let mut agg = turn_with_side_call(BranchMode::Detached);
    reply(&mut agg, "c1", said("Sunny.", 100));
    echo(&mut agg);
    echo(&mut agg);
    let own = agg.view.leaf(&BranchId::from("title")).unwrap().to_string();
    assert!(agg.view.has_node(&own));
}

#[test]
fn a_branch_decision_that_leaves_nothing_open_ends_the_branch() {
    let mut agg = turn_with_side_call(BranchMode::Detached);
    reply(&mut agg, "t1", said("Paris weather", 100));
    let (d, _) = live_decision(&agg);
    let proposed = proposed_for(&agg, &d);
    let events = submit_decision(&mut agg, d, proposed.messages, vec![]);
    assert_eq!(branch_closed(&events, "title"), Some(RunEnd::Done));
}

fn explicit(id: &str, messages: Vec<DraftMessage>) -> Action {
    Action::CallLlm {
        id: id.to_string(),
        llm: "claude".to_string(),
        request: request_with(messages),
        stream: false,
        retry: RetryPolicy::no_retry(),
        handler: LlmHandler::Server,
        format: None,
        branch: None,
    }
}

#[test]
fn an_explicit_call_runs_on_its_own_branch_as_written() {
    let mut agg = configured();
    user_turn(&mut agg, "u1", "what time is it?", "turn-1");
    let (d, _) = live_decision(&agg);
    submit_decision(
        &mut agg,
        d,
        vec![node_msg("u1", Role::User, "what time is it?")],
        vec![explicit(
            "x1",
            vec![
                node_msg("", Role::System, "my rules"),
                node_msg("u1", Role::User, "what time is it?"),
            ],
        )],
    );
    let branch = agg
        .view
        .open_run(&BranchId::from("x1"))
        .expect("its own branch");
    assert_eq!(
        branch.from, None,
        "a system message first: nothing to share"
    );
    assert!(agg.view.on(&BranchId::from("x1")).config().is_none());
    assert_eq!(prompt_texts(&agg, "x1"), ["my rules", "what time is it?"]);
    assert_eq!(agg.view.leaf(&BranchId::MAIN), Some("u1"));

    reply(&mut agg, "x1", calling("clock", "tc-1"));
    echo(&mut agg);
    while live_decision_kind(&agg).is_some_and(|t| matches!(t, Trigger::ToolExecute { .. })) {
        let (d, _) = live_decision(&agg);
        submit_decision(&mut agg, d, vec![], vec![tool_result_action("tc-1")]);
    }
    echo(&mut agg);
    let next = agg
        .view
        .effects_of(WorkKind::LlmCall)
        .find(|e| e.id != "x1")
        .map(|e| e.id.clone())
        .expect("the branch goes on");
    assert_eq!(
        prompt_texts(&agg, &next),
        ["my rules", "what time is it?", "", "result-tc-1"],
        "the worker's prompt and what followed, as written"
    );
    assert_eq!(agg.view.leaf(&BranchId::MAIN), Some("u1"));
    assert!(agg.view.placed().is_empty(), "no config told it anything");
}

#[test]
fn an_explicit_prompt_that_starts_with_the_conversation_forks_from_it() {
    let mut agg = configured();
    user_turn(&mut agg, "u1", "what time is it?", "turn-1");
    let (d, _) = live_decision(&agg);
    submit_decision(
        &mut agg,
        d,
        vec![node_msg("u1", Role::User, "what time is it?")],
        vec![explicit(
            "x1",
            vec![
                node_msg("u1", Role::User, "what time is it?"),
                node_msg("", Role::User, "Write a title."),
            ],
        )],
    );
    let branch = agg.view.open_run(&BranchId::from("x1")).unwrap();
    assert_eq!(
        branch.from.as_deref(),
        Some("u1"),
        "the shared message is not copied"
    );
    assert_eq!(
        prompt_texts(&agg, "x1"),
        ["what time is it?", "Write a title."]
    );
    let copies = agg
        .view
        .tree
        .unwritten()
        .filter_map(|n| n.message())
        .filter(|m| {
            m.content.as_ref().map(Content::text_owned).as_deref() == Some("what time is it?")
        })
        .count();
    assert_eq!(copies, 1);
}

#[test]
fn an_explicit_prompt_edited_on_the_way_is_copied_from_there() {
    let mut agg = configured();
    user_turn(&mut agg, "u1", "what time is it?", "turn-1");
    let (d, _) = live_decision(&agg);
    submit_decision(
        &mut agg,
        d,
        vec![node_msg("u1", Role::User, "what time is it?")],
        vec![explicit(
            "x1",
            vec![node_msg("u1", Role::User, "what time is it in Paris?")],
        )],
    );
    let branch = agg.view.open_run(&BranchId::from("x1")).unwrap();
    assert_eq!(branch.from, None);
    assert_eq!(prompt_texts(&agg, "x1"), ["what time is it in Paris?"]);
}

fn dispatched_fingerprint(events: &[EventPayload], id: &str) -> Option<String> {
    events.iter().find_map(|e| match e {
        EventPayload::LlmCallDispatched(d) if d.id == id => d.fingerprint.clone(),
        _ => None,
    })
}

#[test]
fn the_state_holds_no_text_of_a_call_in_flight() {
    let mut agg = configured();
    user_turn(&mut agg, "u1", "what is the weather in Paris?", "turn-1");
    let (d, _) = live_decision(&agg);
    let events = submit_decision(
        &mut agg,
        d,
        vec![node_msg("u1", Role::User, "what is the weather in Paris?")],
        vec![
            tree_call("c1"),
            branch_call(
                "t1",
                start("title", BranchFrom::Head, BranchMode::Detached),
                vec![node_msg("", Role::User, "Write a short title.")],
            ),
        ],
    );
    for id in ["c1", "t1"] {
        let prompt = agg.view.prompt(id).expect("in flight");
        assert_eq!(
            Some(crate::prompt::fingerprint(
                &prompt,
                &agg.view.call_tools(id)
            )),
            dispatched_fingerprint(&events, id),
            "{id}: the reader builds what was sent"
        );
    }
    let state = serde_json::to_string(&agg.view).unwrap();
    assert!(!state.contains("Paris"), "no message text in the state");
    assert!(
        !state.contains("short title"),
        "no message text in the state"
    );
}

fn with_subagents(branch: crate::protocol::SubagentBranch, id: &str) -> Session {
    let config = AgentConfig {
        system: Some("be brief".to_string()),
        subagents: vec![crate::protocol::Subagent {
            id: id.to_string(),
            description: "Looks into things.".to_string(),
            defer: None,
            prefix: None,
            modes: None,
            branch: Some(branch),
        }],
        ..agent_config("m1")
    };
    create_session_with_config("sess-s", "tenant-a", "user-1", Some(config))
}

fn delegating(agent: &str, call: &str, task: &str) -> LlmResponse {
    LlmResponse {
        tool_calls: vec![ToolCall {
            id: call.to_string(),
            call_type: "function".to_string(),
            function: ToolCallFunction {
                name: agent.to_string(),
                arguments: serde_json::json!({ "message": task }).to_string(),
            },
        }],
        ..calling(agent, call)
    }
}

fn delegated(agent: &str, branch: crate::protocol::SubagentBranch) -> (Session, String) {
    let mut agg = with_subagents(branch, agent);
    user_turn(&mut agg, "u1", "why did the deploy fail?", "turn-1");
    let (d, _) = live_decision(&agg);
    submit_decision(
        &mut agg,
        d,
        vec![node_msg("u1", Role::User, "why did the deploy fail?")],
        vec![tree_call("c1")],
    );
    reply(
        &mut agg,
        "c1",
        delegating(agent, "tc-r", "Find the causes."),
    );
    echo(&mut agg);
    let sa = agg
        .view
        .subagent("tc-r")
        .expect("the call started a subagent");
    let branch = sa.session_id.clone();
    assert!(sa.on_branch.is_some(), "on a branch, not a session");
    let (d, trigger) = live_decision(&agg);
    assert!(matches!(trigger, Trigger::BranchStarted { .. }));
    assert_eq!(agg.view.decision_branch(&d).name(), Some(branch.as_str()));
    echo(&mut agg);
    (agg, branch)
}

#[test]
fn a_running_subagent_past_its_deadline_ends_its_run_and_answers_once() {
    let (mut agg, branch) = delegated("researcher", crate::protocol::SubagentBranch::Head);
    let call = branch_call_id(&agg, &branch);
    agg.view
        .state
        .effects
        .get_mut(&(WorkKind::Subagent, "tc-r".to_string()))
        .unwrap()
        .tracking
        .retry_policy
        .total_timeout_secs = Some(60);
    let later = chrono::Utc::now() + chrono::Duration::days(30);
    let failed = dispatch(&mut agg, CommandPayload::Wake { now: later }, &system());
    let finished = |events: &[EventPayload]| {
        events
            .iter()
            .filter(|e| {
                matches!(e, EventPayload::DecisionQueued(q)
                    if matches!(&q.trigger, Trigger::SubagentFinished { id, .. } if id == "tc-r"))
            })
            .count()
    };
    assert_eq!(finished(&failed), 1, "the deadline answers the call");
    assert_eq!(branch_closed(&failed, &branch), Some(RunEnd::Failed));
    assert!(!agg.view.has_effect(WorkKind::LlmCall, &call));
    assert_eq!(
        agg.view.ended(WorkKind::Subagent, "tc-r"),
        Some(crate::tree::Outcome::Failed)
    );

    let events = echo(&mut agg);

    assert_eq!(finished(&events), 0, "got {events:?}");
}

#[test]
fn a_running_subagent_whose_run_was_closed_still_answers_at_its_deadline() {
    let (mut agg, branch) = delegated("researcher", crate::protocol::SubagentBranch::Head);
    agg.view
        .state
        .effects
        .get_mut(&(WorkKind::Subagent, "tc-r".to_string()))
        .unwrap()
        .tracking
        .retry_policy
        .total_timeout_secs = Some(60);
    let closed = agg
        .view
        .close_branch(&branch, RunEnd::Stopped, serde_json::Value::Null, None);
    agg.commit(
        closed,
        &CommitContext {
            span: SpanContext::root(),
            occurred_at: chrono::Utc::now(),
        },
    );
    assert!(agg.view.open_run(&BranchId::from(&branch)).is_none());
    assert!(agg.view.has_effect(WorkKind::Subagent, "tc-r"));

    let later = chrono::Utc::now() + chrono::Duration::days(30);
    let events = dispatch(&mut agg, CommandPayload::Wake { now: later }, &system());

    let finished = events
        .iter()
        .filter(|e| {
            matches!(e, EventPayload::DecisionQueued(q)
                if matches!(&q.trigger, Trigger::SubagentFinished { id, ok: false, .. } if id == "tc-r"))
        })
        .count();
    assert_eq!(finished, 1, "got {events:?}");
    assert!(!agg.view.has_effect(WorkKind::Subagent, "tc-r"));
    assert_eq!(
        agg.view.ended(WorkKind::Subagent, "tc-r"),
        Some(crate::tree::Outcome::Failed)
    );
}

fn branch_call_id(agg: &Session, branch: &str) -> String {
    agg.view
        .effects_of(WorkKind::LlmCall)
        .find(|e| e.branch.name() == Some(branch))
        .map(|e| e.id.clone())
        .expect("the branch calls the model")
}

#[test]
fn a_forked_subagent_reads_the_conversation_and_answers_its_call() {
    let (mut agg, branch) = delegated("researcher", crate::protocol::SubagentBranch::Head);
    let b = agg.view.open_run(&BranchId::from(&branch)).unwrap();
    assert_eq!(b.from.as_deref(), Some("c1"), "it forks at the call");
    assert_eq!(
        agg.view
            .on(&BranchId::from(&branch))
            .config()
            .map(|c| c.model),
        agg.view.on(&BranchId::MAIN).config().map(|c| c.model),
        "it inherits the conversation's config"
    );

    let call = branch_call_id(&agg, &branch);
    let side = prompt_texts(&agg, &call);
    let chat = prompt_texts(&agg, "c1");
    assert_eq!(
        side[..chat.len()],
        chat[..],
        "the fork keeps the cached prefix"
    );
    assert_eq!(
        side[chat.len()..],
        ["", crate::prompts::answers::FORKED, "Find the causes.",],
        "the call it answers, then its task"
    );

    reply(&mut agg, &call, said("Three causes.", 100));
    let events = echo(&mut agg);
    assert_eq!(branch_closed(&events, &branch), Some(RunEnd::Done));
    let (_, trigger) = live_decision(&agg);
    assert!(matches!(
        trigger,
        Trigger::SubagentFinished { ok: true, ref result, .. } if result.as_deref() == Some("Three causes.")
    ));
    echo(&mut agg);
    let chat = agg.view.on(&BranchId::MAIN).transcript();
    let answered = chat
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some("tc-r"))
        .unwrap();
    assert!(text_of(answered).contains("Three causes."));
    assert!(
        text_of(answered).contains(&branch),
        "it names the branch to continue"
    );
    let again = agg
        .view
        .effects_of(WorkKind::LlmCall)
        .any(|e| e.branch.is_main() && e.id != "c1");
    assert!(again, "the conversation goes on with the answer");
}

#[test]
fn a_root_subagent_runs_clean_as_its_own_config() {
    let (agg, branch) = delegated("poet", crate::protocol::SubagentBranch::Root);
    let b = agg.view.open_run(&BranchId::from(&branch)).unwrap();
    assert_eq!(b.from, None);
    let call = branch_call_id(&agg, &branch);
    assert_eq!(
        prompt_texts(&agg, &call),
        ["You write poems.", "Find the causes."]
    );
    assert_eq!(agg.view.llm_call(&call).unwrap().spec.model, "m-poet");
}

#[test]
fn a_subagent_on_a_branch_ends_with_its_turn() {
    let (mut agg, branch) = delegated("researcher", crate::protocol::SubagentBranch::Head);
    dispatch(
        &mut agg,
        CommandPayload::CancelSession { drop_queued: false },
        &frontend(),
    );
    assert!(agg.view.open_run(&BranchId::from(&branch)).is_none());
    assert!(!agg.view.has_effect(WorkKind::Subagent, "tc-r"));
    assert_eq!(
        agg.view.ended(WorkKind::Subagent, "tc-r"),
        Some(crate::tree::Outcome::Cancelled)
    );
}

#[test]
fn a_detached_subagent_on_a_branch_reports_back_as_a_message() {
    let mut agg = with_subagents(crate::protocol::SubagentBranch::Head, "researcher");
    user_turn(&mut agg, "u1", "look into it", "turn-1");
    let (d, _) = live_decision(&agg);
    submit_decision(
        &mut agg,
        d,
        vec![node_msg("u1", Role::User, "look into it")],
        vec![tree_call("c1")],
    );
    let call = LlmResponse {
        tool_calls: vec![ToolCall {
            id: "tc-r".to_string(),
            call_type: "function".to_string(),
            function: ToolCallFunction {
                name: "researcher".to_string(),
                arguments: serde_json::json!({ "message": "dig", "mode": "detached" }).to_string(),
            },
        }],
        ..calling("researcher", "tc-r")
    };
    reply(&mut agg, "c1", call);
    echo(&mut agg);
    let branch = agg.view.spawned("tc-r").unwrap().session_id.clone();
    assert_eq!(
        agg.view.open_run(&BranchId::from(&branch)).unwrap().mode,
        BranchMode::Detached
    );

    for _ in 0..8 {
        let Some(trigger) = live_decision_kind(&agg) else {
            break;
        };
        let on_branch = {
            let (d, _) = live_decision(&agg);
            !agg.view.decision_branch(&d).is_main()
        };
        if on_branch && matches!(trigger, Trigger::BranchStarted { .. }) {
            echo(&mut agg);
            continue;
        }
        if on_branch {
            break;
        }
        echo(&mut agg);
    }
    let call = branch_call_id(&agg, &branch);
    reply(&mut agg, &call, said("Found it.", 100));
    echo(&mut agg);
    assert!(agg.view.open_run(&BranchId::from(&branch)).is_none());
    let notice = agg
        .view
        .queued_decisions()
        .into_iter()
        .find_map(|e| match &e.decision()?.trigger {
            Trigger::SubagentNotice { messages, .. } => Some((e.branch.clone(), messages.clone())),
            _ => None,
        })
        .expect("the result waits for the conversation's turn");
    assert!(notice.0.is_main());
    assert!(text_of(&notice.1[0].clone().recorded(String::new())).contains("Found it."));
    assert!(!agg.view.has_effect(WorkKind::Subagent, "tc-r"));
    let answers: Vec<_> = agg
        .view
        .tree
        .answers("tc-r")
        .into_iter()
        .filter(|n| n.fact.answer() == Some((WorkKind::Subagent, "tc-r")))
        .collect();
    assert_eq!(answers.len(), 1, "the call is answered once");
    assert!(
        matches!(answers[0].fact.by(), Some(EventPayload::SubagentStarted(_))),
        "by the run starting"
    );
    let leaf = agg.view.pointer(&BranchId::from(&branch));
    let reply = agg
        .view
        .tree
        .message_at(leaf.as_deref())
        .and_then(|id| agg.view.tree.get(&id))
        .expect("the run's last reply");
    assert!(
        text_of(reply.message().unwrap()).contains("Found it."),
        "and the result is the run's last reply, on its branch"
    );
}

fn pending_lanes(agg: &Session) -> Vec<BranchId> {
    let mut lanes: Vec<BranchId> = agg
        .view
        .effects_of(WorkKind::Decision)
        .filter(|e| e.tracking.status() == EffectStatus::Pending)
        .map(|e| e.branch.clone())
        .collect();
    lanes.sort();
    lanes
}

fn two_drafts(parallel: bool) -> Session {
    drafts_with(AgentConfig {
        parallel_branches: parallel.then_some(true),
        ..agent_config("m1")
    })
}

fn drafts_with(config: AgentConfig) -> Session {
    let servers = config.mcp.iter().map(|m| m.id.clone()).collect::<Vec<_>>();
    let mut agg = create_session_with_config("sess-p", "tenant-a", "user-1", Some(config));
    for id in &servers {
        settle_sync(&mut agg, id, &["search_issues"]);
    }
    user_turn(&mut agg, "u1", "write a haiku", "turn-1");
    let (d, _) = live_decision(&agg);
    submit_decision(
        &mut agg,
        d,
        vec![node_msg("u1", Role::User, "write a haiku")],
        vec![
            branch_call(
                "a1",
                start("draft-a", BranchFrom::Head, BranchMode::Blocking),
                vec![],
            ),
            branch_call(
                "b1",
                start("draft-b", BranchFrom::Head, BranchMode::Blocking),
                vec![],
            ),
        ],
    );
    reply(&mut agg, "a1", said("Leaves fall", 10));
    reply(&mut agg, "b1", said("Waves fold", 10));
    agg
}

#[test]
fn branches_in_parallel_are_decided_at_once() {
    let agg = two_drafts(true);
    assert_eq!(
        pending_lanes(&agg),
        vec![BranchId::from("draft-a"), BranchId::from("draft-b")]
    );
}

#[test]
fn a_branch_deciding_while_another_syncs_keeps_its_tools() {
    let mut agg = drafts_with(AgentConfig {
        parallel_branches: Some(true),
        ..connector_config(&["sentry"])
    });
    let live = |agg: &Session, branch: &str| {
        agg.view
            .effects_of(WorkKind::Decision)
            .find(|e| {
                e.branch.name() == Some(branch) && e.tracking.status() == EffectStatus::Pending
            })
            .map(|e| e.id.clone())
            .expect("a live decision")
    };
    let (a, b) = (live(&agg, "draft-a"), live(&agg, "draft-b"));
    submit_decision(
        &mut agg,
        a,
        vec![],
        vec![Action::SyncConnector {
            path: ConnectionPath::Mcp("sentry".into()),
        }],
    );
    assert!(agg.view.has_effect(WorkKind::ConnectorSync, "mcp.sentry"));

    let events = submit_decision(
        &mut agg,
        b,
        vec![],
        vec![Action::CallTool {
            id: "tc-b".to_string(),
            name: "sentry__search_issues".to_string(),
            arguments: "{}".to_string(),
            retry: None,
        }],
    );

    let asked = events
        .iter()
        .find_map(|e| match e {
            EventPayload::ToolCallRequested(p) if p.id == "tc-b" => Some(p),
            _ => None,
        })
        .expect("the call is asked");
    assert!(matches!(
        &asked.target,
        Some(ConnectorTarget::Remote { remote_name, .. }) if remote_name == "search_issues"
    ));
}

#[test]
fn a_branch_lists_again_a_connection_only_its_own_config_names() {
    let mut agg =
        create_session_with_config("sess-c", "tenant-a", "user-1", Some(agent_config("m1")));
    user_turn(&mut agg, "u1", "look into it", "turn-1");
    let (d, _) = live_decision(&agg);
    let side = BranchStart {
        agent: BranchConfig::Config(Box::new(connector_config(&["sentry"]))),
        ..start("side", BranchFrom::Head, BranchMode::Blocking)
    };
    submit_decision(
        &mut agg,
        d,
        vec![node_msg("u1", Role::User, "look into it")],
        vec![branch_call("a1", side, vec![])],
    );
    settle_sync(&mut agg, "sentry", &["search_issues"]);
    reply(&mut agg, "a1", said("Looking.", 10));
    let d = agg
        .view
        .effects_of(WorkKind::Decision)
        .find(|e| e.branch.name() == Some("side") && e.tracking.status() == EffectStatus::Pending)
        .map(|e| e.id.clone())
        .expect("the branch decides");

    let events = submit_decision(
        &mut agg,
        d,
        vec![],
        vec![Action::SyncConnector {
            path: ConnectionPath::Mcp("sentry".into()),
        }],
    );

    assert!(
        events
            .iter()
            .any(|e| matches!(e, EventPayload::ConnectorSyncRequested(_))),
        "got {events:?}"
    );
}

#[test]
fn branches_are_decided_one_at_a_time_unless_asked() {
    let mut agg = two_drafts(false);
    assert_eq!(pending_lanes(&agg), vec![BranchId::from("draft-a")]);
    echo(&mut agg);
    assert_eq!(pending_lanes(&agg), vec![BranchId::from("draft-b")]);
}

#[test]
fn an_interrupt_on_one_branch_holds_only_that_branch() {
    let mut agg = two_drafts(true);
    let a = agg
        .view
        .effects_of(WorkKind::Decision)
        .find(|e| {
            e.branch.name() == Some("draft-a") && e.tracking.status() == EffectStatus::Pending
        })
        .map(|e| e.id.clone())
        .unwrap();
    let a_view = agg
        .view
        .on(&BranchId::from(Some("draft-a")))
        .transcript()
        .into_iter()
        .map(DraftMessage::from)
        .chain([node_msg("a1", Role::Assistant, "Leaves fall")])
        .collect();
    submit_decision(
        &mut agg,
        a,
        a_view,
        vec![Action::Interrupt {
            interrupt_id: "approve-a".to_string(),
            reason: "check the draft".to_string(),
            payload: serde_json::Value::Null,
        }],
    );
    assert_eq!(pending_lanes(&agg), vec![BranchId::from("draft-b")]);
    assert!(
        agg.view.open_run(&BranchId::from("draft-a")).is_some(),
        "held, not ended"
    );
}

#[test]
fn a_message_a_client_edits_in_place_starts_a_new_path() {
    let mut agg = configured();
    seed_tree(
        &mut agg,
        vec![
            node_msg("u1", Role::User, "hi"),
            node_msg("a1", Role::Assistant, "hello"),
        ],
    );
    let events = submit_messages(&mut agg, vec![node_msg("u1", Role::User, "hi there")]);
    let messages = transcript_messages(&events).expect("the edit reaches the worker");
    assert_eq!(messages[0].id, None, "the edit is a new message");
    let (d, _) = live_decision(&agg);
    submit_decision(&mut agg, d, messages, vec![]);
    let path: Vec<String> = agg
        .view
        .on(&BranchId::MAIN)
        .transcript()
        .iter()
        .map(text_of)
        .collect();
    assert_eq!(path, ["hi there"]);
    assert_ne!(agg.view.leaf(&BranchId::MAIN), Some("u1"));
}

#[test]
fn the_next_call_asks_for_the_tools_an_answered_call_asked_for() {
    let tools = Some(vec![crate::protocol::LlmTool {
        name: "lookup".to_string(),
        description: "Looks it up.".to_string(),
        input: None,
        output: None,
        defer: false,
    }]);
    let mut agg = configured();
    user_turn(&mut agg, "u1", "what time is it?", "turn-1");
    let (d, _) = live_decision(&agg);
    let call = match tree_call("c1") {
        Action::CallLlm {
            id,
            llm,
            request,
            stream,
            retry,
            handler,
            format,
            branch,
        } => Action::CallLlm {
            id,
            llm,
            request: LlmRequest {
                tools: tools.clone(),
                ..request
            },
            stream,
            retry,
            handler,
            format,
            branch,
        },
        other => other,
    };
    submit_decision(
        &mut agg,
        d,
        vec![node_msg("u1", Role::User, "what time is it?")],
        vec![call],
    );
    reply(&mut agg, "c1", calling("lookup", "tc-1"));
    assert!(
        agg.view.llm_call("c1").is_none(),
        "answered, it leaves the table"
    );
    echo(&mut agg);
    while live_decision_kind(&agg).is_some_and(|t| matches!(t, Trigger::ToolExecute { .. })) {
        let (d, _) = live_decision(&agg);
        submit_decision(&mut agg, d, vec![], vec![tool_result_action("tc-1")]);
    }
    let (d, _) = live_decision(&agg);
    let proposed = proposed_for(&agg, &d);
    assert!(
        matches!(
            proposed.actions.as_slice(),
            [DecisionAction::CallLlm { tools: Some(t), .. }] if t.len() == 1
        ),
        "the next call asks for the same tools"
    );
}

#[test]
fn a_call_with_messages_inside_a_branch_starts_a_child_that_reports_to_it() {
    let mut agg = turn_with_side_call(BranchMode::Detached);
    reply(&mut agg, "t1", said("Paris weather", 100));
    let (d, _) = live_decision(&agg);
    assert_eq!(agg.view.decision_branch(&d).name(), Some("title"));
    submit_decision(
        &mut agg,
        d,
        vec![],
        vec![explicit("x2", vec![node_msg("", Role::User, "shorter")])],
    );
    let child = agg
        .view
        .open_run(&BranchId::from("x2"))
        .expect("a child branch");
    assert_eq!(child.parent.name(), Some("title"));
    assert_eq!(prompt_texts(&agg, "x2"), ["shorter"]);

    reply(&mut agg, "x2", said("Paris", 10));
    let (d, _) = live_decision(&agg);
    assert_eq!(agg.view.decision_branch(&d).name(), Some("x2"));
    let events = submit_decision(&mut agg, d, vec![], vec![]);
    assert_eq!(branch_closed(&events, "x2"), Some(RunEnd::Done));
    let (_, on) = branch_finished(&events).expect("the child reports back");
    assert_eq!(on.as_deref(), Some("title"));
}

#[test]
fn a_call_with_messages_too_deep_for_a_branch_is_answered_with_an_error() {
    let mut agg = turn_with_side_call(BranchMode::Detached);
    reply(&mut agg, "t1", said("Paris weather", 100));
    let mut calling = "title".to_string();
    for level in 2.. {
        let (d, _) = live_decision(&agg);
        let id = format!("x{level}");
        let events = submit_decision(
            &mut agg,
            d,
            vec![],
            vec![explicit(&id, vec![node_msg("", Role::User, "deeper")])],
        );
        if agg.view.open_run(&BranchId::from(&id)).is_none() {
            assert_eq!(
                agg.view.branch_depth(&BranchId::from(&calling)),
                crate::command::branch::MAX_BRANCH_DEPTH
            );
            let refused = events.iter().find_map(|e| match e {
                EventPayload::DecisionQueued(q) => match &q.trigger {
                    Trigger::LlmFinished {
                        id: call,
                        ok: false,
                        error: Some(error),
                        ..
                    } if *call == id => Some((error.code.clone(), q.branch.clone())),
                    _ => None,
                },
                _ => None,
            });
            assert_eq!(refused, Some((ErrorCode::Unroutable, Some(calling))));
            break;
        }
        reply(&mut agg, &id, said("deeper", 10));
        calling = id;
    }
}

#[test]
fn a_call_with_messages_asked_again_continues_its_branch_with_what_is_new() {
    let mut agg = configured();
    let ask = |agg: &mut Session, messages: Vec<DraftMessage>| {
        dispatch(
            agg,
            CommandPayload::RequestLlmCall {
                llm: "claude".to_string(),
                call_id: "x1".to_string(),
                request: request_with(messages),
                stream: false,
                retry: RetryPolicy::no_retry(),
                handler: LlmHandler::Server,
                format: None,
            },
            &system(),
        )
    };
    let written = |events: &[EventPayload]| -> Vec<NewMessage> {
        events
            .iter()
            .filter_map(|e| match e {
                EventPayload::NewMessage(m) => Some(m.clone()),
                _ => None,
            })
            .collect()
    };
    let first = written(&ask(&mut agg, vec![node_msg("", Role::User, "a title")]));
    let asked = first[0].message.id.clone();
    reply(&mut agg, "x1", said("A title", 10));
    let (d, _) = live_decision(&agg);
    let events = submit_decision(&mut agg, d, vec![], vec![]);
    assert_eq!(branch_closed(&events, "x1"), Some(RunEnd::Done));

    let again = ask(
        &mut agg,
        vec![
            node_msg(&asked, Role::User, "a title"),
            node_msg("", Role::User, "shorter"),
        ],
    );
    let leaf = again
        .iter()
        .find_map(|e| match e {
            EventPayload::BranchStarted(b) if b.id == "x1" => b.leaf.clone(),
            _ => None,
        })
        .expect("the branch goes on from where it ended");
    assert_eq!(agg.view.tree.message_at(Some(&leaf)), Some(asked));
    let new = written(&again);
    assert_eq!(new.len(), 1, "only what is new is written");
    assert_eq!(
        new[0].parent_id,
        Some(leaf),
        "after what the last call read"
    );
    assert_eq!(prompt_texts(&agg, "x1"), ["a title", "shorter"]);
}

#[test]
fn a_call_with_messages_neither_counts_as_the_conversations_read_nor_its_turn() {
    let mut agg = configured();
    user_turn(&mut agg, "u1", "hi", "turn-1");
    let (d, _) = live_decision(&agg);
    submit_decision(
        &mut agg,
        d,
        vec![node_msg("u1", Role::User, "hi")],
        vec![explicit(
            "sum-1",
            vec![node_msg("", Role::User, "summarize")],
        )],
    );
    reply(&mut agg, "sum-1", said("a summary", 9_000));
    assert!(agg.view.on(&BranchId::MAIN).last_read().is_none());
    assert!(!agg.view.turn.as_ref().unwrap().called);
}

fn nested(levels: usize) -> (Session, String) {
    let mut agg = configured();
    user_turn(&mut agg, "u1", "hi", "turn-1");
    let mut transcript = vec![node_msg("u1", Role::User, "hi")];
    for level in 1..=levels {
        let (d, _) = live_decision(&agg);
        let id = format!("x{level}");
        submit_decision(
            &mut agg,
            d,
            std::mem::take(&mut transcript),
            vec![explicit(&id, vec![node_msg("", Role::User, "deeper")])],
        );
        reply(&mut agg, &id, said("deeper", 10));
    }
    let (d, _) = live_decision(&agg);
    (agg, d)
}

fn spawn(agg: &mut Session, decision: String) -> Vec<EventPayload> {
    submit_decision(
        agg,
        decision,
        vec![],
        vec![Action::SpawnSubagent {
            session_id: None,
            agent_id: "researcher".to_string(),
            tool_call_id: "s1".to_string(),
            message: Some(node_msg("", Role::User, "look it up")),
            retry: RetryPolicy::no_retry(),
            mode: None,
            config: None,
        }],
    )
}

#[test]
fn a_subagent_asked_for_on_a_calls_own_branch_counts_that_branch() {
    let (mut agg, d) = nested(4);
    assert_eq!(agg.view.branch_depth(agg.view.decision_branch(&d)), 4);
    let events = spawn(&mut agg, d);
    assert!(events
        .iter()
        .any(|e| matches!(e, EventPayload::SubagentRequested(_))));

    let (mut agg, d) = nested(5);
    assert_eq!(agg.view.branch_depth(agg.view.decision_branch(&d)), 5);
    let events = spawn(&mut agg, d);
    let refused = events.iter().any(|e| {
        matches!(e, EventPayload::DecisionQueued(q) if matches!(&q.trigger,
            Trigger::SubagentFinished { ok: false, error: Some(error), .. }
                if error.code == ErrorCode::BudgetExceeded))
    });
    assert!(refused, "{events:?}");
}

#[test]
fn a_message_branch_spawns_within_the_sessions_subagent_limit() {
    let mut agg = create_session_with_config(
        "sess-b",
        "tenant-a",
        "user-1",
        Some(AgentConfig {
            max_subagent_depth: Some(1),
            ..agent_config("m1")
        }),
    );
    user_turn(&mut agg, "u1", "hi", "turn-1");
    let (d, _) = live_decision(&agg);
    submit_decision(
        &mut agg,
        d,
        vec![node_msg("u1", Role::User, "hi")],
        vec![explicit("x1", vec![node_msg("", Role::User, "deeper")])],
    );
    reply(&mut agg, "x1", said("deeper", 10));
    let (d, _) = live_decision(&agg);
    let events = spawn(&mut agg, d);
    let refused = events.iter().any(|e| {
        matches!(e, EventPayload::DecisionQueued(q) if matches!(&q.trigger,
            Trigger::SubagentFinished { ok: false, error: Some(error), .. }
                if error.code == ErrorCode::BudgetExceeded))
    });
    assert!(refused, "{events:?}");
}

#[test]
fn every_branch_reads_the_same_way() {
    let mut agg = turn_with_side_call(BranchMode::Blocking);
    let texts = |at: crate::state::At<'_, '_>| -> Vec<String> {
        at.transcript().iter().map(text_of).collect()
    };
    let main = agg.view.on(&BranchId::MAIN);
    let title = agg.view.on(&BranchId::from("title"));
    assert_eq!(texts(main), ["what is the weather in Paris?"]);
    assert_eq!(
        texts(title),
        ["what is the weather in Paris?", "Write a short title."]
    );
    assert_eq!(
        title.config().map(|c| c.model),
        main.config().map(|c| c.model),
        "a branch that inherits reads its parent's config"
    );

    let first = agg.view.leaf(&BranchId::MAIN).unwrap().to_string();
    reply(&mut agg, "c1", said("Sunny.", 10));
    echo(&mut agg);
    assert_ne!(agg.view.leaf(&BranchId::MAIN), Some(first.as_str()));
    assert_eq!(
        texts(agg.view.at(Some(&first))),
        ["what is the weather in Paris?"],
        "an older leaf reads the conversation as it was"
    );
}

#[test]
fn a_branch_whose_run_failed_is_promoted_from_its_stored_leaf() {
    let mut agg = turn_with_side_call(BranchMode::Detached);
    reply(&mut agg, "t1", said("Paris weather", 10));
    let (d, _) = live_decision(&agg);
    let events = submit_decision(
        &mut agg,
        d,
        vec![],
        vec![Action::Fail {
            error: ErrorInfo::new(ErrorCode::HandlerError, "no title"),
        }],
    );
    assert_eq!(branch_closed(&events, "title"), Some(RunEnd::Failed));
    let title = BranchId::from("title");
    assert!(agg.view.open_run(&title).is_none(), "its run ended");
    let leaf = agg
        .view
        .tree
        .stored(&title)
        .and_then(|s| s.leaf)
        .expect("the store keeps its leaf");

    let (d, _) = live_decision(&agg);
    submit_decision(
        &mut agg,
        d,
        vec![],
        vec![Action::PromoteBranch {
            id: "title".to_string(),
        }],
    );
    assert_eq!(agg.view.leaf(&BranchId::MAIN), Some(leaf.as_str()));
}

#[test]
fn a_branch_waiting_on_a_person_cannot_be_promoted() {
    let mut agg = turn_with_side_call(BranchMode::Detached);
    reply(&mut agg, "t1", said("Paris weather", 10));
    let (d, _) = live_decision(&agg);
    submit_decision(
        &mut agg,
        d,
        vec![],
        vec![Action::Fail {
            error: ErrorInfo::new(ErrorCode::HandlerError, "no title"),
        }],
    );
    agg.view.put_interrupt(crate::state::OpenInterrupt {
        interrupt_id: "int-1".to_string(),
        origin: crate::protocol::InterruptOrigin::Machine,
        reason: "which title?".to_string(),
        payload: serde_json::Value::Null,
        anchor: None,
        branch: BranchId::from("title"),
    });
    let main = head_message(&agg);
    let (d, _) = live_decision(&agg);
    submit_decision(
        &mut agg,
        d,
        vec![],
        vec![Action::PromoteBranch {
            id: "title".to_string(),
        }],
    );
    assert_eq!(head_message(&agg), main, "its open question is open work");
}

#[test]
fn a_call_that_brings_its_messages_again_without_ids_writes_only_what_is_new() {
    let mut agg = configured();
    let ask = |agg: &mut Session, messages: Vec<DraftMessage>| {
        dispatch(
            agg,
            CommandPayload::RequestLlmCall {
                llm: "claude".to_string(),
                call_id: "x1".to_string(),
                request: request_with(messages),
                stream: false,
                retry: RetryPolicy::no_retry(),
                handler: LlmHandler::Server,
                format: None,
            },
            &system(),
        )
    };
    let written = |events: &[EventPayload]| -> Vec<NewMessage> {
        events
            .iter()
            .filter_map(|e| match e {
                EventPayload::NewMessage(m) => Some(m.clone()),
                _ => None,
            })
            .collect()
    };
    ask(&mut agg, vec![node_msg("", Role::User, "a title")]);
    reply(&mut agg, "x1", said("A title", 10));
    let (d, _) = live_decision(&agg);
    submit_decision(&mut agg, d, vec![], vec![]);
    let leaf = agg
        .view
        .tree
        .stored(&BranchId::from("x1"))
        .and_then(|s| s.leaf);

    let again = ask(
        &mut agg,
        vec![
            node_msg("", Role::User, "a title"),
            node_msg("", Role::User, "shorter"),
        ],
    );
    let new = written(&again);
    assert_eq!(
        new.len(),
        1,
        "the brought prompt is matched by what it says"
    );
    assert_eq!(new[0].parent_id, leaf);
    assert_eq!(prompt_texts(&agg, "x1"), ["a title", "shorter"]);
}

fn on_branch(
    s: &mut crate::state::View,
    id: &str,
    parent: Option<&str>,
    branch: Option<&str>,
    message: serde_json::Value,
) {
    let mut message = message;
    message["id"] = serde_json::json!(id);
    s.seed(crate::tree::Node {
        place: crate::tree::Place {
            id: id.to_string(),
            parent_id: parent.map(str::to_string),
            branch: branch.map(str::to_string),
            aside: false,
            turn: None,
        },
        fact: crate::tree::Fact::Message {
            message: serde_json::from_value(message).unwrap(),
            copied_from: None,
        },
    });
}

fn draft(value: serde_json::Value) -> DraftMessage {
    serde_json::from_value(value).unwrap()
}

fn written(events: &[EventPayload]) -> Vec<(Option<String>, String)> {
    events
        .iter()
        .filter_map(|e| match e {
            EventPayload::NewMessage(m) => Some((m.parent_id.clone(), text_of(&m.message))),
            _ => None,
        })
        .collect()
}

#[test]
fn a_branch_view_of_its_own_older_version_lands_at_its_end() {
    let b = BranchId::from("b");
    let mut s = crate::state::View::new("s".into());
    let user = |text: &str| serde_json::json!({ "role": "user", "content": text });
    on_branch(&mut s, "u1", None, None, user("hi"));
    on_branch(&mut s, "m1", Some("u1"), Some("b"), user("one"));
    on_branch(&mut s, "m2", Some("m1"), Some("b"), user("two"));
    on_branch(&mut s, "e2", Some("m1"), Some("b"), user("two, edited"));
    s.branches.insert(
        b.clone(),
        crate::state::Open {
            leaf: Some("e2".into()),
            run: None,
        },
    );
    let view = vec![
        draft(serde_json::json!({ "id": "u1", "role": "user", "content": "hi" })),
        draft(serde_json::json!({ "id": "m1", "role": "user", "content": "one" })),
        draft(serde_json::json!({ "id": "m2", "role": "user", "content": "two" })),
        draft(serde_json::json!({ "role": "user", "content": "three" })),
    ];
    let landed = s.land(&view, &b);
    assert_eq!(landed.at.as_deref(), Some("m2"));
    assert_eq!(landed.shared, 3);
    let ids = crate::ids::Ids::new("s", 1, Utc::now());
    let events = s.write_response(&ids, view, None, None, &b, None);
    assert_eq!(
        written(&events),
        [(Some("m2".to_string()), "three".to_string())],
        "only what is new, after the version it names"
    );
}

#[test]
fn a_branch_recognises_a_tool_result_sent_without_its_id() {
    let b = BranchId::from("b");
    let mut s = crate::state::View::new("s".into());
    on_branch(
        &mut s,
        "u1",
        None,
        None,
        serde_json::json!({ "role": "user", "content": "hi" }),
    );
    on_branch(
        &mut s,
        "a1",
        Some("u1"),
        Some("b"),
        serde_json::json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{ "id": "tc-1", "type": "function", "function": { "name": "get_time", "arguments": "{}" } }]
        }),
    );
    on_branch(
        &mut s,
        "t1",
        Some("a1"),
        Some("b"),
        serde_json::json!({ "role": "tool", "tool_call_id": "tc-1", "content": "noon" }),
    );
    s.branches.insert(
        b.clone(),
        crate::state::Open {
            leaf: Some("t1".into()),
            run: None,
        },
    );
    let view = vec![
        draft(serde_json::json!({ "id": "u1", "role": "user", "content": "hi" })),
        draft(serde_json::json!({
            "id": "a1",
            "role": "assistant",
            "content": "",
            "tool_calls": [{ "id": "tc-1", "type": "function", "function": { "name": "get_time", "arguments": "{}" } }]
        })),
        draft(serde_json::json!({ "role": "tool", "tool_call_id": "tc-1", "content": "noon" })),
        draft(serde_json::json!({ "role": "user", "content": "and now?" })),
    ];
    let ids = crate::ids::Ids::new("s", 1, Utc::now());
    let events = s.write_response(&ids, view, None, None, &b, None);
    assert_eq!(
        written(&events),
        [(Some("t1".to_string()), "and now?".to_string())],
        "the result is the one recorded"
    );
}

#[test]
fn a_subagent_from_root_is_run_by_its_agent_and_a_fork_by_the_caller() {
    let (agg, fork) = delegated("researcher", crate::protocol::SubagentBranch::Head);
    assert_eq!(
        agg.view.on(&BranchId::from(&fork)).agent(),
        None,
        "a fork runs as the caller, with no reset of its own"
    );

    let mut agg = with_subagents(crate::protocol::SubagentBranch::Root, "researcher");
    user_turn(&mut agg, "u1", "why did the deploy fail?", "turn-1");
    let (d, _) = live_decision(&agg);
    submit_decision(
        &mut agg,
        d,
        vec![node_msg("u1", Role::User, "why did the deploy fail?")],
        vec![tree_call("c1")],
    );
    reply(
        &mut agg,
        "c1",
        delegating("researcher", "tc-r", "Find the causes."),
    );
    echo(&mut agg);
    dispatch(
        &mut agg,
        CommandPayload::settle(
            WorkKind::Subagent,
            "tc-r".to_string(),
            None,
            crate::effects::Outcome::Agent {
                config: Some(Box::new(agent_config("m2"))),
            },
        ),
        &system(),
    );
    let branch = agg.view.spawned("tc-r").unwrap().session_id.clone();
    let on = BranchId::from(&branch);
    assert!(agg.view.open_run(&on).is_some(), "the resolved agent runs");
    assert_eq!(agg.view.on(&on).agent().as_deref(), Some("researcher"));
    assert_eq!(
        agg.view.on(&BranchId::MAIN).agent(),
        None,
        "main is the session's"
    );
    let asked: Vec<(Option<String>, String)> = agg
        .open_work()
        .unwrap()
        .into_iter()
        .filter_map(|w| match w {
            crate::work::Work::AskWorker { request, .. } => {
                Some((request.branch.map(|b| b.id), request.agent_id))
            }
            _ => None,
        })
        .collect();
    assert!(!asked.is_empty());
    for (on_branch, agent) in asked {
        match on_branch.as_deref() == Some(branch.as_str()) {
            true => assert_eq!(agent, "researcher"),
            false => assert_ne!(agent, "researcher"),
        }
    }
}

fn ask_branch(
    agg: &mut Session,
    call: &str,
    branch: &str,
    message: Option<&str>,
    mode: Option<crate::protocol::BranchMode>,
) -> Vec<EventPayload> {
    dispatch(
        agg,
        CommandPayload::RequestSubagent {
            session_id: Some(branch.to_string()),
            agent_id: "researcher".to_string(),
            tool_call_id: call.to_string(),
            message: message.map(|m| node_msg("", Role::User, m)),
            retry: RetryPolicy::no_retry(),
            decision_id: "d-ask".to_string(),
            mode,
            config: None,
        },
        &system(),
    )
}

fn finished_calls(events: &[EventPayload]) -> Vec<(String, bool, String)> {
    events
        .iter()
        .filter_map(|e| match e {
            EventPayload::DecisionQueued(q) => match &q.trigger {
                Trigger::SubagentFinished {
                    id,
                    ok,
                    result,
                    error,
                    ..
                } => Some((
                    id.clone(),
                    *ok,
                    result
                        .clone()
                        .or_else(|| error.as_ref().map(|e| e.message.clone()))
                        .unwrap_or_default(),
                )),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

fn requested(events: &[EventPayload]) -> Option<&crate::events::SubagentRequested> {
    events.iter().find_map(|e| match e {
        EventPayload::SubagentRequested(r) => Some(r),
        _ => None,
    })
}

#[test]
fn a_branch_is_waited_on_while_it_runs_and_continued_when_it_does_not() {
    let (mut agg, branch) = delegated("researcher", crate::protocol::SubagentBranch::Head);

    let busy = ask_branch(&mut agg, "tc-busy", &branch, Some("more"), None);
    assert!(requested(&busy).is_none());
    assert!(finished_calls(&busy)
        .iter()
        .any(|(id, ok, why)| id == "tc-busy" && !ok && why.contains("already answering")));

    let detached = ask_branch(
        &mut agg,
        "tc-detached",
        &branch,
        None,
        Some(crate::protocol::BranchMode::Detached),
    );
    assert!(finished_calls(&detached)
        .iter()
        .any(|(id, ok, why)| id == "tc-detached" && !ok && why.contains("cannot wait")));

    let wait = ask_branch(&mut agg, "tc-wait", &branch, None, None);
    let waiting = requested(&wait).expect("a waiter");
    assert!(waiting.on_branch.is_none(), "it waits; it starts nothing");

    let call = branch_call_id(&agg, &branch);
    let mut events = reply(&mut agg, &call, said("Found it.", 100));
    for _ in 0..6 {
        if agg.view.open_run(&BranchId::from(&branch)).is_none() {
            break;
        }
        events.extend(echo(&mut agg));
    }
    assert!(
        agg.view.open_run(&BranchId::from(&branch)).is_none(),
        "the run ends"
    );
    let answered: Vec<String> = finished_calls(&events)
        .into_iter()
        .filter(|(_, ok, why)| *ok && why.contains("Found it."))
        .map(|(id, _, _)| id)
        .collect();
    assert!(answered.contains(&"tc-r".to_string()), "{answered:?}");
    assert!(answered.contains(&"tc-wait".to_string()), "{answered:?}");

    let idle = ask_branch(&mut agg, "tc-idle", &branch, None, None);
    assert!(finished_calls(&idle)
        .iter()
        .any(|(id, ok, why)| id == "tc-idle" && !ok && why.contains("nothing runs")));

    let again = ask_branch(&mut agg, "tc-again", &branch, Some("and more"), None);
    let continued = requested(&again).expect("the branch is continued");
    assert_eq!(continued.session_id, branch);
    assert!(continued.on_branch.is_some());
}

#[test]
fn a_call_waiting_on_a_detached_run_takes_its_answer_and_no_notice_is_posted() {
    let mut agg = with_subagents(crate::protocol::SubagentBranch::Head, "researcher");
    user_turn(&mut agg, "u1", "look into it", "turn-1");
    let (d, _) = live_decision(&agg);
    submit_decision(
        &mut agg,
        d,
        vec![node_msg("u1", Role::User, "look into it")],
        vec![tree_call("c1")],
    );
    let call = LlmResponse {
        tool_calls: vec![ToolCall {
            id: "tc-r".to_string(),
            call_type: "function".to_string(),
            function: ToolCallFunction {
                name: "researcher".to_string(),
                arguments: serde_json::json!({ "message": "dig", "mode": "detached" }).to_string(),
            },
        }],
        ..calling("researcher", "tc-r")
    };
    reply(&mut agg, "c1", call);
    echo(&mut agg);
    let branch = agg.view.spawned("tc-r").unwrap().session_id.clone();
    for _ in 0..8 {
        let Some(trigger) = live_decision_kind(&agg) else {
            break;
        };
        let (d, _) = live_decision(&agg);
        let on_branch = !agg.view.decision_branch(&d).is_main();
        if on_branch && !matches!(trigger, Trigger::BranchStarted { .. }) {
            break;
        }
        echo(&mut agg);
    }
    let wait = ask_branch(&mut agg, "tc-wait", &branch, None, None);
    assert!(requested(&wait).is_some_and(|r| r.on_branch.is_none()));

    let call = branch_call_id(&agg, &branch);
    let mut events = reply(&mut agg, &call, said("Found it.", 100));
    for _ in 0..6 {
        if agg.view.open_run(&BranchId::from(&branch)).is_none() {
            break;
        }
        events.extend(echo(&mut agg));
    }
    assert!(finished_calls(&events)
        .iter()
        .any(|(id, ok, why)| id == "tc-wait" && *ok && why.contains("Found it.")));
    assert!(
        agg.view.queued_decisions().into_iter().all(|e| !matches!(
            e.decision().map(|d| &d.trigger),
            Some(Trigger::SubagentNotice { .. })
        )),
        "the waiter took the answer, so no notice is posted"
    );
}

fn mixed_reply() -> LlmResponse {
    let mut response = delegating("researcher", "tc-r", "Find the causes.");
    response
        .tool_calls
        .insert(0, calling("lookup", "tc-t").tool_calls.remove(0));
    response
}

fn main_calls(agg: &Session) -> Vec<String> {
    agg.view
        .effects_of(WorkKind::LlmCall)
        .filter(|e| e.branch.is_main())
        .map(|e| e.id.clone())
        .collect()
}

#[test]
fn a_tool_and_a_subagent_from_one_reply_both_answer_the_next_call() {
    let mut agg = with_subagents(crate::protocol::SubagentBranch::Head, "researcher");
    user_turn(&mut agg, "u1", "why did the deploy fail?", "turn-1");
    let (d, _) = live_decision(&agg);
    submit_decision(
        &mut agg,
        d,
        vec![node_msg("u1", Role::User, "why did the deploy fail?")],
        vec![tree_call("c1")],
    );
    reply(&mut agg, "c1", mixed_reply());
    echo(&mut agg);
    let branch = agg.view.spawned("tc-r").unwrap().session_id.clone();

    let (d, trigger) = live_decision(&agg);
    assert!(matches!(trigger, Trigger::ToolExecute { ref id, .. } if id == "tc-t"));
    submit_decision(&mut agg, d, vec![], vec![tool_result_action("tc-t")]);
    while live_decision_kind(&agg).is_some() {
        echo(&mut agg);
    }
    assert!(
        main_calls(&agg).is_empty(),
        "the tool is answered, but the subagent is still out"
    );

    let call = branch_call_id(&agg, &branch);
    reply(&mut agg, &call, said("Three causes.", 100));
    while live_decision_kind(&agg).is_some() {
        echo(&mut agg);
    }

    let next = main_calls(&agg);
    assert_eq!(next.len(), 1, "one call reads both answers");
    let prompt = prompt_texts(&agg, &next[0]);
    let answered = |needle: &str| prompt.iter().any(|t| t.contains(needle));
    assert!(answered("result-tc-t"), "got {prompt:?}");
    assert!(answered("Three causes."), "got {prompt:?}");
    assert!(!agg.view.has_effect(WorkKind::ToolCall, "tc-t"));
    assert!(!agg.view.has_effect(WorkKind::Subagent, "tc-r"));
}

#[test]
fn a_message_joining_while_a_subagent_runs_waits_for_its_answer() {
    let (mut agg, branch) = delegated("researcher", crate::protocol::SubagentBranch::Head);
    dispatch(
        &mut agg,
        CommandPayload::SubmitClientPayload {
            payload: ClientPayload::Message(ClientMessage {
                message: node_msg("u2", Role::User, "only the main cause"),
                stream: false,
            }),
            turn: TurnTarget::Open("turn-1".to_string()),
            queue: QueueMode::Join,
            metadata: Default::default(),
        },
        &frontend(),
    );
    assert!(
        live_decision_kind(&agg).is_none(),
        "the joined message waits on the subagent"
    );
    assert!(main_calls(&agg).is_empty());

    let call = branch_call_id(&agg, &branch);
    reply(&mut agg, &call, said("Three causes.", 100));
    while live_decision_kind(&agg).is_some() {
        echo(&mut agg);
    }

    let next = main_calls(&agg);
    assert_eq!(next.len(), 1, "one call reads the answer and the message");
    let prompt = prompt_texts(&agg, &next[0]);
    let at = |needle: &str| {
        prompt
            .iter()
            .position(|t| t.contains(needle))
            .unwrap_or_else(|| panic!("{needle:?} is not in {prompt:?}"))
    };
    assert!(
        at("Three causes.") < at("only the main cause"),
        "the answer, then the joined message: {prompt:?}"
    );
    assert_eq!(agg.view.turn_id(), Some("turn-1"), "it joined the turn");
}

fn detached_call(call: &str, task: &str) -> ToolCall {
    ToolCall {
        id: call.to_string(),
        call_type: "function".to_string(),
        function: ToolCallFunction {
            name: "researcher".to_string(),
            arguments: serde_json::json!({ "message": task, "mode": "detached" }).to_string(),
        },
    }
}

fn notices(agg: &Session) -> Vec<Vec<String>> {
    agg.view
        .queued_decisions()
        .into_iter()
        .filter_map(|e| match &e.decision()?.trigger {
            Trigger::SubagentNotice { messages, .. } => Some(
                messages
                    .iter()
                    .map(|m| text_of(&m.clone().recorded(String::new())))
                    .collect(),
            ),
            _ => None,
        })
        .collect()
}

#[test]
fn detached_results_landing_mid_turn_share_one_notice() {
    let mut agg = with_subagents(crate::protocol::SubagentBranch::Head, "researcher");
    user_turn(&mut agg, "u1", "look into both", "turn-1");
    let (d, _) = live_decision(&agg);
    submit_decision(
        &mut agg,
        d,
        vec![node_msg("u1", Role::User, "look into both")],
        vec![tree_call("c1")],
    );
    let response = LlmResponse {
        tool_calls: vec![
            detached_call("tc-a", "dig a"),
            detached_call("tc-b", "dig b"),
        ],
        ..calling("researcher", "tc-a")
    };
    reply(&mut agg, "c1", response);
    while live_decision_kind(&agg).is_some() {
        echo(&mut agg);
    }
    let busy = main_calls(&agg);
    assert_eq!(busy.len(), 1, "the turn goes on while both run");
    let runs = ["tc-a", "tc-b"].map(|c| agg.view.spawned(c).unwrap().session_id.clone());

    let a = branch_call_id(&agg, &runs[0]);
    reply(&mut agg, &a, said("Found a.", 100));
    echo(&mut agg);
    assert_eq!(
        notices(&agg).len(),
        1,
        "the first result waits for the turn"
    );

    let b = branch_call_id(&agg, &runs[1]);
    reply(&mut agg, &b, said("Found b.", 100));
    let events = echo(&mut agg);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, EventPayload::DecisionDropped(_))),
        "the second result folds into the first notice"
    );
    let held = notices(&agg);
    assert_eq!(held.len(), 1, "one notice holds while the turn runs");
    assert_eq!(held[0].len(), 2, "both results ride one wake-up");
    assert!(held[0][0].contains("Found a.") && held[0][1].contains("Found b."));
    assert!(!agg.view.has_effect(WorkKind::Subagent, "tc-a"));
    assert!(!agg.view.has_effect(WorkKind::Subagent, "tc-b"));

    reply(&mut agg, &busy[0], said("Both are running.", 100));
    while live_decision_kind(&agg).is_some() {
        echo(&mut agg);
    }
    let woke = main_calls(&agg);
    assert_eq!(woke.len(), 1, "the notice wakes the conversation once");
    let prompt = prompt_texts(&agg, &woke[0]);
    let heard = |needle: &str| prompt.iter().filter(|t| t.contains(needle)).count();
    assert_eq!(
        (heard("Found a."), heard("Found b.")),
        (1, 1),
        "got {prompt:?}"
    );
}

#[test]
fn a_script_starts_a_subagent_and_reads_its_answer() {
    let config = AgentConfig {
        codemode: Some(crate::codemode::Language::Javascript),
        ..with_subagents(crate::protocol::SubagentBranch::Head, "researcher")
            .view
            .on(&BranchId::MAIN)
            .config()
            .unwrap()
            .clone()
    };
    let mut agg = create_session_with_config("sess-s", "tenant-a", "user-1", Some(config));
    user_turn(&mut agg, "u1", "check the logs", "turn-1");
    let (d, _) = live_decision(&agg);
    submit_decision(
        &mut agg,
        d,
        vec![node_msg("u1", Role::User, "check the logs")],
        vec![tree_call("c1")],
    );
    let code = serde_json::json!({ "code": "..." }).to_string();
    let mut run = calling(crate::protocol::RUN_CODE, "tc-1");
    run.tool_calls[0].function.arguments = code;
    reply(&mut agg, "c1", run);
    echo(&mut agg);
    assert!(script_work(&agg).is_some());

    let events = step_asks(&mut agg, 0, &[("researcher", r#"{"message":"dig"}"#)]);
    let (decision, asked) = codemode_calls(&events).expect("the step asks about its call");
    let call = asked[0].id.clone();
    assert!(
        matches!(&proposed_for(&agg, &decision).actions[..],
            [DecisionAction::SpawnSubagent { tool_call_id, agent_id, .. }]
                if *tool_call_id == call && agent_id == "researcher"),
        "the engine proposes the spawn"
    );
    echo(&mut agg);
    assert!(script_work(&agg).is_none(), "the script waits on the run");
    let branch = agg.view.spawned(&call).unwrap().session_id.clone();
    echo(&mut agg);

    let asked = branch_call_id(&agg, &branch);
    assert_eq!(
        prompt_texts(&agg, &asked).last().map(String::as_str),
        Some("dig")
    );
    reply(&mut agg, &asked, said("Three causes.", 100));
    while live_decision_kind(&agg).is_some() {
        echo(&mut agg);
    }

    let script = script_work(&agg).expect("the script runs again");
    assert!(script.calls[0].output.contains("Three causes."));
    assert!(
        main_calls(&agg).is_empty(),
        "the script is still the turn's"
    );
    assert!(
        agg.view
            .on(&BranchId::MAIN)
            .transcript()
            .iter()
            .all(|m| m.tool_call_id.as_deref() != Some(call.as_str())),
        "the model does not hear of it"
    );
}

#[test]
fn a_branch_reads_the_files_on_its_own_path() {
    let mut agg = create_session_with_config(
        "sess-b",
        "tenant-a",
        "user-1",
        Some(AgentConfig {
            attachments: Some(crate::attachments::Attachments {
                tools: vec![crate::attachments::Tool::Read],
                ..Default::default()
            }),
            ..agent_config("m1")
        }),
    );
    user_turn(&mut agg, "u1", "summarise the file", "turn-1");
    let file = crate::attachments::Attachment {
        id: "sales.csv".to_string(),
        mime: "text/csv".to_string(),
        size: 42,
        uri: "blob://tenant-a/sales".to_string(),
    };
    let task = DraftMessage {
        content: Some(Content::Parts(vec![
            crate::protocol::StoredContent::Attachment(file.clone()),
        ])),
        ..node_msg("", Role::User, "")
    };
    let (d, _) = live_decision(&agg);
    submit_decision(
        &mut agg,
        d,
        vec![node_msg("u1", Role::User, "summarise the file")],
        vec![
            tree_call("c1"),
            branch_call(
                "t1",
                start("reader", BranchFrom::Head, BranchMode::Detached),
                vec![task],
            ),
        ],
    );
    reply(&mut agg, "t1", calling("attachment_read", "tc-b"));
    echo(&mut agg);
    let call = agg
        .view
        .attachment_call("tc-b")
        .expect("the engine reads this one");
    assert_eq!(
        call.attachments,
        [file],
        "the file arrived on the branch, not the conversation"
    );
}
