# attricat-render

A small HTTP service that sets [Typst](https://typst.app) documents as PDF or
PNG for Attricat extensions.

Attricat extensions run as wasm components with tight compile limits, so they
cannot bundle Typst. Instead an extension sends its document to this service
through Attricat's outbound broker and fetches the result. The service takes
ready Typst source. It does not build markup itself.

- Typst 0.15.1 (`typst`, `typst-layout`, `typst-pdf`, `typst-render`).
- One binary. Each render runs in a child process (the same binary, hidden
  subcommand `__render`) with limits on memory, CPU time and wall time.
- Jobs and results are kept on disk, so a restart still serves finished
  results and resumes queued ones.
- The same body on the same image gives the same bytes.

## Protocol v1

Everything is under `/v1` except `GET /health`. JSON is UTF-8. Every `/v1`
request needs `Authorization: Bearer <RENDER_TOKEN>`. A wrong or missing
token answers 401 `{"error":"unauthorized"}`. The token is compared in
constant time.

### Job body

`PUT /v1/renders/{key}` and `POST /v1/render` take the same body:

```json
{
  "documents": [
    { "source": { "main": "main.typ", "files": { "main.typ": "…typst source…" } },
      "data": { "values.json": { "any": "json" } } }
  ],
  "assets": { "logo.png": "<base64>", "fonts/Brand.otf": "<base64>" },
  "output": { "format": "pdf", "title": "Datasheet", "tagged": true },
  "png": { "page": 1, "ppi": 144 }
}
```

- `documents`: 1 to 500 entries, each compiled on its own.
  - `source.files`: Typst sources by path. `source.main` names the one
    compilation starts from, and it must be among `files`.
  - `data` (optional): JSON values by path, served as their JSON text, so
    `json("values.json")` reads them. Object keys come out sorted.
- `assets` (optional): standard base64 (with padding) binary files that every
  document can read by path (`image("logo.png")`, `read(…)`). Files ending in
  `.ttf`, `.otf`, `.ttc` or `.otc` are also added to the font book, after the
  bundled fonts, in path order.
- Paths are relative, `/`-separated, with no `..` or `.` segments, no
  empty segments, no leading `/` and no `\`. They are resolved from the
  project root, so a `json("values.json")` in `sub/main.typ` reads
  `sub/values.json`. A path can't be both a source and data or an asset.
- `output.format`: `"pdf"` or `"png"`.
  - PDF with one document: `tagged` (default `true`) sets whether the PDF is
    tagged. Its title is whatever the source sets with
    `#set document(title: …)`.
  - PDF with several documents: each is set untagged and they are merged in
    order. The merged file's title is `output.title` (none if it's left out).
  - PNG needs exactly one document. It renders `png.page` (1-based, default
    1) at `png.ppi` (default 144, 1 to 300).
- `png` is optional and is only read for PNG output.
- Any other field anywhere answers 400
  `{"error":"invalid_request","message":"…"}`, and so do malformed JSON and
  bodies that fail these checks.

### Endpoints

| Request | Answer |
| --- | --- |
| `PUT /v1/renders/{key}` | Stores the job and queues it: 202 `{"key","status":"queued"}`. The key must match `^[A-Za-z0-9._-]{1,128}$` (else 400). The same key with a byte-identical body (compared by SHA-256) answers the current status again (202 while queued or running, 200 once done or failed) and never queues twice. The same key with another body answers 409 `{"error":"key_reused"}`. An `Idempotency-Key` header is ignored. Once a job has expired its key is free again. |
| `GET /v1/renders/{key}` | 200 `{"key","status","pages","bytes","sha256","media_type","error"}`, where `status` is `queued`, `running`, `done` or `failed`. `pages`, `bytes`, `sha256` (of the output, hex) and `media_type` are `null` until it's done. `error` is `null` or `{"code","message","document","line","column"}`. 404 `{"error":"not_found"}` if the key is unknown or expired. |
| `GET /v1/renders/{key}/output` | The result: `Content-Type: application/pdf` or `image/png`, `ETag: "<sha256 hex>"`, `Accept-Ranges: bytes`, `Content-Length`. A single `Range: bytes=a-b`, `bytes=a-` or `bytes=-n` answers 206 with `Content-Range`. A range past the end answers 416, and several ranges get the whole body. `If-Match` and `If-Range` are compared with the ETag, and a mismatch answers 412. 404 if the key is unknown or expired. 409 `{"error":"not_ready","status":…}` while it's queued, running or failed. `HEAD` works too. |
| `POST /v1/render` | Renders at once, through the same queue, and answers 200 with the bytes and the same headers as `/output`, or 422 with the error object `{"code","message","document","line","column"}`. This is for brokers that can save a response as a file. |
| `GET /health` | 200 `ok`, no token needed. |

A body larger than `RENDER_MAX_REQUEST_BYTES` answers 413
`{"error":"too_large","message":…}`.

### Errors

`error.code` is one of:

- `source_error`: Typst could not compile a document. `message` is the first
  error's message. `document` is the 0-based index of the document, and
  `line` and `column` (1-based, column counted in characters) are set when
  Typst points into one of the document's source files. Imports of packages
  (`@preview/…`) are refused this way. So are files the request doesn't
  carry, and a PNG page that doesn't exist.
