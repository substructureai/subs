use std::collections::BTreeMap;

use crate::events::EventPayload;
use crate::prompt_context;
use crate::protocol::{ConnectorTool, DraftMessage, LlmRequest, LlmTool, Message};
use crate::state::At;
use crate::state::View;
use crate::work::WorkKind;

/// A model call as the tree records it: what it asked for, and the tools
/// it was sent.
#[derive(Debug, Clone)]
pub struct Call {
    pub asked: crate::events::LlmCallRequested,
    pub tools: Option<Vec<LlmTool>>,
}

#[derive(Debug, Clone)]
pub struct Placing {
    pub prompt: Vec<Message>,
    pub placed: Vec<prompt_context::Placed>,
}

impl At<'_, '_> {
    pub fn prompt(&self, call: &str) -> Vec<Message> {
        let view: Vec<DraftMessage> = self
            .transcript()
            .into_iter()
            .map(DraftMessage::from)
            .collect();
        let mut prompt: Vec<Message> = match self.config() {
            Some(config) => config.prompt_for(&view),
            None => view,
        }
        .into_iter()
        .enumerate()
        .map(|(i, m)| m.recorded(format!("{call}:{i}")))
        .collect();
        prompt_context::restore(&mut prompt, &self.placed_on_path());
        prompt
    }

    pub fn place(&self, call: &str) -> Placing {
        let mut prompt = self.prompt(call);
        let mut placed = Vec::new();
        let open = prompt_context::Open {
            system: self.system_prefix_open(),
            inline: self.inline_open(),
        };
        prompt_context::merge(
            &mut prompt,
            &mut placed,
            call,
            open,
            prompt_context::owed(*self),
        );
        Placing { prompt, placed }
    }

    pub fn system_prefix_open(&self) -> bool {
        for node in self.up() {
            match &node.fact {
                crate::tree::Fact::Context { .. } => return false,
                crate::tree::Fact::Reset { .. } => break,
                _ => {}
            }
        }
        true
    }

    fn inline_open(&self) -> bool {
        for node in self.up() {
            match &node.fact {
                crate::tree::Fact::Context { .. } => return false,
                crate::tree::Fact::Message { .. } => return true,
                _ => {}
            }
        }
        true
    }

    /// In code mode, the one tool the model gets: `run_code`, declaring the
    /// tools a script calls that are not deferred. It does not change while
    /// the session runs, but for tools that connect later.
    /// The tools a call asking for `asked` is sent from here, and how its
    /// context node records them.
    pub fn tools_for(
        &self,
        asked: Option<Vec<LlmTool>>,
    ) -> (Option<Vec<LlmTool>>, crate::tree::Tools) {
        let tools = match self.run_code() {
            Some(run_code) => Some(vec![run_code]),
            None => merge_tools(asked, &self.connector_tools().tools, &self.locked_tools()),
        };
        let record = self.record(&tools, crate::tree::Fact::tools);
        (tools, record)
    }

    /// `tools` as a context node here records them: a reference to the
    /// nearest one above that holds the same set, or the set.
    pub fn record(
        &self,
        tools: &Option<Vec<LlmTool>>,
        pick: fn(&crate::tree::Fact) -> Option<&crate::tree::Tools>,
    ) -> crate::tree::Tools {
        use crate::tree::Tools;
        let nearest = self
            .up()
            .find_map(|node| Some((node.id().to_string(), pick(&node.fact)?.clone())));
        match nearest {
            Some((_, Tools::As(set))) if self.session().tree.resolve(&set, pick) == *tools => {
                Tools::As(set)
            }
            Some((id, Tools::Set(set))) if set == *tools => Tools::As(id),
            _ => Tools::Set(tools.clone()),
        }
    }

    /// `call`'s context node on this path, placed since it was last asked.
    pub fn context(&self, call: &str) -> Option<crate::tree::NodeRef> {
        self.up()
            .take_while(|node| node.fact.question() != Some((WorkKind::LlmCall, call)))
            .find(|node| {
                matches!(&node.fact, crate::tree::Fact::Context { call: here, .. } if here == call)
            })
    }

    /// What `call` asked for and was sent: its question and its context
    /// node on this path.
    pub fn call(&self, call: &str) -> Option<Call> {
        let node = self.context(call)?;
        let session = self.session();
        let asked = session.at(Some(node.id())).up().find_map(|n| {
            match (n.fact.question(), n.fact.by()) {
                (Some((WorkKind::LlmCall, here)), Some(EventPayload::LlmCallRequested(p)))
                    if here == call =>
                {
                    Some(p.clone())
                }
                _ => None,
            }
        })?;
        Some(Call {
            asked,
            tools: session.tree.tools(node.id()),
        })
    }
}

/// The tools a call sends: those it asked for, then its connections', but
/// those a skill holds back.
fn merge_tools(
    asked: Option<Vec<LlmTool>>,
    connector_tools: &[ConnectorTool],
    locked: &BTreeMap<String, Vec<String>>,
) -> Option<Vec<LlmTool>> {
    let mut sent = asked;
    if !connector_tools.is_empty() {
        let tools = sent.get_or_insert_with(Vec::new);
        for tool in connector_tools {
            if !tools.iter().any(|t| t.name == tool.name) {
                tools.push(tool.to_llm_tool());
            }
        }
    }
    if let Some(tools) = sent.as_mut() {
        tools.retain(|t| !locked.contains_key(&t.name));
    }
    sent
}

pub fn fingerprint(prompt: &[Message], tools: &Option<Vec<crate::protocol::LlmTool>>) -> String {
    let mut hasher = xxhash_rust::xxh3::Xxh3::new();
    for m in prompt {
        let mut m = DraftMessage::from(m.clone());
        m.id = None;
        hasher.update(&serde_json::to_vec(&m).unwrap_or_default());
        hasher.update(b"\n");
    }
    hasher.update(&serde_json::to_vec(tools).unwrap_or_default());
    format!("{:016x}", hasher.digest())
}

impl View {
    /// `id`'s context node: the one it was sent with while it is open, else
    /// the one above its answer or its reply.
    pub fn context_of(&self, id: &str) -> Option<crate::tree::NodeRef> {
        match self.effect(WorkKind::LlmCall, id) {
            Some(effect) => effect.context.clone(),
            None => {
                let from = self
                    .answer(WorkKind::LlmCall, id)
                    .map_or_else(|| id.to_string(), |a| a.id().to_string());
                self.at(Some(&from)).context(id)
            }
        }
    }

    pub fn prompt(&self, id: &str) -> Option<Vec<Message>> {
        let node = match (self.context_of(id), self.effect(WorkKind::LlmCall, id)) {
            (Some(context), _) => Some(context.id().to_string()),
            (None, Some(effect)) => effect.asked_at.clone(),
            (None, None) => return None,
        };
        Some(self.at(node.as_deref()).prompt(id))
    }

    /// The tools a call was sent, or asked for before it was dispatched.
    pub fn call_tools(&self, id: &str) -> Option<Vec<LlmTool>> {
        match (self.context_of(id), self.effect(WorkKind::LlmCall, id)) {
            (Some(context), _) => self.tree.tools(context.id()),
            (None, Some(effect)) => effect.llm()?.spec.tools.clone(),
            (None, None) => None,
        }
    }
}

impl View {
    /// The request the model gets: its prompt, and the tools it was sent.
    pub fn call_request(&self, id: &str) -> Option<LlmRequest> {
        let call = self.llm_call(id)?;
        let mut request = call.spec.to_request(self.prompt(id)?);
        request.tools = self.call_tools(id);
        Some(request)
    }
}
