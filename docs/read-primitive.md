# Read primitive

`atrium.read` reads UTF-8 text files through the MCP server without using Copilot CLI `view_range`.

## Input

```json
{
  "path": "C:\\repo\\src\\server.ts",
  "startLine": 2,
  "endLine": 99
}
```

`path` is required. `startLine` defaults to `1`. Provide either `endLine` or `count`, not both. When neither is provided, Atrium serves up to 120 lines. `startLine`, `endLine`, `count`, `startByte`, and `countBytes` each accept either an integer or a numeric string such as `"2"`.

Prefer the separate `startLine` and `endLine` fields shown above. MCP `read` also accepts `"startLine": [2, 99]` as an inclusive range alias. The array must contain exactly two positive integers, with the end greater than or equal to the start. Numeric strings inside the array are not accepted. Do not combine the alias with `endLine` or `count`, even if they agree with the range. Other fields do not gain array support.

### Byte paging inputs

For byte paging, set `startByte` to the zero-based offset and `countBytes` to the requested page size. The range is `[startByte, startByte + countBytes)`. Do not combine these inputs with `startLine`, `endLine`, or `count`. Pass the `snapshot` token from the previous page to detect a change to the source. If the source changed, Atrium returns `ok: false`, `status: "mutation_rejected"`, and no stale content.

## Success

Successful reads return only the content contract:

```json
{
  "ok": true,
  "path": "C:\\repo\\sample.txt",
  "timingMs": 2,
  "range": [2, 3],
  "meta": {
    "totalLines": 3,
    "bytes": 14,
    "cache": {
      "hit": false,
      "reason": "miss"
    }
  },
  "content": "two\nthree\n",
  "nextRead": null
}
```

`timingMs` measures the read inside Atrium. It excludes MCP transport, hooks, model latency, and agent scheduling. The CLI option `--perf` also reports the elapsed time for local dispatch in `perf.elapsedMs`.

For repeated unchanged-file reads, `meta.cache.hit` reports whether Atrium served the read from cache and `meta.cache.reason` explains why. On a cache hit for an unchanged file, `meta.cache.hit` is `true` and `meta.cache.reason` is `"same-file"`.

`range + meta.totalLines` is the paging signal. EOF is `range[1] === meta.totalLines`. More content exists when `range[1] < meta.totalLines`. If the requested range goes past EOF, Atrium returns the served range instead of failing.

Every successful read returns `nextRead`. It is `null` when there is no continuation. For inline line-mode reads, `nextRead` is `null`.

Large content uses Atrium's existing file-value contract:

```json
{
  "ok": true,
  "path": "C:\\repo\\large.txt",
  "timingMs": 6,
  "range": [1, 500],
  "meta": { "totalLines": 900, "bytes": 50000 },
  "content": { "file": "C:\\Users\\marcusm\\AppData\\Local\\Temp\\atrium\\reads\\...\\content.txt", "bytes": 12000 }
}
```
The inline threshold is 8192 bytes. Larger served content is written as `{ "file": "...", "bytes": n }`.

If a line-mode selection exceeds the inline threshold, the response keeps the oversized content as the file-backed value in `content` and returns `nextRead` as a byte-mode continuation against that artifact. The continuation targets `content.file` with `startByte: 0`, `countBytes: 8192`, and the response `snapshot` token. Callers follow the continuation in byte mode against the materialized artifact, reconstruct only from page content strings, and stop when `nextRead` is `null`. The top-level `path`, `range`, and `meta` continue to describe the original source. No input fields are added, and the explicit byte-mode semantics remain unchanged.

### Byte paging success

Byte reads return the normal success shape plus `byteRange`, `meta.totalBytes`, `snapshot`, and `nextRead`. A response looks like this:

```json
{
  "ok": true,
  "path": "C:\\repo\\sample.txt",
  "range": [0, 4],
  "byteRange": [0, 4],
  "meta": {
    "totalBytes": 13,
    "cache": {
      "hit": false,
      "reason": "miss"
    }
  },
  "snapshot": "snap-001",
  "content": "Hell",
  "nextRead": {
    "startByte": 4,
    "countBytes": 4
  }
}
```

Byte pages are always inline strings. Use `nextRead` for the next request. It is `null` at EOF. Pages do not split UTF-8 code points, and valid pages before EOF always advance. `startByte` must be on a code point boundary.

A worked paging example follows `nextRead` until EOF. Start with `startByte: 0, countBytes: 4` and `content: "Hell"`, then continue with `startByte: 4, countBytes: 4` and `content: "o, w"`, then `startByte: 8, countBytes: 4` and `content: "orld"`, and finally `startByte: 12, countBytes: 4` with `content: "!"` and `nextRead: null`.

## Non-content outcomes

Expected failures return `ok:false` instead of throwing MCP tool errors:

```json
{
  "ok": false,
  "status": "not-found",
  "path": "C:\\repo\\missing.txt",
  "hint": "nearest existing ancestor: C:\\repo"
}
```

Statuses are `not-found`, `unsupported`, `invalid-args`, and `mutation_rejected`. `status` and `hint` are for non-content outcomes only.

An array range combined with `endLine` or `count` returns `ok: false`, `status: "invalid-args"`, and a `hint`. It also returns `correctedRequest`, a canonical request containing only `path`, scalar `startLine`, and scalar `endLine` from the array. Retry that request to read the array's range. Malformed arrays fail MCP input validation with a canonical scalar example. Successful reads and their pagination are unchanged.
