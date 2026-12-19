use std::collections::HashMap;

use serde_json::{Map, Value, json};
use substructure::{Action, BRANCH, BranchName};

use crate::config::merge_patch;
use crate::error::say;
use crate::units::strict;
use crate::{Catalog, Config};

/// The worker of a branch whose config names none.
pub const DEFAULT: &str = "default";

/// `actions` as they enter a session of `tenant`: each call or send of
/// kind `branch` with its body [`expand`]ed, and each empty root forked
/// for one with the `worker` its config names, if it names one.
pub async fn enter(
    catalog: &dyn Catalog,
    tenant: &str,
    mut actions: Vec<Action>,
) -> Result<Vec<Action>, String> {
    let mut workers = HashMap::<BranchName, String>::new();
    for action in &mut actions {
        if let Action::Call(call) | Action::Send(call) = action
            && call.kind == BRANCH
        {
            call.body = expand(catalog, tenant, call.body.take()).await?;
            if let Some(worker) = call.body["config"]["worker"].as_str() {
                workers.insert(call.branch.clone(), worker.to_owned());
            }
        }
    }
    for action in &mut actions {
        if let Action::Fork(fork) = action
            && fork.tip.is_none()
            && let Some(worker) = workers.get(&fork.branch)
        {
            fork.worker = worker.clone();
        }
    }
    Ok(actions)
}

/// `request` as it enters a session: its `agent`, a preset's name, and
/// its `config`, a patch, made one patch: the preset's fields, then
/// `config` over them, a whole config when it names a preset; then, if it
/// names a model, that model's profile as `limits`, but its price, and
/// unless given, `max_tokens` as the model's most. Any other request is
/// as it was.
///
/// Refused if the preset is unknown, `config` is not an object or has a
/// field a config does not, or `limits`, or names one of `llm` and
/// `model` without the other, or a preset's config is not a config.
pub async fn expand(catalog: &dyn Catalog, tenant: &str, request: Value) -> Result<Value, String> {
    let Value::Object(mut request) = request else {
        return Ok(request);
    };
    let agent = request.remove("agent");
    let config = request.remove("config");
    if agent.is_none() && config.is_none() {
        return Ok(Value::Object(request));
    }
    let config = match config {
        Some(config @ Value::Object(_)) => config,
        Some(_) => return Err("a config is an object".into()),
        None => json!({}),
    };
    if let Some(field) = Config::unknown_field(&config) {
        return Err(format!("a config has no field {field}"));
    }
    if config.get("limits").is_some() {
        return Err("limits are the model's, read with it".into());
    }
    let patch = match &agent {
        Some(Value::String(name)) => {
            let preset = catalog.agent(tenant, name).await?;
            let preset = preset.ok_or_else(|| format!("no agent is named {name}"))?;
            let mut preset = serde_json::to_value(preset).map_err(say)?;
            merge_patch(&mut preset, &config);
            preset
        }
        Some(_) => return Err("an agent is a preset's name".into()),
        None => config,
    };
    let Value::Object(mut patch) = patch else {
        return Err("a config is an object".into());
    };
    if let Some(compaction) = patch.get("compaction") {
        compacts(compaction)?;
    }
    model(catalog, tenant, &mut patch).await?;
    let mut patch = Value::Object(patch);
    if agent.is_some() {
        let config: Config = strict(&patch).map_err(|error| format!("config: {error}"))?;
        patch = serde_json::to_value(config).map_err(say)?;
    }
    request.insert("config".into(), patch);
    Ok(Value::Object(request))
}

/// Refused if `compaction` is not a patch a compaction's request can
/// enter with: an object of a config's fields, but `limits`, that names
/// both or neither of `llm` and `model`.
fn compacts(compaction: &Value) -> Result<(), String> {
    if !compaction.is_object() {
        return Err("a compaction is a config's patch".into());
    }
    if let Some(field) = Config::unknown_field(compaction) {
        return Err(format!("a compaction has no field {field}"));
    }
    if compaction.get("limits").is_some() {
        return Err("limits are the model's, read with it".into());
    }
    if compaction.get("llm").is_some() != compaction.get("model").is_some() {
        return Err("a compaction that names llm or model names both".into());
    }
    Ok(())
}

/// Gives `patch` the `limits` and `max_tokens` of the model it names.
async fn model(
    catalog: &dyn Catalog,
    tenant: &str,
    patch: &mut Map<String, Value>,
) -> Result<(), String> {
    let (llm, model) = match (patch.get("llm"), patch.get("model")) {
        (None, None) => return Ok(()),
        (Some(Value::String(llm)), Some(Value::String(model))) => (llm, model),
        (Some(_), Some(_)) => return Err("llm and model are names".into()),
        _ => return Err("a config that names llm or model names both".into()),
    };
    let mut limits = catalog.model(tenant, llm, model).await?;
    limits.price = None;
    if patch.get("max_tokens").is_none_or(Value::is_null) {
        patch.insert("max_tokens".into(), json!(limits.max_output));
    }
    patch.insert("limits".into(), serde_json::to_value(limits).map_err(say)?);
    Ok(())
}
