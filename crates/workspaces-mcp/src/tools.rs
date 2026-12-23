use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerInfo};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ServerHandler, schemars, tool, tool_handler, tool_router};
use serde::Deserialize;
use substructure_files::{Entry, Grep, Show, as_text, slice};
use substructure_workspaces::{Audience, Change, Edit, Error, Metadata, Version};

use crate::local::{Local, Opened};
use crate::pages;

/// The most entries one `file_list` lists.
const LISTED: usize = 1000;

/// The most lines and bytes one `file_read` gives.
const LINES: u64 = 2000;
const BYTES: u64 = 50_000;

/// The largest image shown, in bytes.
const IMAGE: u64 = 4 << 20;

/// The images a model can be shown.
const IMAGES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];

/// The most versions one `file_history` lists.
const VERSIONS: usize = 50;

const ABOUT: &str = "Files that are kept between conversations and shared with the person's \
    other agents. They are not the files on this computer. Every change makes a new version, and \
    any old version can be read or restored.";

#[derive(Clone)]
pub struct Tools {
    local: Arc<Local>,
    /// The port pages are at.
    port: u16,
    tool_router: ToolRouter<Self>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct List {
    /// The folder to list. The top one if left out.
    path: Option<String>,
    /// Which files, such as "*.csv" or "**/*.md": `*` matches within a name, and `**` across
    /// folders.
    glob: Option<String>,
    /// As it was at this version. The latest if left out.
    version: Option<u64>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct Read {
    /// The file's path, such as notes/plan.md.
    path: String,
    /// The first line to read, from 1.
    start_line: Option<u64>,
    /// The last line to read.
    end_line: Option<u64>,
    /// As it was at this version. The latest if left out.
    version: Option<u64>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct Search {
    /// The regular expression to search for, in ripgrep's syntax.
    pattern: String,
    /// The file or folder to search. Everything if left out.
    path: Option<String>,
    /// Which files, such as "*.ts", "*.{js,tsx}" or "src/**".
    glob: Option<String>,
    /// "content" shows the lines that match, "files_with_matches" the paths of the files, and
    /// "count" how many lines match in each. "content" if left out.
    #[serde(default)]
    output_mode: Output,
    /// Lines to show before each match.
    #[serde(rename = "-B")]
    before: Option<u64>,
    /// Lines to show after each match.
    #[serde(rename = "-A")]
    after: Option<u64>,
    /// Lines to show before and after each match.
    #[serde(rename = "-C")]
    context: Option<u64>,
    /// Ignore case.
    #[serde(rename = "-i", default)]
    ignore_case: bool,
    /// Let a match span lines, where `.` matches line breaks too.
    #[serde(default)]
    multiline: bool,
    /// The most lines of output. 250 if left out, and 0 for no limit.
    head_limit: Option<usize>,
    /// How many lines of output to leave out first.
    #[serde(default)]
    offset: usize,
    /// As it was at this version. The latest if left out.
    version: Option<u64>,
}

#[derive(Clone, Copy, Default, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Output {
    #[default]
    Content,
    FilesWithMatches,
    Count,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct Write {
    /// The file's path. Its folders are made.
    path: String,
    /// The file's whole text.
    text: String,
    /// To replace a file, the version you read it at. Leave out for a new file.
    if_version: Option<u64>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct EditFile {
    /// The file's path.
    path: String,
    /// The replacements, made in order: all of them, or none if one fails.
    edits: Vec<Replace>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct Replace {
    /// The text to replace, exactly as it is in the file. It must be there once, unless
    /// replace_all is set.
    old_text: String,
    /// The text to put in its place.
    new_text: String,
    /// Replace every match.
    #[serde(default)]
    replace_all: bool,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct Copy {
    /// The file or folder to copy.
    from: String,
    /// Where the copy goes, in place of what is there. The same path if left out.
    to: Option<String>,
    /// Copy it as it was at this version. The latest if left out.
    from_version: Option<u64>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct Delete {
    /// The file or folder to delete.
    path: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct History {
    /// The file or folder. Every file if left out.
    path: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct Publish {
    /// The file or folder to publish. A folder opens as its index.html.
    path: String,
    /// The page's title. The file's or folder's name if left out.
    title: Option<String>,
    /// Who can already open the page: needed only to update one that anyone with the link can
    /// open. It does not change who can.
    #[serde(default)]
    audience: Who,
}

#[derive(Clone, Copy, Default, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
enum Who {
    #[default]
    Private,
    Link,
}

/// What a tool answers, or why it did not.
type Answer = Result<Vec<ContentBlock>, String>;

type Context = RequestContext<RoleServer>;

#[tool_router]
impl Tools {
    pub fn new(local: Local, port: u16) -> Self {
        Self {
            local: Arc::new(local),
            port,
            tool_router: Self::tool_router(),
        }
    }

    /// List a folder, or with glob, the files below it whose paths match.
    #[tool(annotations(read_only_hint = true, open_world_hint = false))]
    async fn file_list(
        &self,
        Parameters(list): Parameters<List>,
        context: Context,
    ) -> CallToolResult {
        said(self.list(list, context).await)
    }

    /// Read a text file, or some of its lines, or look at an image. It says which version it read.
    #[tool(annotations(read_only_hint = true, open_world_hint = false))]
    async fn file_read(
        &self,
        Parameters(read): Parameters<Read>,
        context: Context,
    ) -> CallToolResult {
        said(self.read(read, context).await)
    }

    /// Search the text of files with a regular expression, as ripgrep does.
    #[tool(
        name = "Grep",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn grep(
        &self,
        Parameters(search): Parameters<Search>,
        context: Context,
    ) -> CallToolResult {
        said(self.search(search, context).await)
    }

    /// Write a text file. To replace a file that exists, read it first and give the version you
    /// read as if_version.
    #[tool(annotations(destructive_hint = false, open_world_hint = false))]
    async fn file_write(
        &self,
        Parameters(write): Parameters<Write>,
        context: Context,
    ) -> CallToolResult {
        let change = Change::Write {
            path: write.path,
            bytes: write.text.into_bytes(),
            mime: None,
            if_version: write.if_version,
        };
        said(self.change(change, "Wrote", context).await)
    }

    /// Replace text in a text file.
    #[tool(annotations(destructive_hint = false, open_world_hint = false))]
    async fn file_edit(
        &self,
        Parameters(edit): Parameters<EditFile>,
        context: Context,
    ) -> CallToolResult {
        let edits = edit.edits.into_iter().map(|edit| Edit {
            old: edit.old_text,
            new: edit.new_text,
            all: edit.replace_all,
        });
        let change = Change::Edit {
            path: edit.path,
            edits: edits.collect(),
        };
        said(self.change(change, "Edited", context).await)
    }

    /// Copy a file or folder. With from_version it copies the old one: leave out to, and it is
    /// restored.
    #[tool(annotations(destructive_hint = false, open_world_hint = false))]
    async fn file_copy(
        &self,
        Parameters(copy): Parameters<Copy>,
        context: Context,
    ) -> CallToolResult {
        if copy.to.is_none() && copy.from_version.is_none() {
            return said(Err("give to, from_version, or both".into()));
        }
        let change = Change::Copy {
            to: copy.to.unwrap_or_else(|| copy.from.clone()),
            from: copy.from,
            version: copy.from_version,
        };
        said(self.change(change, "Copied to", context).await)
    }

    /// Delete a file or folder. The versions before still have it.
    #[tool(annotations(destructive_hint = false, open_world_hint = false))]
    async fn file_delete(
        &self,
        Parameters(Delete { path }): Parameters<Delete>,
        context: Context,
    ) -> CallToolResult {
        said(
            self.change(Change::Delete { path }, "Deleted", context)
                .await,
        )
    }

    /// Publish a file or folder as a web page, or update the page it was published as, whose link
    /// stays the same. It shows a copy: later changes to the files do not show until they are
    /// published again. A new page is private, and only the person can share it.
    #[tool(annotations(destructive_hint = false, open_world_hint = true))]
    async fn file_publish(
        &self,
        Parameters(publish): Parameters<Publish>,
        context: Context,
    ) -> CallToolResult {
        said(self.publish(publish, context).await)
    }

    /// List the changes to a file or folder, latest first, each with its version and who made it.
    #[tool(annotations(read_only_hint = true, open_world_hint = false))]
    async fn file_history(
        &self,
        Parameters(history): Parameters<History>,
        context: Context,
    ) -> CallToolResult {
        said(self.history(history, context).await)
    }
}

impl Tools {
    async fn open(&self, context: &Context) -> Result<&Opened, String> {
        let client = context.client_info();
        let client = client.map_or_else(|| "an agent".to_owned(), |client| client.name);
        self.local.open(&client).await.map_err(say)
    }

    async fn list(&self, list: List, context: Context) -> Answer {
        let Opened { agent, workspace } = self.open(&context).await?;
        let path = list.path.unwrap_or_default();
        let glob = list.glob.as_deref();
        let all = &self.local.all;
        let listed = all.files_in(agent, workspace, &path, glob, list.version);
        let listed = listed.await.map_err(say)?;
        let under = |name: &str| match path.trim_matches('/') {
            "" | "." => name.to_owned(),
            dir => format!("{dir}/{name}"),
        };
        let lines = listed.iter().take(LISTED);
        let mut lines: Vec<String> = lines
            .map(|(name, entry)| entry.described(&under(name)))
            .collect();
        match listed.len() {
            0 => lines.push("No files.".into()),
            total if total > LISTED => lines.push(format!(
                "[The first {LISTED} of {total}. List a folder below, or use a glob.]"
            )),
            _ => {}
        }
        text(lines.join("\n"))
    }

    async fn read(&self, read: Read, context: Context) -> Answer {
        let Opened { agent, workspace } = self.open(&context).await?;
        let path = &read.path;
        let found = self.local.all.read(agent, workspace, path, read.version);
        let found = found.await.map_err(say)?;
        let (entry, version) = (found.entry, found.version);
        let Some(whole) = as_text(&found.bytes) else {
            return image(path, &entry, &found.bytes, version);
        };
        let from = read.start_line.unwrap_or(1);
        let read = slice(whole, from, read.end_line, Some(LINES), Some(BYTES));
        let read = read.map_err(|error| say(error.into()))?;
        let about = match read.total {
            0 => format!("[{path} at version {version} is empty.]"),
            total if read.is_whole() => {
                format!("[{path} at version {version}. That is all {total} lines.]")
            }
            total => format!(
                "[{path} at version {version}. Lines {}-{} of {total}.]",
                read.from, read.to
            ),
        };
        let shown = (read.total > 0).then(|| ContentBlock::text(read.text));
        Ok(shown
            .into_iter()
            .chain([ContentBlock::text(about)])
            .collect())
    }

    async fn search(&self, search: Search, context: Context) -> Answer {
        let Opened { agent, workspace } = self.open(&context).await?;
        let around = search.context.unwrap_or(0);
        let grep = Grep {
            pattern: search.pattern,
            path: search.path.unwrap_or_default(),
            glob: search.glob,
            ignore_case: search.ignore_case,
            multiline: search.multiline,
            show: match search.output_mode {
                Output::Content => Show::Lines {
                    before: search.before.unwrap_or(around),
                    after: search.after.unwrap_or(around),
                },
                Output::FilesWithMatches => Show::Files,
                Output::Count => Show::Counts,
            },
            skip: search.offset,
            most: Grep::most(search.head_limit),
        };
        let all = &self.local.all;
        let found = all.grep(agent, workspace, grep.clone(), search.version);
        text(found.await.map_err(say)?.said(&grep, BYTES as usize))
    }

    /// Makes `change`, which `did` says was done.
    async fn change(&self, change: Change, did: &str, context: Context) -> Answer {
        let Opened { agent, workspace } = self.open(&context).await?;
        let all = &self.local.all;
        let changed = all.change(agent, workspace, change, Metadata::default(), None);
        let changed = changed.await.map_err(say)?;
        let path = match changed.path.as_str() {
            "" => "everything",
            path => path,
        };
        let what = match &changed.entry {
            Some(entry) => entry.described(path),
            None => path.to_owned(),
        };
        text(format!("{did} {what}. Now at version {}.", changed.version))
    }

    async fn publish(&self, publish: Publish, context: Context) -> Answer {
        let Opened { agent, workspace } = self.open(&context).await?;
        let (audience, seen) = match publish.audience {
            Who::Private => (Audience::Private, "It is private to the person"),
            Who::Link => (Audience::Link, "Anyone with the link can open it"),
        };
        let (path, title) = (&publish.path, publish.title.as_deref());
        let published = self
            .local
            .all
            .publish(agent, workspace, path, title, audience);
        let page = published.await.map_err(say)?;
        let (title, version, url) = (&page.title, page.version, pages::url(&page, self.port));
        text(format!(
            "Published {title:?}, version {version}, at {url}\n{seen}. It opens on this computer \
             while `files pages` runs."
        ))
    }

    async fn history(&self, history: History, context: Context) -> Answer {
        let Opened { agent, workspace } = self.open(&context).await?;
        let path = history.path.unwrap_or_default();
        let versions = self
            .local
            .all
            .history(agent, workspace, &path, None, VERSIONS + 1);
        let versions = versions.await.map_err(say)?;
        let mut lines: Vec<String> = versions
            .iter()
            .take(VERSIONS)
            .map(Version::to_string)
            .collect();
        match versions.len() {
            0 => lines.push("No changes.".into()),
            some if some > VERSIONS => lines.push("[Older ones are left out.]".into()),
            _ => {}
        }
        text(lines.join("\n"))
    }
}

/// An image, for a model to look at.
fn image(path: &str, entry: &Entry, bytes: &[u8], version: u64) -> Answer {
    let about = format!("{} at version {version}", entry.described(path));
    let mime = entry.mime.as_deref();
    match mime.filter(|mime| IMAGES.contains(mime)) {
        Some(mime) if entry.size <= IMAGE => Ok(vec![
            ContentBlock::image(STANDARD.encode(bytes), mime),
            ContentBlock::text(format!("[{about}.]")),
        ]),
        Some(_) => Err(format!("{about} is too large to show")),
        None => Err(format!(
            "{about} is not text, or an image that can be shown"
        )),
    }
}

fn text(text: String) -> Answer {
    Ok(vec![ContentBlock::text(text)])
}

fn said(answer: Answer) -> CallToolResult {
    match answer {
        Ok(content) => CallToolResult::success(content),
        Err(reason) => CallToolResult::error(vec![ContentBlock::text(reason)]),
    }
}

/// What the model is told of `error`.
fn say(error: Error) -> String {
    error.to_string()
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Tools {
    fn get_info(&self) -> ServerInfo {
        let info = ServerInfo::new(ServerCapabilities::builder().enable_tools().build());
        let name = Implementation::new("files", env!("CARGO_PKG_VERSION"));
        info.with_server_info(name).with_instructions(ABOUT)
    }
}
