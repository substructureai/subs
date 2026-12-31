---
title: Files
group: Building agents
---

A file is stored once, as a **blob**, and messages refer to it by its hash. The
log holds no file's bytes.

Each session also has a **volume**: files with history, which the model reads,
searches and edits with the file tools. An agent can use other volumes too, such
as one with a repository's code.

## Sending a file

Upload the bytes, then send a message that uses them:

```sh
curl localhost:4000/blobs --data-binary @orders.csv
# {"hash": "2cf24d…", "size": 52311}
```

```json
{"content": [
  {"type": "text", "text": "Remove the test orders."},
  {"type": "blob", "hash": "2cf24d…", "size": 52311, "mime": "text/csv", "name": "orders.csv"}
]}
```

`mime` is the client's word for what the bytes are. A blob is at most
`max_blob`, 32 MB unless set. Each tenant reads only its own blobs.

The file is saved in the session's volume as `attachments/orders.csv`. A second
`orders.csv` in the same message becomes `orders-2.csv`. The message keeps the
file, and a line after it says where it is:

```
The file above is attachments/orders.csv, at ref 4f0b8d31.
```

Files a tool returns go under `results/` instead, named after the tool.

| Setting | Default | |
|---|---|---|
| `attachments_dir` | `attachments` | Where a user's files are saved. |
| `results_dir` | `results` | Where a tool's files, and its long results, are saved. |

## What the model is sent

The default worker sends a file whole only if:

- it is an image or PDF the model takes, within the model's size limit, and its
  first bytes match its type; or
- it is text, at most `max_attachment_in_context` bytes: a tenth of the model's
  context, at about 4 bytes a token, unless set.

Any other file stays in the message, not shown, and the line after it says what
it is:

```
attachments/orders.csv (text/csv, 120412 bytes, 1403 lines), at ref 4f0b8d31, is not shown. Read it with file_read.
attachments/shot.png (image/png, 229748 bytes), at ref 4f0b8d31, is not shown: this model does not support image input. Inform the user.
```

A file is text if it is valid UTF-8 with no null bytes, whatever its `mime`.

## Big tool results

A tool result's text over `max_result_in_context` bytes, by default the same
tenth, is kept as a file under `results/` and named the same way, so one big
result does not fill the context. A user's own text is never named.

Separately, any text part over `max_text_part`, 16 KB unless set, is stored as a
blob rather than in the log. This changes nothing the model is sent.

## Refs

A **snapshot** is a volume's files at one moment. Its id is 8 characters, and
its files never change. A **branch** is a name for a snapshot, which can move to
another. Every volume has `main`.

A **ref** is either one. Each file tool takes the `ref` to work at:

```json
{"ref": "4f0b8d31", "edits": [
  {"path": "attachments/orders.csv", "old_text": "test-1,10\n", "new_text": ""}
]}
```

An edit makes a new snapshot and moves no branch. Its result gives the new ref,
which the model uses from then on:

```json
{"changed": ["attachments/orders.csv (text/csv, 52301 bytes, 611 lines)"], "ref": "b81c02ea"}
```

So the conversation itself says which files it is at, and nothing else keeps
track:

- **A fork or a reset** goes on from the refs its messages have.
- **A subagent** gets a ref in its task, and gives the new one in its answer.
  Both have the session's volume. Two that edit from one ref make two
  snapshots, which `file_merge` brings together.
- **Compaction** asks for the latest ref of each volume in the summary.
- **Attachments and long results** are each a snapshot of their own, from `main`.
  `file_copy` with `from_ref` brings a file from one into another.

## The file tools

Every agent has these tools, as if from an MCP server named `files`:

| Tool | Input | Answer |
|---|---|---|
| `file_list` | `ref`, `path?`, `glob?` | A directory's entries, one a line; with `glob`, the files below it that match, such as `**/*.csv`. |
| `file_read` | `ref`, `path`, `offset?`, `limit?` | The text, exactly, an image or a PDF. `offset` and `limit` count lines, or a PDF's pages. At most 2,000 lines, and 50 KB or `max_result_in_context`; a note says where to read on. |
| `Grep` | `ref`, `pattern`, `path?`, `glob?`, `output_mode?`, `-A?`, `-B?`, `-C?`, `-i?`, `multiline?`, `head_limit?`, `offset?` | Searches text files as ripgrep does, and answers as it does: `path:line:text`. |
| `file_history` | `ref`, `path?` | The changes that led to `ref`, each with its own ref. |
| `file_diff` | `from`, `to`, `path?` | What changed between two refs, as a unified diff. |
| `file_write` | `ref`, `files` | Writes text files, each a `path` and `text`. |
| `file_edit` | `ref`, `edits` | Replaces text in one or more files. Each `old_text` must match exactly once unless `replace_all`. If one fails, nothing changes. |
| `file_copy` | `ref`, `from`, `to?`, `from_ref?`, `from_volume?` | Copies a file or directory, also from another ref or volume. |
| `file_delete` | `ref`, `paths` | Deletes files or directories. The snapshots before keep them. |
| `file_merge` | `from`, `into` | Brings the changes of one ref into another, and says which files conflict. |
| `file_send` | `ref`, `path` | Sends a file to the person. Only with `send_files = true`. |

