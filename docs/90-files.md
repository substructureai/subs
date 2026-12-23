---
title: Files
group: Building agents
---

A file is stored once, as a **blob**, and messages refer to it by its hash. The
log holds no file's bytes.

Each session also has a **workspace**, a file tree with a version for every
change. Every file a user sends is added to it, and the model reads and edits
files there with the file tools.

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

## The workspace

The file is added to the workspace as `attachments/orders.csv`. A second, different
`orders.csv` becomes `orders-2.csv`. The same file sent again keeps its path.

The message keeps the file, and a line after it says where it is:

```
The file above is attachments/orders.csv.
```

Files a tool returns go under `results/` instead, named after the tool.

| Setting | Default | |
|---|---|---|
| `attachments_dir` | `attachments` | Where a user's files are added. |
| `results_dir` | `results` | Where a tool's files, and its long results, are added. |

## What the model is sent

The default worker sends a file whole only if:

- it is an image or PDF the model takes, within the model's size limit, and its
  first bytes match its type; or
- it is text, at most `max_attachment_in_context` bytes: a tenth of the model's
  context, at about 4 bytes a token, unless set.

Any other file stays in the message, not shown, and the line after it says what
it is:

```
attachments/orders.csv (text/csv, 120412 bytes, 1403 lines) is not shown. Read it with file_read.
```

A file is text if it is valid UTF-8 with no null bytes, whatever its `mime`.

## Big tool results

A tool result's text over `max_result_in_context` bytes, by default the same
tenth, is kept as a file under `results/` and named the same way, so one big
result does not fill the context. A user's own text is never named.

Separately, any text part over `max_text_part`, 16 KB unless set, is stored as a
blob rather than in the log. This changes nothing the model is sent.

## The file tools

Every agent has these tools on its session's files:

| Tool | Input | Answer |
|---|---|---|
| `file_list` | `path?`, `glob?`, `version?` | A directory's entries, one a line; with `glob`, the files below it that match, such as `**/*.csv`. At most 1,000. |
| `file_read` | `path`, `start_line?`, `end_line?`, `version?` | The text, exactly. The model reads at most 2,000 lines and `max_result_in_context` bytes at once; a note says which lines when not all. |
| `Grep` | `pattern`, `path?`, `glob?`, `output_mode?`, `-A?`, `-B?`, `-C?`, `-i?`, `multiline?`, `head_limit?`, `offset?`, `version?` | Searches text files as ripgrep does, and answers as it does: `path:line:text`. `output_mode` may be `files_with_matches` or `count`. At most 250 lines unless `head_limit` says. |
| `file_write` | `path`, `text` | Writes a text file, in place of any file there. Its directories are made. |
| `file_edit` | `path`, `old_text`, `new_text`, `replace_all?` | Replaces `old_text`, which must match exactly once unless `replace_all`. |
| `file_copy` | `from`, `to?`, `version?` | Copies a file or directory, in place of what is there. With `version` and no `to`, it restores the old one. |
| `file_delete` | `path` | Deletes a file or directory. The versions before keep it. |
| `file_history` | `path?` | The last 50 changes to a file or directory, each with its version. |
| `file_send` | `path` | Sends a file to the person. Only with `send_files = true`. |

The worker answers each call itself, at once. Each is still a call on the log,
of kind `files`, so a trace shows it as a step. A read's log entry says which
lines it read, not the text.

In code mode a script calls the same tools, `await tools.file_read({ path })`,
and gets the same text without the note. A script reads at most 1 MB at once.
Its file calls are answered at once, so they never make the script run again.

## Mounts

An agent can read files from outside, such as a git repository's, as a folder
beside its session's files:

```toml
[mount.shop]
type = "git"
path = "/data/repos/shop"
description = "The shop: a Rails app, and its mobile app in mobile/."

[agent.support]
mounts = ["shop"]
```

Its model searches and reads `shop/` with the file tools. It can't change it, but
can copy a file out of it.

subs looks at the source again when a session asks and a minute has passed, and
keeps a version for each change it finds: `file_history` of `shop` lists them. If
the source can't be read, sessions keep what it last had. Files over 8 MB are left
out.

A search is of text in memory, with no index. The first after a restart loads the
folder.

Every session of the tenant whose config names a mount can read it.

### `git`

A repository on the same machine. subs reads the committed files, not the working
tree, and runs nothing in the repository. It never fetches: something else does,
such as `git pull` on a timer. Each version is a commit.

Submodules that are checked out are read too, at the commit the repository pins.
Links are left out.

## How files are kept

A session's workspace is made when it first keeps a file, and belongs to the
session's owner. Every change makes a version, and unchanged files are shared
between versions, not copied. The config's `workspace` field holds the
workspace's id and the version the path is at.

So a fork or a reset has the files of its point. Its next request on changed
files goes on in a new workspace, a fork at that version, and the one it came
from is left as it is.

- **Subagents** work on their caller's files. Two that change one file at once
  both keep their changes, unless one replaces the whole file.
- **After a crash**, a step that runs again finds the change it made, and does
  not make it twice.
- **Compaction** keeps the files, and the summary lists them.

Files are in their own SQLite file, beside `database` and named after it:
`sessions.files.db` for `sessions.db`. Back up both.

This is the `substructure-workspaces` crate, which knows nothing of sessions or
agents.

## Reading a file

`GET /blobs/{hash}` gives the bytes of a file a message names, as a download. A
worker or executor reads what a user sent this way. Files the model wrote or
edited are in the workspace, which has no HTTP API yet: the model gives one to
the person with `file_send`.

## Sending a file

Set `send_files = true` on an agent whose client shows files. Its model gets
`file_send`, a call of kind `files`. The call closes with a list of parts, the
file among them:

```json
{"type": "blob", "hash": "…", "size": 1204, "mime": "text/csv", "name": "orders.csv"}
```

The client reads it with `GET /blobs/{hash}`. It is the file as it was when it
was sent, whatever changes later.
