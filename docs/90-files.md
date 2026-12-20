---
title: Files
group: Building agents
---

A file is stored once, as a **blob**, and messages refer to it by its hash. The
log holds no file's bytes.

## Sending a file

Upload the bytes, then send a message that uses them:

```sh
curl localhost:4000/blobs --data-binary @screen.png
# {"hash": "2cf24d…", "size": 52311}
```

```json
{"content": [
  {"type": "text", "text": "What is wrong on this screen?"},
  {"type": "blob", "hash": "2cf24d…", "size": 52311, "mime": "image/png", "name": "screen.png"}
]}
```

`mime` is the client's word for what the bytes are. A blob is at most
`max_blob`, 32 MB unless set. Each tenant reads only its own blobs.

## What the model is sent

The default worker sends a file whole only if:

- it is an image or PDF the model takes, within the model's size limit, and its
  first bytes match its type; or
- it is text, at most `max_inline` bytes: a tenth of the model's context, at
  about 4 bytes a token, unless set.

Any other file stays in the message, not shown, with a line that names it. The
model can read a named text file in parts with `read_attachment`, which reads at
most 2,000 lines at a time.

## Big tool results

A tool result's text over `max_inline` is kept as a file and named the same way,
so one big result does not fill the context. A user's own text is never named.

Separately, any text part over `max_text_part`, 16 KB unless set, is stored as a
blob rather than in the log. This changes nothing the model is sent.

## Reading a file

`GET /blobs/{hash}` gives the bytes, as a download. A worker or executor reads
the files on a path this way.
