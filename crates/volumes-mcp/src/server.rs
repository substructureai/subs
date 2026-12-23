use rmcp::model::{
    CallToolRequestParams, CallToolResponse, ContentBlock, Implementation, ListToolsResult,
    PaginatedRequestParams, ServerCapabilities, ServerInfo,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData, ServerHandler};
use schemars::JsonSchema;
use serde::Deserialize;
use substructure_volumes::Audience;
use substructure_volumes_mcp::{ABOUT, Asked, Failed, Opened, answered, call, tool, tools};

use crate::local::Local;
use crate::pages;

/// Serves the tools on the volumes of this machine, and one to publish.
pub struct Server {
    local: Local,
}

impl Server {
    pub fn new(local: Local) -> Self {
        Self { local }
    }
}

#[derive(Deserialize, JsonSchema)]
struct Publish {
    /// The volume the files are in. Your own files if left out.
    volume: Option<String>,
    /// The snapshot or branch to publish.
    r#ref: String,
    /// The file or folder to publish. A folder opens as its index.html.
    path: String,
    /// The page's title. The file's or folder's name if left out.
    title: Option<String>,
    /// Who can already open the page: needed only to update one that anyone with the link can
    /// open. It does not change who can.
    #[serde(default)]
    audience: Who,
}

#[derive(Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum Who {
    #[default]
    Private,
    Link,
}

impl Asked<Local> for Publish {
    const NAME: &str = "file_publish";
    const ABOUT: &str = "Publish a file or folder as a web page, or update the page it was \
        published as, whose link stays the same. It shows a copy: later edits do not show until \
        they are published. A new page is private, and only the person can share it.";
    const READS: bool = false;

    fn on(&self) -> (Option<&str>, Vec<&str>) {
        (self.volume.as_deref(), vec![&self.r#ref])
    }

    async fn answer(self, local: &Local, on: &Opened) -> Result<Vec<ContentBlock>, Failed> {
        let (audience, seen) = match self.audience {
            Who::Private => (Audience::Private, "It is private to the person"),
            Who::Link => (Audience::Link, "Anyone with the link can open it"),
        };
        let (at, title) = (&self.r#ref, self.title.as_deref());
        let page = on
            .all
            .publish(&on.caller, &on.volume, at, &self.path, title, audience)
            .await?;
        let (title, url) = (&page.title, pages::url(&page, local.port));
        Ok(vec![ContentBlock::text(format!(
            "Published {title:?} at {url}\n{seen}. It opens on this computer while `files pages` \
             runs."
        ))])
    }
}

impl ServerHandler for Server {
    fn get_info(&self) -> ServerInfo {
        let info = ServerInfo::new(ServerCapabilities::builder().enable_tools().build());
        let name = Implementation::new("files", env!("CARGO_PKG_VERSION"));
        let about = format!(
            "{ABOUT} They are not the files on this computer: they are kept between \
             conversations, and shared with the person's other agents. What is at main is what \
             all of them see first, so merge an edit into main when it is done."
        );
        info.with_server_info(name).with_instructions(about)
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let mut tools = tools::<Local>();
        tools.push(tool::<Local, Publish>());
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        asked: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        if let Some(client) = context.client_info() {
            let known = self.local.is(&client.name).await;
            known.map_err(|error| ErrorData::internal_error(error.to_string(), None))?;
        }
        let arguments = asked.arguments.unwrap_or_default();
        if asked.name == Publish::NAME {
            return Ok(answered::<Local, Publish>(&self.local, arguments)
                .await
                .into());
        }
        let answered = call(&self.local, &asked.name, arguments).await;
        let none = || ErrorData::invalid_params(format!("no tool is named {}", asked.name), None);
        Ok(answered.ok_or_else(none)?.into())
    }
}
