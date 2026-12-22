---
title: Files
group: Building agents
---

A file is stored once, as a **blob**, and messages refer to it by its hash. The
log holds no file's bytes.

Each session also has a **file tree**. Every file a user sends is added to it,
and the model reads and edits files there with the file tools.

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

## The file tree

The file is added to the tree as `attachments/orders.csv`. A second, different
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

Every agent has four tools on its session's files:

| Tool | Input | Answer |
|---|---|---|
| `file_list` | `path?`, `glob?` | A directory's entries, one a line; with `glob`, the files below it that match, such as `**/*.csv`. At most 1,000. |
| `file_read` | `path`, `start_line?`, `end_line?` | The text, exactly. The model reads at most 2,000 lines and `max_result_in_context` bytes at once; a note says which lines when not all. |
| `file_write` | `path`, `text` | Writes a text file, in place of any file there. Its directories are made. |
| `file_edit` | `path`, `old_text`, `new_text`, `replace_all?` | Replaces `old_text`, which must match exactly once unless `replace_all`. |

The worker answers each call itself, at once. Each is still a call on the log,
of kind `files`, so a trace shows it as a step. A read's log entry says which
lines it read, not the text.

In code mode a script calls the same tools, `await tools.file_read({ path })`,
and gets the same text without the note. A script reads at most 1 MB at once.
Its file calls are answered at once, so they never make the script run again.

## How the tree is kept

A directory is a blob too: its entries as JSON lines, sorted by name. So one
hash, the **root**, names the whole tree. The config's `files` field holds it.

A change makes a new root and appends it as a config change. Unchanged files
and directories are shared, not copied. Earlier nodes keep their root, so the
file a user sent is still there after the model edits it: fork or reset to
before the edit and the original is back.

Compaction keeps the tree, and the summary lists its files.

The tree is the `substructure-files` crate, which stores blobs in any store of
bytes by hash.

## Reading a file

`GET /blobs/{hash}` gives the bytes, as a download. A worker or executor reads
the files on a path this way. A directory blob reads as its JSON lines.
