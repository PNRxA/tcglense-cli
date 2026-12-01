# CLAUDE.md

Guidance for working in this repo.

## What this is

`tcglense` — a Rust CLI + TUI client for the [TCGLense](https://github.com/PNRxA/tcglense)
API. One-shot subcommands (clap) for scripting plus a ratatui TUI. It talks to the
public TCGLense HTTP JSON API (default origin `https://tcglense.com`).

## Layout

- `src/cli.rs` — the clap surface: the top-level `Command` enum. Each variant's args
  live next to its handler in `src/commands/<domain>.rs`.
- `src/commands/mod.rs` — `dispatch()` maps each `Command` to its handler.
- `src/commands/` — `catalog` (games/sets/cards/products/scan/images/keywords/art-tags/
  exports), `precons` (the published decklists that ship with a game's sets),
  `collection`, `wishlist`, `decks`, `tools` (the life tracker), `public`, `auth`,
  `misc` (health/config/openapi/update).
- `src/commands/holdings.rs` — a **shared engine** for the collection + wish-list
  surfaces, parameterised by a `Surface { base, batch_route, product_batch_route }`.
  Its paths are built by string concatenation off `base` (e.g. `{base}/cards/{id}`,
  `{base}/sets/{code}/drops`). The public collection/wish-list surfaces reuse it too.
- `src/client.rs` — thin async HTTP layer (auth header, one-shot 401 refresh — and,
  for OAuth, a proactive refresh near expiry — persisting a rotated pair before the
  replay). An OAuth credential is bound to the origin of its token endpoint: it is
  never presented to (or refreshed for) a base URL on another origin. A refresh
  token refused with `invalid_grant` (and not explained by a concurrent rotation) is
  marked `grant_gone` on disk and never presented again. OAuth protocol requests go
  through `oauth_http`, which follows no redirects.
- `src/config.rs` — the `0600` config file (written via temp file + rename, through
  any symlink; read-modify-writes go through `Config::update`, which holds an
  advisory lock on a sibling `.config.json.lock`) and the stored credential `Auth`,
  tagged by `kind`: `oauth` (`tcglense login`, the default; `--oauth` requires it:
  a delegated `tcgo_`/`tcgr_` grant with its client id, granted scope and the
  token/revocation endpoints, re-checked against the base URL's origin before each
  use), `session` (`tcglense login --session`, also the fallback on a server without
  OAuth: session JWT + the site's refresh cookie; the only kind session-only routes
  accept), `api_key` (`tcgl_`). Parsing is forward-tolerant: an unknown `kind` loads
  as signed out (and is kept on save), unknown top-level fields survive saves.
- `src/commands/auth.rs` — `route_login` is the pure login decision (OAuth by
  default; session fallback only when discovery says OAuth is not offered and
  neither `--oauth` nor `--read-only` was given).
- `src/weblogin.rs` — the browser half of both sign-ins: the loopback listener,
  PKCE secrets (hex challenge for the site flow, S256 for OAuth) and callback
  validation (`state`, plus `iss` for OAuth). One listener; don't fork it.
- `src/oauth.rs` — the OAuth 2.1 protocol steps (discovery, registration, authorize
  URL, code exchange, refresh, revocation) and the pure rules around a stored grant,
  incl. `on_disk`: before spending or giving up on a refresh token, and before
  persisting a rotated pair, compare with the config — unless it still holds this
  grant and refresh token, what is on disk is newer (a pair another `tcglense`
  process rotated, a new login, an API key, a logout) and wins. The OAuth endpoints are
  intentionally absent from the server's OpenAPI document, so they never show up in
  `scripts/api-endpoints.txt`.
- `src/models.rs` — wire types.

Because many request paths are assembled dynamically (the holdings engine, and the
`decks.rs` base concat), a plain grep for a literal path will under-count coverage —
trace the `format!(...)` construction when auditing what the CLI calls.

## Dev

```sh
cargo fmt --all
cargo clippy --all-targets -- -D warnings
cargo build --locked
cargo test --locked
```

CI (`.github/workflows/ci.yml`) runs fmt + clippy + build + test. Releases are cut with
`scripts/release.sh` (bumps the version, tags, publishes the GitHub Release, whose
workflow builds and attaches per-platform binaries).

## Staying in sync with the API

The CLI aims to cover the whole documented API surface. The API publishes a versioned
OpenAPI document at `/api/openapi.json`; `scripts/api-endpoints.txt` is the committed
baseline of what the CLI covers (as of the last update) — one line per operation, per
query parameter and per JSON request-body field:

```
GET /api/games/{game}/cards           the operation
GET /api/games/{game}/cards ?sort     a query parameter
POST /api/decks/{game} +folder_id     a request-body field
```

The parameter lines matter: an endpoint that grows a filter or a body field is a gap
just as surely as a whole new route, and a route-only baseline can't see it (that is
how the life tracker's counters and the deck maybeboard were missed while the route
list matched exactly).

**Run the drift check to see whether the API has grown past the CLI:**

```sh
scripts/check-api-drift.sh                 # diff live prod API against the baseline
scripts/check-api-drift.sh http://localhost:5173   # check against a local/self-host API
scripts/check-api-drift.sh --update        # rewrite the baseline to match live
```

It fetches the live spec, flattens it to the line shapes above, diffs that against the
baseline, and lists anything the API has that the baseline lacks (a likely **missing
command or flag**) or that the baseline has but the API dropped. It exits non-zero on
drift, so it can gate CI or run on a schedule. Requires `curl` + `jq`.

Note the spec labels some genuine query parameters `in: path` (the goldfish/stats
options), so the script treats a parameter as a query parameter when the path template
has no `{placeholder}` for it, rather than trusting the label.

That check is **request-side only**: it says nothing about response schemas. Because
`--json` re-serialises the typed structs in `src/models.rs`, a response field a struct
doesn't model is silently dropped from the CLI's output — that is how
`CardDetailResponse`'s printing-level fields, the search `sets` group and `usd_etched`
were missed while the request-side baseline was clean. The companion check covers
that side:

```sh
scripts/check-schema-drift.py                      # diff live prod response schemas against src/models.rs
scripts/check-schema-drift.py http://localhost:5173   # against a local/self-host API
scripts/check-schema-drift.py path/to/openapi.json    # against an already-downloaded spec
```

It parses every `pub struct` in `src/models.rs` (honouring `#[serde(rename)]`,
`#[serde(default)]` and `#[serde(flatten)]`), pairs each with its component schema
(same name, then `<Name>Response`, then the `ALIASES` table in the script) and reports
schema properties the struct lacks (**MISSING**, dropped from `--json`), struct fields
the schema dropped (**STALE**), nullable / not-required properties modelled as a bare
non-`Option` field (**NULLABILITY**, fails to decode), type and nested-ref mismatches,
and response schemas no struct models at all (**UNMODELLED**). There is no baseline to
refresh: the structs are the baseline. It exits non-zero on drift, needs only Python 3.
When it flags a **MISSING** field, add it to the struct (with `#[serde(default)]` if
older self-hosted APIs may omit it) and render it where the command prints that type;
when a struct is renamed upstream, extend `ALIASES`.

When it flags a new endpoint: add the command (an arg struct + handler in the right
`src/commands/*.rs`, a `Command` variant in `src/cli.rs`, a dispatch arm in
`src/commands/mod.rs`, a wire type in `src/models.rs` if needed, and a README example),
then re-run with `--update` to refresh the baseline. A good template is any small
read command — e.g. `catalog::rulings` (`GET /api/games/{game}/cards/{id}/rulings`).
When it flags a bare `?param` / `+field` on an operation that already has a command,
the fix is usually a new flag threaded into that handler's existing query/body build.

An endpoint that exists more than once — under `/api/decks/{game}/{deck_id}`, under
`/api/u/{handle}/decks/{deck_id}`, and again over a published decklist under
`/api/games/{game}/precons/{slug}` — gets one handler taking the deck's base path, which
`public.rs` and `precons.rs` reuse (see `decks::{legality,bracket,stats,goldfish,tokens,combos,mana,pricing,roles}`, and
`decks::add_to_collection`, which takes the full write path the same way), the
same way the holdings engine is parameterised by `Surface`.
