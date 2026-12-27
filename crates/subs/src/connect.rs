use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use serde_json::{Map, Value};

use crate::Config;
use crate::api::{Api, answered};

/// How often it asks whether the sign-in is done.
const POLL: Duration = Duration::from_secs(1);

/// Signs owner `owner` in to server `name` through the subs at the
/// config's `public_url`, with its `api_key` from `env`, once the person
/// opens the link `show` is given. Reads nothing else of the config. Says
/// who it signed in as, or why it could not.
pub async fn connect(
    config: &Config,
    env: impl Fn(&str) -> Option<String>,
    owner: &str,
    name: &str,
    show: impl FnOnce(&str),
) -> Result<String> {
    if config.public_url.is_none() {
        bail!("subs connect needs the config's public_url, where it signs in through subs");
    }
    let api = Api::of(config, env)?;
    let connection = async || {
        let answer = api
            .get(&["connections"], &[("owner", owner)])
            .send()
            .await?;
        let mut connections: Map<String, Value> = answered(answer).await?.json().await?;
        connections
            .remove(name)
            .ok_or_else(|| anyhow!("no mcp server is named {name}"))
    };
    let before = connection().await?;
    let link = match (&before["auth"], before["connect"].as_str()) {
        (auth, Some(link)) if auth == "oauth" => link,
        _ => bail!("server {name} takes no sign-in"),
    };
    show(link);
    loop {
        tokio::time::sleep(POLL).await;
        let connection = connection().await?;
        if connection.get("connected_at") == before.get("connected_at") {
            let failed = connection.get("failed_sign_in");
            if let Some(failed) =
                failed.filter(|failed| failed["at"] != before["failed_sign_in"]["at"])
            {
                let error = failed["error"].as_str().unwrap_or_default();
                bail!("could not sign in to {name}: {error}");
            }
            continue;
        }
        let account = &connection["account"];
        let who = ["email", "name", "id"]
            .iter()
            .find_map(|field| account[field].as_str());
        return Ok(match who {
            Some(who) => format!("Signed in to {name} as {who}."),
            None => format!("Signed in to {name}."),
        });
    }
}