Each also takes `volume`, the name of another volume. Without it, a tool works on
the session's own, whose name is the session's id. An agent or client that can
[read a session](./95-toolsets.md#sessions) can also read the volume of that name,
but not change it.

Each call is a call on the log like any MCP tool's: kind `mcp`, server `files`.
subs also makes `file_save` calls there, which save attachments and long
results. The model does not ask for those, so they have no `tool_call_id`. A
worker that asks a person before a tool runs should let them through. The file
tools' `annotations` say that none is destructive.

In code mode a script calls the same tools, and keeps a ref in a variable:

```js
const { files } = tools;
const text = await files.file_read({ ref: "4f0b8d31", path: "attachments/orders.csv" });
const rows = text.split("\n").filter((row) => !row.startsWith("test-"));
const { ref } = await files.file_write({
  ref: "4f0b8d31",
  files: [{ path: "attachments/orders.csv", text: rows.join("\n") }],
});
return ref;
```

A script reads at most 1 MB at once, and more is an error, so it never works on
part of a file without knowing. As for any tool, text that is JSON is parsed.

## Volumes from outside

An agent can use files kept elsewhere, such as a repository's code. Name the
volume, give the URL of a gzipped tarball with `{ref}` in it, and name it in the
agent:

```toml
[volume.shop]
url = "https://api.github.com/repos/acme/shop/tarball/{ref}"
bearer_token = { env = "GITHUB_TOKEN" }
description = "The shop: a Rails app, and its mobile app in mobile/."

[agent.support]
volumes = ["shop"]
```

Its model reads `{"volume": "shop", "ref": "main"}`. The ref goes into the URL, so
it can be any branch, tag or commit the server knows. subs downloads it the first
time it is used. Each ref read is a branch of the volume.

subs looks at a ref again when it is used and a minute has passed. It sends the
`ETag` it was last given, so a ref that did not change costs one small request.
If the server can't be reached, sessions keep the last copy.

The model can edit these files as it does its own: an edit makes a snapshot in
subs and changes nothing at the URL. Every session of the tenant whose config
names the volume can read those snapshots.

- The files are those in the tarball's one top folder, as GitHub, GitLab and
  `git archive` make them.
- `file_history` names the folder, which has the commit in a tarball from GitHub.
- Links are left out, and so are files over 8 MB. A tarball is at most 128 MB, and
  512 MB unpacked.
- A git submodule is not in its parent's tarball. Give it a volume of its own.
- The keys go to the URL's own host. They are not sent on to a host it redirects
  to.

For a private GitHub repository, use a fine-grained token with read-only access to
its contents.

## How files are kept

A session's volume is made when it is first used, and belongs to the session's
owner. Unchanged files are shared between snapshots, not copied.

After a crash, a call that runs again may make its snapshot again. Nothing refers
to the first.

Files are in their own SQLite file, beside `database` and named after it:
`sessions.files.db` for `sessions.db`. Back up both.

This is the `substructure-volumes` crate, which knows nothing of sessions or
agents. Its tools are in `substructure-volumes-mcp`, which is also a program,
`files`, that serves them over MCP to any agent.

## Reading a file

`GET /blobs/{hash}` gives the bytes of a file a message names, as a download. A
worker or executor reads what a user sent this way. Files the model wrote or
edited are in the session's volume, which has no HTTP API yet: the model gives
one to the person with `file_send`.

## Sending a file

Set `send_files = true` on an agent whose client shows files. Its model gets
`file_send`. The call closes with a list of parts, the file among them:

```json
{"type": "blob", "hash": "…", "size": 1204, "mime": "text/csv", "name": "orders.csv", "shown": false}
```

The client reads it with `GET /blobs/{hash}`. It is the file as it was at that
ref, whatever changes later. The model is not shown it.