- `limit_exceeded`: the render ran out of memory, CPU time or wall time, or
  the output has more than `RENDER_MAX_PAGES` pages or more than
  `RENDER_MAX_OUTPUT_BYTES` bytes.
- `internal`: anything else.

`pages` is the PDF's page count. For PNG output it is the page count of the
document the image was taken from.

## Determinism and isolation

- `World::today` returns nothing, so `datetime.today()` is an error.
- There are no packages, no file access beyond the request's files, assets
  and the bundled fonts, and no network.
- The PDF identifier is Typst's default, derived from the title and author.
  The creator is `attricat-render`. No creation date is written unless the
  source sets one.
- The render child starts with an empty environment, sets its own rlimits
  (address space, CPU time, no core dumps, not dumpable) and is killed after
  the wall-time limit.

## Environment

| Variable | Default | Meaning |
| --- | --- | --- |
| `RENDER_TOKEN` | (required) | Bearer token for `/v1`. The service refuses to start if it's unset or empty. |
| `RENDER_BIND` | `0.0.0.0:8080` | Address to listen on (plain HTTP; terminate TLS in front). |
| `RENDER_DATA_DIR` | `/var/lib/attricat-render` if it exists, else `./data` | Where jobs and results are kept. |
| `RENDER_CONCURRENCY` | `2` | Renders at once. The rest wait in a FIFO queue. |
| `RENDER_MAX_REQUEST_BYTES` | `33554432` | Largest request body (413 above it). |
| `RENDER_MAX_OUTPUT_BYTES` | `67108864` | Largest result (`limit_exceeded` above it). |
| `RENDER_MAX_PAGES` | `500` | Most pages in a result (`limit_exceeded` above it). |
| `RENDER_MEMORY_BYTES` | `536870912` | Address-space limit of a render child (`RLIMIT_AS`). |
| `RENDER_CPU_SECONDS` | `30` | CPU-time limit of a render child (`RLIMIT_CPU`). |
| `RENDER_TIMEOUT_SECONDS` | `60` | Wall time before a render child is killed. |
| `RENDER_RETENTION_SECONDS` | `86400` | How long a finished job (done or failed) is kept. Expired jobs are swept once a minute. |

The service logs one line to stderr per request (method, path, key, status,
duration, bytes) and per render (key, status or error code, duration, pages,
bytes). It never logs tokens or document contents.

## Bundled fonts

The bundled fonts are IBM Plex, under the SIL Open Font License (`fonts/OFL.txt`). Typst knows them by these family names:

| File | Typst family |
| --- | --- |
| `IBMPlexSans-Regular.ttf` | `IBM Plex Sans` |
| `IBMPlexSans-SemiBold.ttf` | `IBM Plex Sans SmBld` (a family of its own, so use `text(font: "IBM Plex Sans SmBld")` rather than `weight: "semibold"`) |
| `IBMPlexMono-Regular.ttf` | `IBM Plex Mono` |

Typst's default font (Libertinus Serif) is not bundled, so set a font, for
example `#set text(font: "IBM Plex Sans")`. Text in a font that isn't
available falls back to a bundled one. More fonts can be sent as assets.

## Development

```sh
just check   # cargo fmt --check, clippy -D warnings, all tests
just run     # 127.0.0.1:8080, token "dev-token", data in ./data
just image   # docker build -t attricat-render:typst-0.15 .
```

The integration tests (`tests/service.rs`) start the server in-process on an
ephemeral port and render in real child processes.

## Local use with TLS and Attricat's development egress

`compose.yaml` runs the image with Caddy (`caddy:2`) in front. Caddy
terminates TLS for `render.mock.test` with its own local CA (`tls internal`)
and is published on host port 9443 (on 127.0.0.1).

```sh
export RENDER_TOKEN=dev-token
just up            # builds the image and runs `docker compose up -d`
just caddy-root    # copies /data/caddy/pki/authorities/local/root.crt to ./caddy-root.crt

curl --cacert caddy-root.crt --resolve render.mock.test:9443:127.0.0.1 \
  https://render.mock.test:9443/health
```

To render a document through it:

```sh
curl --cacert caddy-root.crt --resolve render.mock.test:9443:127.0.0.1 \
  -H "Authorization: Bearer $RENDER_TOKEN" \
  -X POST https://render.mock.test:9443/v1/render -o hello.pdf \
  --json '{"documents":[{"source":{"main":"main.typ","files":{"main.typ":"#set text(font: \"IBM Plex Sans\")\nHello"}}}],"output":{"format":"pdf"}}'
```

Then point Attricat's development egress at it, in Attricat's `.env`:

```sh
ATTRICAT_DEVTOOLS=true
EXTENSION_DEV_EGRESS_RESOLVE='*.mock.test=127.0.0.1:9443'
EXTENSION_DEV_EGRESS_CA_FILE=/absolute/path/to/attricat-render/caddy-root.crt
```

The extension then talks to `https://render.mock.test` with the token above.
`just down` stops the stack and keeps its volumes, so the CA stays the same.

## Licence

MIT (see `LICENSE`). The bundled fonts are under the SIL Open Font License
1.1 (`fonts/OFL.txt`).
