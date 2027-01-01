# The HTTP Server

`improv-server` serves a JSON HTTP API over one model store:

```sh
improv-server model.db 127.0.0.1:3000   # or IMPROV_ADDR=...; model defaults to improv.db
improv-server 'postgres://me@127.0.0.1/sales?sslmode=disable&model=plan'
improv-server 'duckdb:/srv/plans.duckdb?model=plan'   # holds the file while it runs
improv-server sales.db 0.0.0.0:3443 --tls-cert fullchain.pem --tls-key key.pem   # HTTPS
```

<video src="./img/server-demo.mp4" controls muted loop playsinline width="100%"
  poster="./img/server-demo.png">
  <img src="./img/server-demo.gif" alt="improv-server: a request refused without a token, the structure, a window of cells, a background change stream, and a cell edit the stream delivers">
</video>

*improv-server on the sample model: a request without the token refused,
`/v1/structure`, a window of Revenue cells, then a cell edit that the
`/v1/changes` stream in the background delivers with every cell it moved,
and the audit log.*

## Endpoints

The API is versioned: every route is served under `/v1`, the path the 1.x
releases keep stable. The same routes without the prefix are aliases kept
for older clients. [`docs/openapi.json`](https://codeberg.org/gregburd/improv/src/branch/main/docs/openapi.json)
is the OpenAPI 3.1 description, and the server serves it at
`/v1/openapi.json`. A test fails when the document and the routes disagree.

| Method | Path | Scope | Body | Notes |
| --- | --- | --- | --- | --- |
| GET | `/v1/health` | public | | Liveness probe. |
| GET | `/v1/openapi.json` | public | | The OpenAPI document. |
| GET | `/v1/model` | read | | The whole model. Refused (403) for a model with [access policies](./policies.md). |
| GET | `/v1/measures` | read | | Id, name, kind, categories. |
| GET | `/v1/measures/{id}/values` | read | | Stored inputs, or computed values. |
| POST | `/v1/measures/{id}/eval` | read; write to persist | `{"edits": [{"measure": 101, "coord": [[1, 10], [2, 20]], "value": 90}], "persist": false}` | What-if edits through the live engine; `"persist": true` writes them. Ids are numeric; `"value": null` clears a cell. The answer names coordinates by category and item name. |
| POST | `/v1/measures/{id}/cells` | write | `{"coord": {"dims": {"1": 10, "2": 20}}, "value": 90}` | Set one input cell (category id → item id). |
| POST | `/v1/nl/parse` | read | `{"text": "revenue is price times quantity"}` | Controlled English to a formula. |
| POST | `/v1/nl/describe` | read | `{"formula": …}` | A formula (as `/nl/parse` returns it) to controlled English. |
| GET | `/v1/scheduler/status` | read | | Refresh scheduler state. |

Values written through these routes are numbers, so they write number
measures (and enum ones, by index); a number for a measure of another type
is refused (400). The routes below are
what a GUI drives ([The Web GUI](./web-gui.md) uses them); they take and
return typed values, and answer with only what the caller may see.

| Method | Path | Scope | Body | Notes |
| --- | --- | --- | --- | --- |
| GET | `/v1/capabilities` | read | | What the caller may do: the model-wide actions, each visible measure's `define` and `cells` (`all`, `some`, `none`), and the items it may rename or delete. Hints for a GUI; every request is still checked. |
| GET | `/v1/structure` | read | | Categories with their items in grid order, measures (with formulas as typed), LAMBDAs, views, and the `version`. The stable shape, in place of `/v1/model`. |
| POST | `/v1/measures/{id}/window` | read | `{"at": {"1": [10, 11]}}` | The cells at these items (per category id; a category left out: all its items), computed by the server. |
| POST | `/v1/cells` | write | `{"edits": [{"measure": 101, "at": [[1, 10], [2, 20]], "value": 150}]}` | Set or clear (`"value": null`) cells, all or none. A refusal says which edit (`index`). |
| POST | `/v1/measures` | write | `{"definition": "Tax = Revenue * 0.1"}` or `{"name": "Notes", "categories": [2], "type": "Text"}` | Define (or redefine) a derived measure or a LAMBDA, or add an input measure. A formula for an input measure is refused: it would drop the cells typed there. |
| PUT | `/v1/measures/{id}` | write | `{"formula": "Revenue * 0.2", "name": "Duty", "format": {"decimals": 2}}` | Any of them, as one step. |
| DELETE | `/v1/measures/{id}` | write | | Refused while a formula reads it. |
| POST | `/v1/categories` | write | `{"name": "Region"}` | |
| PUT, DELETE | `/v1/categories/{id}` | write | `{"name": …}` | Rename; delete (with its items; refused while a measure uses it). |
| POST | `/v1/categories/{id}/items` | write | `{"name": "North"}` | |
| PUT, DELETE | `/v1/items/{id}` | write | `{"name": …}` | Rename; delete (with its cells). |
| POST | `/v1/views` | write | `{"name": "By product", "matrices": [{"measure": 102, "axis_order": [2, 1]}]}` | Save a view. |
| PUT, DELETE | `/v1/views/{id}` | write | `{"name": …, "matrices": …}` | |
| POST | `/v1/undo`, `/v1/redo` | write | | The session's last change. |
| GET | `/v1/changes` | read | | Server-Sent Events: what changed (see below). |

A value is a JSON number, boolean or string, or `{"date": "2025-01-31T00:00:00+00:00"}`
or `{"error": "#DIV/0!"}` (a computed error); an enum measure's value is
its index, a whole number. A coordinate (`at`) is
`[category id, item id]` pairs. A refused request gets
`{"error": …, "index": n, "diagnostic": {"span": [6, 12], "message": …, "hint": …}}`:
`index` names the edit of a batch that failed, and `diagnostic` places a
formula error in the text sent (byte offsets), as the desktop's formula
editor underlines it.

**Versions** (`"version"` in every answer and event) are opaque strings:
compare them for equality only. A cell edit rarely conflicts: when another
writer saved first, the server reloads, checks the edits again, and
applies them. It gets 409 only when a cell it sets was changed meanwhile,
as SQL can do to a [bound table](#bound-postgres-tables). A structural
change that races another writer's gets 409.

**Undo** is per session: send `x-improv-session: <any id>` (one per
window, up to 64 characters) with each write; without it a token's writes
share one stack. Undo writes back the cells an edit replaced (each checked
as a new edit), or restores the structure and the cells a structural
change dropped. A cell that no longer holds what the edit gave it stays
as it is: someone else changed it, or the column it is bound to rounded
it. The answer's `message` says how many did (`undone, but for 1 cell
changed since`, or `nothing undone: 1 cell changed since`). When another
session or program has changed the structure since, or set a cell that a
structural undo would remove, that undo is refused with 409 and changes
nothing, since it would take their change back too. Under access policies
one that brings back a formula the caller may no longer write (see [Access
policies](#access-policies)) is refused with 403. A redo follows the
same rules, and a refused step is spent. For each caller (a token's name)
the server keeps the 100 sessions used last, 100 steps in each, and
500,000 cells in all; past that the oldest steps go. A restart forgets
them all.

## Authentication

Once any token is configured, every route except the public ones needs
`Authorization: Bearer <secret>`. Each token has a name and a scope: a
**read** token may call the read routes, a **write** token every route. A
missing or unknown token gets **401**; a read token on a write route (or
`"persist": true`) gets **403**. Secrets are compared in constant time and
never logged; the audit log and the rate limiter use the token's name.

| Variable | Meaning |
| --- | --- |
| `IMPROV_API_TOKEN` | One write token, named `IMPROV_API_TOKEN`. |
| `IMPROV_API_TOKENS` | Write tokens, comma-separated, named `IMPROV_API_TOKENS#1`, `#2`, … |
| `IMPROV_API_TOKENS_RO` | Read tokens, comma-separated, named `IMPROV_API_TOKENS_RO#1`, … |
| `IMPROV_API_TOKEN_FILE` | A file of tokens, so secrets stay out of the environment (below). |
| `IMPROV_ALLOW_OPEN=1` | Allow open mode ([no tokens](#without-tokens)) on a non-loopback address. Without it the server refuses to start. |
| `IMPROV_ALLOW_PLAIN=1` | Allow tokens over plain HTTP on a non-loopback address, without `--tls-cert` ([TLS](#tls)). Without it the server refuses to start. |

The token file has one `name:scope:secret` per line, `scope` being `read`
or `write`; the secret may contain `:`. Blank lines and `#` comments are
skipped:

```text
# /etc/improv/tokens, mode 600
dashboard:read:9f2c…
loader:write:b71e…
```

The server refuses to start if the file is unreadable or malformed, or if two
tokens share a name or a secret, and warns if the file is readable by other
users. All the sources combine. Generate secrets with
`openssl rand -hex 32`.

### Without tokens

In open mode (no tokens) every caller has write access and the audit log
names it `anonymous`.  The server then answers its API only when it is
addressed as `localhost` (or a name under it) or by an IP address, any one:
`http://127.0.0.1:3000`, `http://192.168.1.5:3000`.  A request with another
name in its `Host` header gets **403**.  Otherwise a web page you visit
could point its own domain at your machine (DNS rebinding), and your browser
would let it read and change the model.  `/health`, `/openapi.json` and
`--static` files are not affected.  A write that the browser marks as coming
from a page of another site (`Sec-Fetch-Site: cross-site`) gets 403 too,
unless `IMPROV_CORS_ORIGINS` lists that page's origin.

To reach a server under a name, give it a token.  A server with a
certificate (`--tls-cert`) answers to every name without one too, since a
browser refuses a name the certificate does not carry.  A reverse proxy in
front of an open server must send the address it connects to as `Host`:
nginx does by default; in Caddy, add
`header_up Host {upstream_hostport}` to the `reverse_proxy` block.  Such a
proxy lets anyone who reaches it write, so let it do the authentication.

## Access policies

A model with [access policies](./policies.md) (`improv policy set`) is
served under them, to every route. The caller is the Cedar user named by
its token (`dashboard`, `loader`, …; `anonymous` in open mode), with no
roles; groups come from the model's policy document. A token's scope
stays an outer limit: a read token never writes, whatever the policies
allow.

- **Hidden is absent.** A measure, item or cell a caller may not read is
  missing from every answer: lists, cells, windows, what-if results,
  `/nl/parse`'s names, the change stream, `/v1/scheduler/status`. A
  route about a hidden measure answers exactly as for a measure that
  does not exist (the same status and message). An edit of a cell the
  caller may not edit answers as an edit of a cell that does not exist.
- **A formula names only what its author may see.** A formula, a LAMBDA or
  a redefinition that names a hidden measure is refused as one naming a
  measure that does not exist, so `Copy = Salary` cannot show a hidden
  Salary. So is one that names a measure of which the author may read no
  cell. Where a policy hides only some of a measure's cells, a formula
  still reads them all: see
  [Formulas and hidden cells](./policies.md#formulas-and-hidden-cells).
  Undo and redo follow the policies as they are now: they bring back no
  formula over such a measure, whoever wrote it. So a user who deletes one
  cannot take that back.
  No refusal or hint names a hidden measure: one that breaks something
  hidden (a cycle through it, a delete it stands in the way of) says only
  that.
- **A shared view keeps its hidden parts.** A view is shown without the
  matrices, page items and filter items the caller may not see. Renaming
  it, or saving the matrices shown, leaves those as they were.
- **Totals are the model's.** Derived values are computed over all the
  data, hidden cells included, and then filtered. See
  [Totals and what they reveal](./policies.md#totals-and-what-they-reveal).
- **`/v1/model` is refused** (403) for a model with policies, to every
  caller: it is the whole model, unfiltered. Read the model through
  `/v1/structure` and the measure routes.
- **Changes take effect at once.** The server reads the policies'
  version on every request, so a `set`, a `clear` or a change of groups
  is seen by the next request, with no restart. Policies that no longer
  validate refuse every request.
- **The change stream needs `ViewModel`.** A caller who may not open the
  model gets 403 from `/v1/changes` too, and an open stream ends when the
  caller loses that right. On a Postgres model under a pg_improv older
  than 0.15.1 it ends with the model's next change instead, since setting
  policies there does not move the model's version.
- **Refusals are audited** like any write: who, the route and the status
  (see [Audit log](#audit-log)).
- **The scheduler's errors are generic.** Under policies,
  `/v1/scheduler/status` reports a failed refresh as "a refresh failed;
  the server's log says why", since the error may name a hidden measure;
  the server's log has the full text.

## DuckDB-hosted models

A `duckdb:FILE?model=NAME` target is a model in a DuckDB file (see
[DuckDB-hosted models](./duckdb.md#duckdb-hosted-models)). DuckDB lets one
program at a time open a file for writing, so the server opens the file
before it listens and holds it until it exits. While it runs, every other
program is refused, the CLI and a second server included:

```console
$ improv set 'duckdb:/srv/plans.duckdb?model=plan' Price 12 --at Product=WidgetA
error: duckdb error: /srv/plans.duckdb is open in another program
(/usr/bin/improv-server (PID 4242) by user improv). DuckDB lets one program
at a time open a file for writing: while improv-server serves this model,
change it through the server, or stop the server first
```

So the server is the model's one writer: edits come through `/v1`, the
model's access policies are enforced on them as for any store, and
`GET /v1/changes` carries each one to the other clients. Every model in
the file is reachable only through the server that holds it; serve one
model per file, or stop the server to work on the others with the CLI.

Before the server starts, and after it stops, the CLI works on the file
as on any store (`improv init`, the imports, `improv policy set`). A
server that is killed loses nothing: each edit is one DuckDB transaction,
committed before the request answers.

## Writes

A write must name an existing **input** measure, not one that SQL or a
function fills, and a coordinate with exactly one item for each of the
measure's categories; the value must be of the measure's type, a number
finite. Anything else is a 400. Writes are serialized, so concurrent writers do not lose
updates. The server caches the loaded model, and before every request it
checks the store's high-water mark (one cheap query: Mentat's newest
transaction, or a Postgres or DuckDB model's `improv.model_version`). When
another process (the GUI, the CLI, SQL on a Postgres model) has saved since, it
reloads, so the next read shows that change and the next write builds on
it. A write that races such a save (it lands between the server's load
and its save) is refused with **409 Conflict**, writing nothing, and the
cache is dropped, so a retry reloads and succeeds.

A write saves the cells it names and no others, so it leaves alone
whatever else changed in the store.

### Bound Postgres tables

SQL that writes a table a measure is bound to
([Postgres](./postgres.md)) does not save the model, so
`improv.model_version` stays where it was. How the server learns of the
new rows depends on the database:

- **With pg_improv 0.15 or later**, the server listens (on two connections
  of its own) for the
  [notification](./postgres.md#live-updates) pg_improv sends once it has
  applied them, and reads the model again at the next request (or within
  0.5 s while a change stream is open), at most once a second, or less
  often when the model takes long to read. A change stream carries the
  cells that differ and what they recalculated. Rows of a model in
  `manual` mode are applied by `improv.recalc`, so they show after it.
- **On a plain catalog** (no pg_improv, or one before 0.15) nothing
  announces them, so the server looks, on a connection and a thread of its
  own. A look has Postgres add up a hash of the bound columns of every row;
  when the sum differs, the server reads the model again as above. It looks
  at most once a second, and after each look it rests four times as long as
  the look took, so a large table is looked at less often. It needs no
  trigger in your tables and no right but the `SELECT` it has, and it sees
  every kind of change, in partitions, views and foreign tables too.

  Requests do not wait for a look, except the first one after three seconds
  without any, so that it is not answered with values from long ago. It waits
  10 seconds at most, and not at all while the server rests from a look, whose
  result it then gets. The server looks only while requests come or a
  change stream is open: an idle one sends no query. It never looks when no
  measure is bound, and with pg_improv there is no look at all.

  What it costs depends on the number of rows. Measured with one client that
  polls a window ten times a second (median answer 5 ms in every case):

  | | 100,000 rows | 1,000,000 rows |
  | --- | --- | --- |
  | A look | 0.06 s | 0.6 s |
  | Of one Postgres core, nothing changes | 6% | 20%, the most it takes |
  | Slowest answer, nothing changes | 7 ms | 7 ms |
  | SQL's change shows after | under 2 s | 5 to 13 s |
  | Slowest answer, a row changes every second | 0.2 to 0.5 s | about 4 s |

  The last row is the server reading the whole model again, which the request
  that finds the change waits for. That is the same with pg_improv, where a
  change in 1,000,000 rows shows after 3 to 12 seconds. The `/v1` routes that a
  GUI uses and the older ones each keep their own copy of the model and look
  for themselves, so clients of both kinds cost twice this.

When SQL leaves a table that cannot be read as the model binds it (two rows
for one cell, a dropped column), the server goes on serving the values from
before, logs why, and tries again when the table changes, or after a minute.

Either way SQL's value is never overwritten unseen. A write of a cell
whose row has changed since the server read it is refused with 409,
writing nothing; the server then reads the model again, so the answer to
the next request is current and the same write, sent again, goes through.
An undo is such a write too.

## Limits

| Limit | Default | Variable |
| --- | --- | --- |
| Request body | 1 MiB (413 above) | `IMPROV_MAX_BODY_BYTES` |
| Requests a minute, per caller | 600 (429 above, with `Retry-After`) | `IMPROV_RATE_LIMIT` (0 turns it off) |
| Edits per `/eval` or `/cells` | 10,000 (400 above) | |
| Cells per `/window` | 200,000 (400 above) | |
| A new name (category, item, measure, LAMBDA, view) | 500 characters (400 above) | |
| Request time | 30 s (408), including time queued for a slot; a write that has begun by then is finished and answered instead | |
| Requests in flight | 64; the rest queue. `/health` and `/openapi.json` take no slot | |
| Header read | 10 s | `IMPROV_HEADER_TIMEOUT_MS` |
| Response unread | 60 s in which the client takes none of it; the connection is then closed | |
| Connections open | the change streams' total plus 256, so 512; one address at most 128 fewer, so 384. One past either is closed unanswered | `IMPROV_MAX_STREAMS` moves both |
| Change streams open (`/v1/changes`) | 256 in all, 8 per caller (429 above) | `IMPROV_MAX_STREAMS` (the total) |

A name longer than 500 characters that a model already has (from a CSV
import, say) stays, and what it names can still be edited and renamed.

The rate limit is a token bucket per token name. A request without a valid
token (and every request in open mode) is counted against the client's IP
address instead. Behind a reverse proxy every client has the proxy's
address, so in open mode set the limit in the proxy. Public routes are not
limited.

**408 means that nothing was written**, so a write can be sent again.  What
such a request was doing may take a while longer to end (a calculation, or
a database that does not answer), and it keeps its slot until then: 64
requests stuck like that hold up the rest, which get 408 too, while
`/health` still answers.

The connection limits hold for everyone, with a token or not, so that
clients who open connections, or ask for a page and never read it, cannot
use up the server's memory or file descriptors.  An IPv6 client counts as
its /64 network.  Behind a reverse proxy every client has the proxy's
address and shares its 384 connections: enough for all 256 change streams
and 128 requests beside them.  A connection past that is an error to the
proxy (a 502 to its client), so limit each client there (nginx's
`limit_conn`).  The limits assume the usual 1,024 file descriptors: raise
that (`ulimit -n`, systemd's `LimitNOFILE`) together with
`IMPROV_MAX_STREAMS`.

A change stream is long-lived: it is not bound by the request time and
takes no in-flight slot, so open streams never hold up other requests.
The stream caps bound them instead, counted per principal (a token's
name). However many are open, the server reads the store's high-water
mark for other writers' changes once every 0.5 s, from one task, and
wakes the streams when it moves. That also counts as a request for the
looks at [bound tables](#bound-postgres-tables).

The server speaks HTTP/1.1 only.

Internal errors return `{"error": "internal error", "request_id": N}`; the
detail is logged to stderr under the same id.

## Audit log

Every write is logged as one JSON object per line: `POST /cells`, and
`/eval` with `"persist": true`. Refused writes are logged too, with the
status they got (401, 403, 400, 409, 408, …), except those over the rate
limit (429): so the log cannot grow faster than the limit lets writes in.
A write whose client hung up before the answer is logged like any other:

```json
{"ts":"2026-10-22T09:14:03.512Z","audit":"write","who":"loader","route":"POST /v1/measures/100/cells","model":"postgres://me@db/sales?model=plan","status":200}
```

`who` is the token's name (`unauthenticated` for a write without a valid
token, `anonymous` in open mode); `model` is the model path or URL with any
password removed. The log goes to stderr, or is appended to the file named
by `IMPROV_AUDIT_LOG`. Scheduler refreshes are not API writes and are logged
as plain lines.

## Deployment

**In a container.** Each release from 0.12 publishes
`ghcr.io/gburd/improv:<version>` (and `:latest`, amd64): `improv-server` and
the `improv` CLI on Debian trixie-slim, running as uid 10001 in `/data`,
listening on port 3000. It refuses to start without a token, and with a
token it refuses plain HTTP unless told otherwise. Either mount a
certificate:

```sh
podman run -d -p 3443:3000 -v "$PWD:/data" -v /etc/improv/tls:/tls:ro \
  -e IMPROV_API_TOKEN_FILE=/data/tokens ghcr.io/gburd/improv /data/sales.db \
  --tls-cert /tls/fullchain.pem --tls-key /tls/key.pem
```

or publish the port on the host's loopback for a proxy there, and say so:

```sh
podman run -d -p 127.0.0.1:3000:3000 -v "$PWD:/data" -e IMPROV_ALLOW_PLAIN=1 \
  -e IMPROV_API_TOKEN_FILE=/data/tokens ghcr.io/gburd/improv /data/sales.db
podman run --rm -v "$PWD:/data" --entrypoint improv ghcr.io/gburd/improv list /data/sales.db
```

`IMPROV_ALLOW_PLAIN=1` is needed even behind `-p 127.0.0.1:3000:3000`.
Inside the container the server must bind `0.0.0.0`, since a published port
reaches the container's network interface, not its loopback, so the server
cannot see that the host keeps the port off the network. The variable is
your statement that it does (`-p 127.0.0.1:…`, or a proxy on the host).
Without it the server stops with a message naming both ways out.

The directory must be writable by uid 10001, and the certificate and key
readable by it. Build the image yourself with `podman build -f
Containerfile .` from the repository.

The server stops on SIGTERM or Ctrl-C with exit status 0, within three
seconds: `docker stop`, `systemctl stop` and a terminal's Ctrl-C need no
kill timeout. A request still running after that is cut off; a write in it
is one store transaction, so it is saved whole or not at all.

### TLS

`improv-server` serves HTTPS itself with `--tls-cert FILE --tls-key FILE`:
the certificate chain in PEM (the server's certificate first, then any
intermediates) and its private key (PKCS#8, PKCS#1 or SEC1 PEM). Every
connection is then TLS 1.2 or 1.3, HTTP/1.1 over ALPN; a client that does
not speak TLS is dropped, and a handshake gets the header read timeout.
The certificate is read at startup: restart the server to renew it.

```sh
IMPROV_API_TOKEN_FILE=/etc/improv/tokens improv-server /srv/improv/sales.db 0.0.0.0:443 \
  --tls-cert /etc/letsencrypt/live/improv.example.com/fullchain.pem \
  --tls-key /etc/letsencrypt/live/improv.example.com/privkey.pem
curl -H "Authorization: Bearer $TOKEN" https://improv.example.com/v1/measures
```

Bearer tokens travel in a header, so they never cross a network in
cleartext by default. On an address that is not loopback, with tokens set
and no `--tls-cert`, the server refuses to start unless
`IMPROV_ALLOW_PLAIN=1` (for a container behind the host's loopback, above,
or a proxy elsewhere on a network you trust). Without tokens it refuses to
start there unless `IMPROV_ALLOW_OPEN=1`.

Or bind it to loopback and put a reverse proxy in front that terminates
TLS (and renews the certificate):

```sh
IMPROV_API_TOKEN_FILE=/etc/improv/tokens IMPROV_AUDIT_LOG=/var/log/improv/audit.log \
  improv-server /srv/improv/sales.db 127.0.0.1:3000
```

Caddy (it fetches and renews the certificate itself):

```text
improv.example.com {
	reverse_proxy 127.0.0.1:3000
	request_body {
		max_size 1MB
	}
}
```

nginx:

```nginx
server {
    listen 443 ssl;
    server_name improv.example.com;
    ssl_certificate     /etc/letsencrypt/live/improv.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/improv.example.com/privkey.pem;
    client_max_body_size 1m;

    location / {
        proxy_pass http://127.0.0.1:3000;
        proxy_http_version 1.1;
        proxy_read_timeout 35s;
    }
}
```

Keep the proxy's body limit at or below `IMPROV_MAX_BODY_BYTES`, and its read
timeout above the server's 30 s request time.

## A web front end

The web GUI ([The Web GUI](./web-gui.md)) is served by `--static`, and
the routes above are what it drives. They are there for anyone building
another front end too.

**Static files.** `--static DIR` serves the files under `DIR` at `/`,
beside the API: `/` and a directory are their `index.html`, `.wasm` is
`application/wasm`, and a path outside `DIR` (`..`, a symlink out) is a
404. A file is read from disk as it is sent; one replaced in the middle of
that ends the response early, and a reload gets the new one. The files are
public, like `/health`; the API calls the page makes still need their
tokens. Same-origin, the page needs no CORS.

```sh
IMPROV_API_TOKEN_FILE=/etc/improv/tokens improv-server sales.db 127.0.0.1:3000 --static ./web/dist
```

**CORS** is off by default: without it a browser lets only same-origin
pages call the API. To serve the page from elsewhere (a development
server, another host), list its origins, matched exactly:

```sh
IMPROV_CORS_ORIGINS=http://localhost:8080,https://ui.example.com improv-server sales.db
```

An allowed origin's preflight (`OPTIONS`) gets 204 with `GET, POST, PUT,
DELETE` and the `authorization`, `content-type`, `x-improv-session` and
`last-event-id` headers; its responses carry
`Access-Control-Allow-Origin`. Other origins get no CORS headers, so the
browser blocks them. `*` is refused, because a page from any site could
then use a visitor's token.

**Seeing changes.** `GET /v1/changes` is a Server-Sent Events stream.
Its first event is the current version, `{"version": "…"}`; after that,
one event per change the caller may see, carrying the changed cells
(inputs and the computed cells they moved) as the server computed them:

```text
id: 268435470
data: {"version":"268435470","cells":[{"measure":101,"at":[[1,10],[2,20]],"value":150},{"measure":102,"at":[[1,10],[2,20]],"value":1800}]}
```

A structural change, or another program's save, sends
`{"version": "…", "reload": true}`: re-read the structure and what is on
screen. A change the caller may see none of sends nothing. To resume
after a dropped connection, reconnect with `?since=<the last version>`
(or `Last-Event-ID`): the server sends what changed since, or a reload
when it no longer has the gap (it keeps the last 1,024 changes, and at
most 200,000 changed cells). A single change of more cells than that is a
reload. Each request also checks the store's
high-water mark (see [Writes](#writes)), so a client without the stream
sees other writers on its next request. A browser's `EventSource` cannot
send the `Authorization` header: read the stream with `fetch` instead,
as the web GUI does.

**Native clients.** `improv_client::remote` (the `remote` feature) is
the same model service for programs outside a browser: requests over
HTTP/1.1, the change stream on a thread of its own, resumed with
`?since=` after a dropped connection. Its URL is
`https://HOST[:PORT][/PREFIX]`, with `?sslrootcert=FILE` to trust only
the CA in that PEM file (a private CA); without it, the operating
system's CAs. The certificate is always verified, and its name checked.
`http://` is accepted only to this machine (`localhost`, `127.0.0.1`,
`::1`) and refused for any other host, so a token never crosses a
network in cleartext; there is no option to allow it. It follows no
redirect (the token stays with the host it was given for), refuses a
URL with a user name or password, and an `http://` URL does not go
through `*_PROXY` (only `https://` off this machine does, minus
`NO_PROXY`). An error it reports never carries the token, even when a
server or proxy echoes the request. `improv-gui https://…` and
`improv-tui https://…` are built on it. They are a reduced view in 0.15:
the GUI has the web GUI's commands (no graphs, printing, Inspector or
CSV wizard; the window says `server view`), the TUI one measure's grid
with edits, pages, pivoting and undo.

**Access.** Every GUI route asks the model's access policies, for each
measure, item and cell it touches, within what the token's scope allows
(see [Access policies](#access-policies)). A hidden measure, item or cell
is absent from every answer, and is refused exactly as one that does not
exist.

## Refresh scheduler

The scheduler refreshes `CALL` (external-function) measures in the
background. Refreshing runs code stored in the model, so it is **off by
default**.

| Variable | Meaning |
| --- | --- |
| `IMPROV_SCHEDULER=1` | Enable the scheduler. |
| `IMPROV_EXTFN_ALLOW` | Path to the allowlist file. |
| `IMPROV_SCHEDULER_TICK_SECS` | Tick period (default 5). |

The scheduler runs a function only if its digest is listed in the allowlist
file, one lowercase hex digest per line (`#` comments allowed). Other
functions are skipped, and a warning is logged. The digest is the SHA-256 of
the function name, a NUL byte and the body:

```sh
printf '%s\0%s' double 'result = args[0] * 2' | sha256sum
```

A refresh that fails (an error, or more than 5 seconds for one cell) leaves
the measure's cells as they were and does not stop the others.  It is tried
again after a minute.  Until it succeeds, `last_error` in
`GET /v1/scheduler/status` names the measure and says why, and so does the
log.  Edits do not wait for a running function; the cells it computes are
those for the values its arguments had when it started.

Scheduler refreshes always run in the `Restricted` sandbox, whatever the
function's `pure` flag says.
