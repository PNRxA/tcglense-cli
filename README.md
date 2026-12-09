# TCGLense CLI (`tcglense`)

A Rust command-line client **and** interactive TUI for the
[TCGLense](https://github.com/PNRxA/tcglense) API. It covers the whole public API
surface — the card catalog, sealed products, preconstructed decks, your collection,
wish list and decks, API-key management, and public sharing — through both one-shot
commands (for scripting/piping) and a keyboard-driven terminal UI (for browsing).

- **Stack:** Rust 2024 · [clap](https://docs.rs/clap) (commands) ·
  [reqwest](https://docs.rs/reqwest) + rustls/ring (HTTP) ·
  [ratatui](https://ratatui.rs) (TUI) · [tokio](https://tokio.rs).
- **Talks to** the [TCGLense API](https://github.com/PNRxA/tcglense) — defaults to the
  production origin `https://tcglense.com`; point it at a self-host or local dev with
  `--url` / `TCGLENSE_URL` or `tcglense config url <URL>`.

## Install

**Prebuilt binaries** for Linux, macOS, and Windows are attached to every
[release](https://github.com/PNRxA/tcglense-cli/releases) — download the archive for
your platform, extract it (`tar -xzf …` on Unix), and put `tcglense` on your `PATH`.
On macOS the first launch may be blocked by Gatekeeper — see
[macOS Gatekeeper warning](#macos-gatekeeper-warning) below.

**From source** (needs [Rust](https://rustup.rs/)):

```sh
cargo install --git https://github.com/PNRxA/tcglense-cli   # installs `tcglense`
# or, in a clone:
cargo build --release        # binary at target/release/tcglense
```

### macOS Gatekeeper warning

The macOS release binaries aren't code-signed with an Apple Developer ID or notarized by
Apple. When you download a release archive **in a browser**, macOS tags it with a
`com.apple.quarantine` flag, and on macOS 15 (Sequoia) or later the first launch of the
un-notarized binary is blocked with:

> Apple could not verify “tcglense” is free of malware that may harm your Mac or
> compromise your privacy.

(macOS 14 and earlier word it *“… can't be opened because the developer cannot be
verified.”*) This is Gatekeeper reacting to the missing notarization, not a sign that the
binary is actually unsafe — the source and the release workflow that builds it are public.
Any one of these gets you running:

- **Extract in a terminal (simplest).** The quarantine flag sits on the downloaded
  `.tar.gz`; the command-line `tar` tool doesn't copy it onto the extracted files (only
  Finder's Archive Utility does), so the binary is never quarantined and Gatekeeper stays
  quiet:

  ```sh
  tar -xzf ~/Downloads/tcglense-*-aarch64-apple-darwin.tar.gz
  ./tcglense --version
  ```

- **Already extracted by double-clicking?** Strip the quarantine flag off the binary:

  ```sh
  xattr -d com.apple.quarantine ./tcglense   # or: xattr -c ./tcglense
  ```

  (`xattr -d` prints a harmless “No such xattr” if the flag was never set; `xattr -c`
  clears every extended attribute and never complains.)

- **Prefer clicking?** Try to run `./tcglense` once so it gets blocked, then open **System
  Settings → Privacy & Security**, scroll to **Security**, and click **Open Anyway** next
  to the “tcglense was blocked” message (authenticate, then run it again). On Sequoia the
  old right-click → *Open* shortcut was removed, so this button is the GUI route.

- **Build or self-update instead.** Binaries macOS never sees as “downloaded from the
  internet” are never quarantined, so these skip the warning entirely:
  `cargo install --git https://github.com/PNRxA/tcglense-cli` (compiled locally), and
  `tcglense update`, whose self-updater fetches over HTTPS rather than through a browser.

## Updating

`tcglense` updates itself from the latest GitHub release:

```sh
tcglense update            # download + install the latest release (prompts first)
tcglense update --check    # only report whether a newer version is available
tcglense update -y         # update without the confirmation prompt
tcglense --version         # show the installed version
```

After an ordinary command it also runs a throttled (once/day), best-effort check for a
newer release and prints a one-line notice to stderr when one exists — only to an
interactive terminal (never when output is piped or redirected). Silence it with
`TCGLENSE_NO_UPDATE_CHECK=1`.

## Authentication

The CLI supports every credential the API offers:

| Model | How | Notes |
|-------|-----|-------|
| **OAuth** (the default browser sign-in) | `tcglense login` | The standard OAuth 2.1 flow (discovery, dynamic client registration, PKCE S256) against the server's authorization server. You approve the CLI on the site's consent page — the password is entered on the website, never in the terminal — optionally as read-only, and it gets a scoped, revocable grant that is listed under **Connected apps** on the **API & apps** page (account menu → API & apps). Works on every route an API key works on; a read-only grant gets `403` on writes, and the session-only commands (`api-keys …`) refuse it. Refreshes itself (tokens rotate on every refresh). On a server without OAuth, `tcglense login` falls back to the full-session sign-in. |
| **Web session** (full-session browser sign-in) | `tcglense login --session` | Opens your browser to the TCGLense sign-in page and captures the result on a temporary `127.0.0.1` loopback listener (the OAuth 2.0 native-app flow, RFC 8252, with PKCE). Stores a short-lived access token **and** the opaque refresh token; the CLI silently refreshes on expiry. This is the full-access credential: the only one that can manage API keys. |
| **API key** (`tcgl_…`) | `tcglense auth key tcgl_…` | Programmatic, per-user; scoped `read` or `read_write`. A read-only key gets `403` on writes. Mint one with `tcglense api-keys create` (signed in with `--session`). Best for headless/CI where no browser is available. |

Credentials are stored in `~/.config/tcglense/config.json` (mode `0600`; override
with `--config <path>` or `$TCGLENSE_CONFIG`; a symlinked config stays a symlink —
the file it points to is updated). For a one-off call without touching stored
state, pass `--api-key tcgl_…`, `--token <bearer>`, or the matching
`TCGLENSE_API_KEY` / `TCGLENSE_TOKEN` env vars (`tcglense login` refuses to run while
one is set, since the new sign-in could not be stored; `login --session` keeps its
old behaviour of using the session for that one invocation only).

```sh
tcglense login                                     # OAuth sign-in (read + modify); session fallback
tcglense login --read-only                         # OAuth, read-only access (never falls back)
tcglense login --oauth                             # require OAuth: fail if the server lacks it
tcglense login --session                           # full session (needed for `api-keys …`)
tcglense login --no-browser                        # print the URL instead (headless / SSH)
tcglense whoami                                    # GET /api/auth/me
tcglense login --session && tcglense api-keys create "my laptop" --scope read_write --use-key
tcglense status                                    # show base URL + credential
tcglense logout
```

The sign-in page is on `<base-url>`, so `tcglense login` targets whichever origin
`--url` / `TCGLENSE_URL` points at (the production site by default). For local dev,
point it at the web origin that serves the SPA and proxies `/api` (e.g.
`tcglense config url http://localhost:5173`), not the bare API port. On a headless
box, use `--no-browser` and open the printed URL on another device, or authenticate
with an API key instead.

### OAuth sign-in (the default) and `--session`

`tcglense login` signs the CLI in as a **connected app** rather than as you:

- You choose read-only or read-and-modify on the consent page (`--read-only` asks
  for read-only up front; the page can also narrow a read-and-modify request), the
  grant shows up under *Connected apps* on the *API & apps* page, and revoking it
  there signs the CLI out without touching your other sessions. `tcglense status`
  reports it as `OAuth, read-only` or `OAuth, read and modify`.
- **What needs `--session`.** The server refuses delegated credentials (OAuth grants
  and API keys) with a `403` on its session-only routes. Of the routes the CLI
  calls, that is API-key management (`tcglense api-keys list | create | revoke`);
  the rest of the session-only surface — approving OAuth consent and managing
  connected apps, price alerts and release heads-ups, and the online play table —
  has no CLI command. Account settings the CLI does expose (`currency`,
  `username set`) work with a read-and-modify grant. For `api-keys …`, sign in with
  `tcglense login --session`.
- **Servers without OAuth.** OAuth is opt-in for self-hosters (`OAUTH_ENABLED=true`),
  and older servers lack it. When discovery finds no OAuth metadata — a `404`, or a
  web page where the `/.well-known/oauth-authorization-server` document should be
  (what a server that also serves the web app answers) — plain `tcglense login` says
  *This server doesn't offer OAuth sign-in; using the full-session sign-in instead.*
  on stderr and runs `--session`'s flow. `--oauth` and `--read-only` never fall back
  (a full session can't be limited to read-only): they fail with *OAuth is not
  enabled on this server*. An unreachable server, a `5xx` or a redirect is an error,
  never a fallback.
- The CLI's base URL must be the server's public origin (its OAuth issuer); OAuth
  requests are never redirected, and OAuth endpoints on any other origin are refused.
- **A sign-in belongs to its server.** The OAuth grant is only ever presented to the
  origin it was issued by: with `--url` (or `TCGLENSE_URL`, or `config url`) naming
  another server, requests go out without it, and a command that needs it fails
  with a message naming the server the sign-in belongs to. If you signed in with
  `--url`, the CLI tells you to run `tcglense config url <that URL>` to make it the
  default. (Session and API-key credentials are not bound this way.)
- `--no-browser` and `--json` work for both flows. Under `--json` the prompts go to
  stderr, and stdout carries the signed-in `User` object (`{id, email, …}`) for
  either flow; an OAuth sign-in adds `credential` (`"OAuth, read and modify"`) and
  `scope` (`"read write"` / `"read"`) to it. No token is ever printed.
- Access tokens last an hour and refresh themselves; refresh tokens rotate on every
  use, and the rotated pair is saved (atomically) before the request is retried, so
  several `tcglense` processes sharing one config are safe — and a pair is never
  saved over a credential another process stored or removed meanwhile. If the grant
  has been revoked, the first command that needs it says so and tells you to run
  `tcglense login` again; the stored credential is kept but marked, so later
  commands fail at once (and public commands aren't slowed down) instead of asking
  the server again. `tcglense status` shows it as no longer valid.
- `tcglense logout` revokes the grant on the server (it disappears from *Connected
  apps*) and then clears it locally. If the server can't be reached, the local
  credential is still cleared and a warning says the grant may remain — remove it
  from the API & apps page. Signing in again (either flow) or storing an API key with
  `tcglense auth key` revokes the previous OAuth grant once the new credential is
  stored, so repeated logins don't pile up connected apps.
- **Downgrading.** A config holding an OAuth sign-in can't be read by releases
  before this feature (v0.2.9 and older fail every command with *unknown variant
  `oauth`*). Run `tcglense logout` before downgrading, or delete the config file. From
  this version on, a credential written by a newer release that this one doesn't
  understand is treated as signed out, with a warning, and kept as is.

`tcglense config show --json` never prints a stored secret: tokens read
`"<redacted>"`, an API key only its `tcgl_…` prefix, and the credential carries
`"redacted": true`. To get at the raw value, read the file at `tcglense config path`.

## One-shot commands

Every command accepts `--json` for machine-readable output (ideal for `jq`
pipelines); the default is human-friendly tables.

```sh
# Catalog (public — no auth needed)
tcglense games
tcglense sets mtg
tcglense set mtg blb --cards -q 't:creature c:g' --sort price --dir desc
tcglense set mtg sld --drops --drop 'happy'          # Secret Lair drops, filtered by title
tcglense releases mtg --from 2026-10-01 --to 2026-12-31   # what lands in a window, with what it ships
tcglense cards mtg -q 'lightning bolt' --sort price --dir desc
tcglense cards mtg -q 'kw:flying' --preview --limit 8     # first rows only, no (expensive) total
tcglense search mtg 'sol ring'                      # cards, sets, products, precons + keywords by name
tcglense card mtg <card-id>                          # detail, incl. per-format legality
tcglense prices mtg <card-id> --range 1y
tcglense prints mtg <card-id>
tcglense rulings mtg <card-id>
tcglense combos mtg <card-id>                        # the Commander Spellbook combos it's a piece of
tcglense sealed mtg <card-id>
tcglense products mtg --set blb --sort price --dir desc
tcglense product mtg <product-id> contents
tcglense product mtg <product-id> cards -q 't:creature' --sort price --dir desc
tcglense product mtg <product-id> cards --component <name>   # one unlisted box component (see `sections`)
tcglense product mtg <product-id> ev                  # expected value of one copy, per booster + sheet
tcglense product mtg <product-id> open --seed 42 --copies 2   # simulated opening (same seed, same packs)
tcglense precons mtg list --type 'Commander Deck'     # decklists that ship with the sets
tcglense precons mtg groups --group set --set tmc     # bucketed by set (or by --group type)
tcglense precons mtg facets                           # the deck types + sets that have precons
tcglense precons mtg show turtle-power-tmc            # header, value, every card, the product
tcglense precons mtg bracket turtle-power-tmc         # estimated Commander bracket (1–5)
tcglense precons mtg goldfish turtle-power-tmc --seed 42
tcglense precons mtg tokens turtle-power-tmc          # the tokens + emblems the decklist makes
tcglense precons mtg combos turtle-power-tmc          # combos it assembles, and near-misses
tcglense precons mtg mana turtle-power-tmc            # colour requirements vs. its sources
tcglense precons mtg roles turtle-power-tmc           # ramp / draw / removal / wipes / …
tcglense precons mtg containing <card-id>            # the precons that include a card
tcglense precons mtg copy turtle-power-tmc            # clone it into your decks (auth required)
tcglense precons mtg add-to-collection turtle-power-tmc   # record the cards you just bought
tcglense keywords mtg --full                         # the rules glossary
tcglense formats mtg --popular                       # formats legality is tracked for
tcglense art-tags mtg -q squirrel                    # tags the `art:` filter matches
tcglense art-tags mtg --card <card-id>               # what this artwork depicts
tcglense export cards mtg -q 't:goblin' -o goblins.txt   # whole result set as a .txt list
tcglense export set mtg blb --format names

# Collection (auth required)
tcglense collection mtg summary
tcglense collection mtg list -q 'is:foil'
tcglense collection mtg list --min-copies 4 --finish regular   # playsets you own in paper-regular
tcglense collection mtg breakdown                    # value by rarity/colour/type/finish + top ten
tcglense collection mtg set <card-id> --qty 4 --foil 1
tcglense collection mtg add <card-id> --qty 1
tcglense collection mtg adjust <card-id> --qty -1 --foil 1   # atomic signed change, server-side
tcglense collection mtg import --provider archidekt --source <url> --mode merge
tcglense collection mtg import-text list.txt --mode merge   # or pipe a paste on stdin
tcglense collection mtg export --format archidekt -o backup.csv
tcglense collection mtg export-cards -q 'is:foil' -o foils.txt
tcglense collection mtg movers --window week
tcglense collection mtg value-change --window month  # cards / sealed / total: value, baseline, change
tcglense collection mtg sets --bulk-max 200          # split bulk at $2/card instead of $1
tcglense collection mtg products list

# Wish list (mirrors the collection card ops)
tcglense wishlist mtg set <card-id> --qty 1
tcglense wishlist mtg adjust <card-id> --qty -1       # want one fewer copy
tcglense wishlist mtg export-cards -o shopping-list.txt
tcglense wishlist mtg buy-list --set blb             # bulk-buy rows with TCGplayer product ids
tcglense wishlist mtg buy-list --json                # unfiltered: the whole list, sealed included
tcglense wishlist mtg breakdown                      # what the wants are worth, by facet
tcglense wishlist mtg visibility set true            # share your wish list publicly

# Decks
tcglense decks mtg list
tcglense decks mtg create "Mono-Green Stompy" --format commander
tcglense decks mtg show <deck-id>
tcglense decks mtg card <deck-id> set <card-id> --section <section-id> --qty 1
tcglense decks mtg export <deck-id> --format moxfield-text
tcglense decks mtg needed --mode card                # cards your decks want but you don't own
tcglense decks mtg needed --deck <deck-id>           # one deck's share of that shortfall
tcglense decks mtg buy-list --deck <deck-id>         # the same list as bulk-buy rows
tcglense decks mtg sections <deck-id> add "Considering" --maybeboard
tcglense decks mtg legality <deck-id>                # verdict against the deck's own format
tcglense decks mtg bracket <deck-id>                 # estimated Commander bracket, and why
tcglense decks mtg stats <deck-id> --card 'Sol Ring' # curve, colours, types + draw odds
tcglense decks mtg goldfish <deck-id> --mulligans 1 --bottom <card-id>   # sample opener
tcglense decks mtg tokens <deck-id>                  # tokens + emblems to bring besides the deck
tcglense decks mtg combos <deck-id>                  # combos it assembles, and near-misses
tcglense decks mtg mana <deck-id>                    # colour requirements vs. its sources
tcglense decks mtg pricing <deck-id>                 # where the value is + cheaper printings
tcglense decks mtg roles <deck-id>                   # ramp / draw / removal / wipes / …
tcglense decks mtg suggestions <deck-id>             # cards you own that this deck could play
tcglense decks mtg diff <deck-id> <other-deck-id>    # what changed between two of your decks
tcglense decks mtg copy <deck-id>                    # duplicate it (private, same folder)
tcglense decks mtg add-to-collection <deck-id>       # own the singles (adds on top; not idempotent)
tcglense decks mtg containing <card-id>              # your decks that run (or consider) a card

# Life tracker (auth required)
tcglense life mtg start --player 'Alice,deck=12' --player 'Bob,commander=<card-id>'
tcglense life mtg start --player Alice --player Bob --counter commander_damage --counter poison
tcglense life mtg adjust <session-id> <player-id> --delta -3
tcglense life mtg adjust <session-id> <player-id> --counter poison --delta 1
tcglense life mtg adjust <session-id> <player-id> --counter commander_damage --from <player-id> --delta 3
tcglense life mtg update <session-id> --no-counters   # track life only
tcglense life mtg show <session-id>                  # seats, counters + the whole history
tcglense life mtg undo <session-id> <event-id>       # drop one change, re-derive the seat
tcglense life mtg finish <session-id> --winner <player-id>
tcglense life mtg start --from <session-id>          # rematch the same pod
tcglense life mtg records                            # per-deck win/loss record

# Public sharing (reads need no auth; `deck … copy` does)
tcglense public alice-0001 profile
tcglense public alice-0001 collection mtg summary
tcglense public alice-0001 collection mtg products list
tcglense public alice-0001 wishlist mtg summary
tcglense public alice-0001 wishlist mtg list --finish foil    # only what they want in foil
tcglense public alice-0001 collection mtg sets --bulk-max 200
tcglense public alice-0001 decks
tcglense public alice-0001 deck <deck-id> legality
tcglense public alice-0001 deck <deck-id> bracket
tcglense public alice-0001 deck <deck-id> stats
tcglense public alice-0001 deck <deck-id> goldfish --seed 42
tcglense public alice-0001 deck <deck-id> tokens
tcglense public alice-0001 deck <deck-id> combos
tcglense public alice-0001 deck <deck-id> mana
tcglense public alice-0001 deck <deck-id> pricing
tcglense public alice-0001 deck <deck-id> roles
tcglense public alice-0001 deck <deck-id> copy       # clone a public deck into your own
tcglense public alice-0001 deck <deck-id> add-to-collection   # "I bought the singles for this list"

# Server / meta
tcglense health
tcglense server-config
tcglense currencies
tcglense openapi -o openapi.json
```

Run `tcglense <command> --help` for the full option list of any command.

## Interactive TUI

Run `tcglense` with no subcommand (or `tcglense tui`) to launch the terminal UI:

```
tcglense
```

- Pick a game → choose **Browse sets**, **Search cards**, **Collection**,
  **Wish list**, **Decks**, or **Account**.
- `↑`/`↓` (or `j`/`k`) move · `Enter`/`→` open · `Esc`/`←`/`⌫` back · `q` quit · `?` help.
- On card lists: `n`/`p` page, and (signed in) `+`/`-` adjust owned counts, `f`/`F`
  the foil count, `w` add to the wish list.
- On collection/wish-list views: `+`/`-`, `f`/`F`, and `r` to remove a holding.

## Global flags

| Flag | Env | Meaning |
|------|-----|---------|
| `--url <URL>` | `TCGLENSE_URL` | API base URL (default `https://tcglense.com`). |
| `--api-key <tcgl_…>` | `TCGLENSE_API_KEY` | Use an API key for this call (not persisted). |
| `--token <bearer>` | `TCGLENSE_TOKEN` | Use a raw bearer token for this call (not persisted). |
| `--config <path>` | `TCGLENSE_CONFIG` | Config file location. |
| `--json` | — | JSON output instead of tables. |

## Development

```sh
cargo fmt --all
cargo clippy --all-targets
cargo build
cargo test
```

Cutting a release: `./scripts/release.sh` bumps the version, tags `vX.Y.Z`, pushes, and
publishes the GitHub Release, whose workflow builds and attaches the per-platform
binaries.

## License

[MIT](./LICENSE). Part of the [TCGLense](https://github.com/PNRxA/tcglense) project.
