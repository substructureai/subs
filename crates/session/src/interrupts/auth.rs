use super::InterruptKind;
use crate::connectors::ConnectionPath;
use crate::connectors::{AuthNeed, Requester};
use crate::protocol::{DecisionAction, McpAuthFailure};
use crate::state::At;

pub const PREFIX: &str = "mcp-auth:";

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Authorize {
    pub connection: ConnectionPath,
    pub requester: Requester,
}

pub struct Auth;

impl InterruptKind for Auth {
    fn prefix(&self) -> &'static str {
        PREFIX
    }

    fn on_resolved(&self, tail: &str) -> Vec<DecisionAction> {
        ConnectionPath::parse(tail)
            .map(|path| vec![DecisionAction::SyncConnector { path }])
            .unwrap_or_default()
    }
}

fn interrupt_id(connection: &ConnectionPath) -> String {
    format!("{PREFIX}{connection}")
}

fn needing(at: At) -> Option<(ConnectionPath, AuthNeed)> {
    let state = at.session();
    let config = at.config()?;
    state.servers_for(&config).into_iter().find_map(|server| {
        if server.auth_failure == McpAuthFailure::Degrade {
            return None;
        }
        let need = state.connection(&server.path)?.auth?;
        state
            .open_interrupt(&interrupt_id(&server.path))
            .is_none()
            .then(|| (server.path.clone(), need))
    })
}

pub fn prompt(at: At) -> Option<DecisionAction> {
    let (connection, need) = needing(at)?;

    let authorize = Authorize {
        requester: Requester::of_owner(at.session().owner.as_ref()),
        connection: connection.clone(),
    };

    Some(DecisionAction::Interrupt {
        interrupt_id: Some(interrupt_id(&connection)),
        reason: format!("connection `{connection}` needs authorizing"),
        payload: serde_json::json!({
            "message": ask(&connection, need),
            "authorize": authorize,
            "metadata": { "options": [{
                "label": "Retry",
                "value": { "connection": connection },
            }] },
        }),
    })
}

/// What a person is asked when `connection` needs authorizing.
fn ask(connection: &ConnectionPath, need: AuthNeed) -> String {
    match need {
        AuthNeed::NeverAuthorized => {
            format!("`{connection}` is not authorized yet, so I cannot use it.")
        }
        AuthNeed::Reauthorize => {
            format!("`{connection}` needs to be authorized again. Its access expired.")
        }
        AuthNeed::TokenRejected => format!(
            "`{connection}` rejected its token. An operator must set a new one \
             with `subs auth {connection}`."
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{ConfigUpdated, ConnectorAuthFailed, ConnectorSyncRequested, EventPayload};
    use crate::protocol::InterruptOrigin;
    use crate::protocol::{
        AgentConfig, DecisionAction, Issuer, McpAuthFailure, McpServer, RetryPolicy, SessionOwner,
        Subject,
    };
    use crate::state::BranchId;
    use crate::state::View;
    use crate::state::{ApplyContext, OpenInterrupt};

    fn ctx() -> ApplyContext {
        ApplyContext {
            occurred_at: chrono::Utc::now(),
            sequence: 1,
        }
    }

    fn config(policy: McpAuthFailure) -> AgentConfig {
        AgentConfig {
            model: "m1".to_string(),
            mcp: vec![McpServer {
                id: "sentry".into(),
                tools: None,
                auth_failure: policy,
                tool_sync_failure: Default::default(),
                approve: Default::default(),
            }],
            ..Default::default()
        }
    }

    fn needing_auth(need: AuthNeed, policy: McpAuthFailure) -> View {
        let mut s = View::new("s1".to_string());
        s.owner = Some(SessionOwner {
            tenant_id: "t".to_string(),
            requester: crate::protocol::Requester::new(
                Subject::new(Issuer::new("chat"), "T1:U1"),
                Default::default(),
            ),
            metadata: Default::default(),
        });
        s.apply(
            &EventPayload::ConfigUpdated(ConfigUpdated {
                config: config(policy),
                node: crate::tree::Place {
                    id: uuid::Uuid::now_v7().to_string(),
                    parent_id: None,
                    branch: None,
                    aside: false,
                    turn: None,
                },
            }),
            &ctx(),
        );
        s.apply(
            &EventPayload::ConnectorSyncRequested(ConnectorSyncRequested {
                node: None,
                path: ConnectionPath::Mcp("sentry".into()),
                attempt: 0,
                retry: RetryPolicy::no_retry(),
            }),
            &ctx(),
        );
        s.apply(
            &EventPayload::ConnectorAuthFailed(ConnectorAuthFailed {
                path: ConnectionPath::Mcp("sentry".into()),
                auth: need,
            }),
            &ctx(),
        );
        s
    }

    #[test]
    fn a_connection_that_needs_a_person_is_asked_about_by_name() {
        let action = prompt(
            needing_auth(AuthNeed::Reauthorize, McpAuthFailure::Interrupt).on(&BranchId::MAIN),
        )
        .expect("it asks");
        let DecisionAction::Interrupt {
            interrupt_id,
            payload,
            ..
        } = action
        else {
            panic!("expected an interrupt");
        };
        assert_eq!(interrupt_id.as_deref(), Some("mcp-auth:mcp.sentry"));
        let message = payload["message"].as_str().expect("a message");
        assert!(message.contains("authorized again"), "got {message}");
        assert_eq!(payload["authorize"]["connection"], "mcp.sentry");
        assert_eq!(payload["metadata"]["options"][0]["label"], "Retry");
    }

    #[test]
    fn a_rejected_token_names_the_command_an_operator_runs() {
        let action = prompt(
            needing_auth(AuthNeed::TokenRejected, McpAuthFailure::Interrupt).on(&BranchId::MAIN),
        )
        .expect("it asks");
        let DecisionAction::Interrupt { payload, .. } = action else {
            panic!("expected an interrupt");
        };
        let message = payload["message"].as_str().expect("a message");
        assert!(message.contains("subs auth mcp.sentry"), "got {message}");
    }

    #[test]
    fn a_connection_configured_to_degrade_is_never_asked_about() {
        assert!(prompt(
            needing_auth(AuthNeed::Reauthorize, McpAuthFailure::Degrade).on(&BranchId::MAIN)
        )
        .is_none());
    }

    #[test]
    fn a_connection_already_asked_about_is_not_asked_about_again() {
        let mut state = needing_auth(AuthNeed::Reauthorize, McpAuthFailure::Interrupt);
        state.put_interrupt(OpenInterrupt {
            interrupt_id: interrupt_id(&ConnectionPath::Mcp("sentry".into())),
            origin: InterruptOrigin::Frontend,
            reason: "hold".to_string(),
            payload: serde_json::Value::Null,
            anchor: None,
            branch: BranchId::MAIN,
        });
        assert!(prompt(state.on(&BranchId::MAIN)).is_none());
    }

    #[test]
    fn a_session_with_nothing_wrong_is_not_asked_about() {
        assert!(prompt(View::new("s1".to_string()).on(&BranchId::MAIN)).is_none());
    }
}
