# Rewrite the Context Reader server in Rust

Status: on 2026-11-29 the owner said to commit and start the rewrite, without a separate review of this document.
This covers local work and commits, not pushing or changing production. "My call" marks choices the owner hasn't made
explicitly.

## Intent

Replace `server.py` (1,260 lines of Python) with a Rust server. Readers shouldn't notice the switch.

The owner asked for a Rust rewrite, then confirmed that it covers the server only and that the frontend stays in
JavaScript. They didn't say why they want Rust. Matching today's behavior was proposed as the goal, and the owner
then picked approach A. Don't assume goals such as lower memory use, and don't trade away compatibility for them.

## Goals

1. `public/` works unchanged against the Rust server.
2. Existing passwords, sessions, passkeys, libraries, books, covers and reading positions keep working, with no
   data migration.
3. Rollback works: after Rust has written to the data folder, `server.py` can still read and use it.
4. The same HTTP tests pass against both servers, and the existing browser specs pass against Rust.
5. The VPS runs a Linux binary instead of a Python venv. Caddy, Cloudflare, the port, the `reader` user and the
   systemd sandboxing stay as they are.

## Non-goals

- Changing the frontend or adding features, API endpoints or a database.
- Adding HTTP range requests, in-app password changes, or other items under "Known limits" in the README.
- Fixing today's race when a command-line account change and the running server write the same file at once.

## Anti-goals (these would make it a failure)

- Someone has to reset a password, sign in again or add a passkey again because of the switch. If existing passkeys
  can't be supported, stop and ask the owner.
- Python and Rust servers run against the same live data folder at once. Their locks don't cover each other.
- The Rust server caches users, sessions or the library so that `add-user` or `set-password` needs a restart.
- Tests are weakened to let Rust pass. An intentional difference must be listed in this document.

## Baseline

The baseline is the working tree as of 2026-11-29, including uncommitted changes to `README.md`, `public/app.js`,
`public/index.html`, `server.py` and `tests/test_server.py`. They add the Gutenberg mirror and catalog fallback and
extend Wikisource search beyond Russian and Romanian. The owner agreed they're part of the port. Run the current
tests, then commit these changes separately before starting. If the tests fail, report it rather than porting a
broken baseline. "`public/` unchanged" means unchanged from that commit.

`server.py` at that commit defines the behavior, including error text and status codes. The README helps explain it,
but the code takes precedence. The sections below highlight what's easy to miss; they don't replace the code.

## Approaches

- **A. Test first, then switch once (picked by the owner).** Build HTTP tests that run against either server, get
  them passing on Python, build the Rust server (axum, async) until it passes them too, then switch. This checks
  both servers the same way and keeps rollback simple. The cost is doing the test work first, making small changes
  to Python, and shipping nothing until the port is complete.
- **B. Move one part at a time behind a Rust proxy.** Releases are smaller, but this needs two services and
  temporary proxy code. Routes that write the same JSON file have to move together.
- **C. Port function by function with blocking threads.** This is easiest to compare with Python, but it keeps
  today's structure, and tests written alongside the port could repeat its mistakes. Lookup cancellation would
  still depend on a failed write.

Recommendation, accepted by the owner: A. Sign-ins and saved libraries are the costliest things to break, and B's
smaller releases don't justify two services for an app this size.

## Order of work

1. Commit the baseline.
2. **Passkey check, before the rest of the port.** See "Passkeys" below. This settles the biggest unknown early.
3. Make Python's outside addresses configurable, build the HTTP tests and fakes, and pass them on Python. Check
   the browser specs on Python too.
4. Build the Rust server until it passes the same tests, then run the browser specs and compatibility tests.
5. Update deployment and the README. Rehearse, then ask the owner before switching the live service.

The passkey check is the first task of the approved build, so its code can be kept if it meets normal standards.

## HTTP behavior to match

Keep every route and method in `Handler.dispatch`, including `HEAD` for static files and book files/covers.

- **Responses:** match status codes, JSON fields, types, values and error messages. Match `Content-Type`, cookies,
  caching headers, `ETag`/304 behavior, CSP, `Service-Worker-Allowed`, `X-Content-Type-Options` and
  `Referrer-Policy` wherever Python sends them. JSON spacing and key order, `Server`, `Date`, connection
  handling and HTTP framing can differ. ETag values can differ too, but must change when the file does.
- **Malformed requests:** for JSON the Rust parser rejects but Python accepts (such as `NaN`), returning 400 is an
  allowed difference. The text of JSON parser errors can differ, but the status and `{"error": ...}` shape can't.
  Requests that crash Python's handler without a response don't need to be reproduced. Return a suitable
  400-level response instead. Don't turn requests that work today into errors.
- **Limits:** books can be up to 100,000,000 bytes, covers 8 MiB and JSON 64 KiB. Keep today's status codes.
  Stream uploads to a `.part` file, rename the file when complete, and clean up after interruptions. axum's default
  body limit is lower, so set limits per route.
- **Files:** block path traversal, including encoded paths and symlinks that leave `public/`. My call: stream book
  downloads instead of loading the whole file into memory. The response must still include `Content-Length`.
- **Sessions:** keep the `cr_session` cookie, its attributes and the one-year limit. Add `Secure` only when
  `X-Forwarded-Proto` is `https`.
- **Throttling:** keep 10 failures per IP in 15 minutes, shared by password and passkey sign-ins, and the 0.5 s
  delay after a wrong password. Find the IP in today's order: `X-Real-IP`, the last `X-Forwarded-For` entry, then
  the socket. The delay and scrypt must not block async worker threads.
- **In-memory state:** failed sign-ins, passkey challenges, and lookup and store caches still reset on restart.
  Keep their current limits and lifetimes.

## Data compatibility

Keep the current files and layout under `READER_DATA`: `users.json`, `sessions.json`, `library.json`, `books/`,
`covers/`, `store-covers/` and `pg_catalog.csv.gz`.

- Read JSON state from disk when needed, as Python does, so command-line account changes apply immediately. A
  missing file means `{}`. A corrupt file must cause an error, never be treated as empty and overwritten.
- Use one process-wide lock for each read-change-write. Write a temporary file in the same folder, then rename
  it over the original. Don't hold the lock while waiting on the network. (Python's `book()` reads a PATCH body
  under its lock. Rust should read the body first, but still return 404 for a missing or unowned book before
  reporting a bad body.)
- Preserve unknown fields at every level when rewriting a record. Timestamps are milliseconds and can be integers
  or floats. Optional fields can be absent or `null`, and audiobooks have no `file`.
- Keep `clean_patch` rules: string, number, integer and boolean fields accept only the types Python accepts. `null`
  is allowed, booleans don't count as numbers, and strings are cut to 2,000 Unicode characters, not bytes.
- **Names:** `users.json` keys use Python's `str.casefold()`. Use full Unicode case folding, because
  lowercasing gives different results for names such as `Straße`. Search uses case folding too. Python and Rust
  regexes also treat `\w` differently, so test accented, Cyrillic and combining characters.
- **Passwords:** scrypt with n=2^14, r=8, p=1 and 32 output bytes. The salt and hash are stored as hex. Compare
  hashes in constant time.
- **Sessions:** store only the SHA-256 hex of the cookie token. New tokens use 32 random bytes, base64url-encoded
  without padding. IDs are 8 random bytes in hex.
- The first account created through the app still adopts books that have no owner. `add-user` doesn't do this.

## Passkeys

Stored passkeys contain `id` and `key` (base64url without padding; `key` is the raw COSE public key), `count`,
`name`, `created` and sometimes `lastUsed`. Keep this format so Python can still use it after a rollback.

**Check this first:** create passkeys through the current Python code, then verify sign-ins for them in Rust using
only the stored fields. Also register a passkey in Rust and verify its sign-in in Python. Cover every key algorithm
that `webauthn==3.0.1` offers by default when a passkey is created, since the stored keys could use any of them.

- Try `webauthn-rs` first. Its opt-in `danger-credential-internals` feature converts its own credential types. It
  hasn't been confirmed that this can load raw COSE keys or support sign-in without a username. Any
  details it needs but we don't store must have safe, justified values. Don't invent security properties.
- If it doesn't fit, use a maintained lower-level WebAuthn verification library with established cryptography
  libraries. Don't implement cryptographic primitives. If neither option works, stop and ask the owner.
- **Result of the check:** `webauthn-rs-core` 0.6.2 works for ES256 and RS256 but rejects every EdDSA key, so the
  lower-level option, `passkey-auth`, checks EdDSA keys only. It's pinned to exactly 0.3.2, which came out on
  2026-11-29 and had 2 downloads then. That's why it's limited to the keys that need it. Read the code before
  changing the version. For every key type, Rust's results match Python's on made-up sign-ins, and
  Python can verify sign-ins for passkeys registered in Rust. `tests/compat/make_passkeys.py` makes new cases for each
  test run, because the repo's secret scanner flags saved ones.
- **Stricter than Python (found in the check, my calls):**
  - Responses with `crossOrigin: true` are refused. Other sites can't embed the app because of its CSP
    (`frame-ancestors 'self'`), so normal use never sends this.
  - RS256 keys must be 2048-bit with a 3-byte exponent. `check-data` finds any stored key that Rust can't load. If it
    finds one, don't switch; ask the owner.
- **Attestation (the owner's choice, an intentional difference):** accept `none`, `packed` and `fido-u2f` when they
  pass the library's checks, which may be stricter than Python's. Reject `tpm`, `apple`, `android-key` and
  `android-safetynet` with today's "couldn't be added" message, before calling the library. `webauthn-rs-core`
  0.6.2 always rejects SafetyNet. Without a list of trusted certificate authorities, it doesn't check root
  certificates for the other three as Python does. The app requests `attestation: "none"`. Sign-in doesn't use
  attestation, so this only affects adding passkeys.
- Match the options the frontend receives, including required resident keys, required user verification, excluded
  existing passkeys and the account ID as the user handle (`user.id` is the base64url of its UTF-8 bytes).
- Match Python's checks for challenge, type, origin, RP ID, user presence and verification, signatures, sign
  counts and, for accepted formats, attestation, except where the attestation choice above allows stricter checks.
  Compare with the installed `webauthn==3.0.1` source, not just its documentation. The library's other extra
  checks must not reject passkey responses Python accepts unless a difference is listed here. For example, synced
  passkeys set the backup flags, which we don't store.
- Work out the RP ID and origin for each request from `Host` and `X-Forwarded-Proto`, as `relying_party()` does.
- Challenges work once, expire after 5 minutes, and are tied to a purpose and, when adding a passkey, an account.
  Use up a challenge even if a later check fails.
- When saving the new sign count, reread `users.json` under the lock so other changes aren't lost.

## Lookups

Keep the input cleanup, language rules, prompt, schema, result format, cache key and 4,096-entry limit. Selections
are limited to 1,000 Unicode characters. One- or two-word selections go to Google with a 5 s timeout, then to
Claude if Google fails. Google still works without an API key. Copy the prompt and schema from `server.py` exactly.
My call, and an intentional difference: if a Google reply is cut off, Rust also tries Claude. Python crashes without
replying, so this is a Rust-only test.

**Claude client:** there's no official Rust SDK in Anthropic's list, so write a small client for this streaming
Messages API call. Before writing it, compare the HTTP request with what the installed `anthropic==2.3.0` SDK
sends, including its URL, version and beta headers, and body.

- Keep `READER_MODEL` (default `claude-sonnet-5-5`), 4,000 max tokens, low effort, the JSON schema, the
  `server-side-fallback-2026-07-01` beta and `fallbacks: "default"`.
- Match the SDK's two retries, including which failures it retries and how long it waits. Match how it applies the
  30 s timeout too: check the SDK source, and don't turn it into a limit on the whole stream. Don't retry after
  the stream starts.
- Parse SSE correctly when events or UTF-8 characters are split between network chunks. Handle errors sent
  mid-stream.
- My call, and an intentional difference from Python: if the stream closes before `message_stop`, drops or times out
  after it starts, the lookup fails with today's "could not be reached" message (a 502, or an NDJSON `error` line)
  and isn't cached, even if the JSON looks complete. A complete reply that isn't valid JSON fails the same way. Today, Python can cache an answer from a stream that closed
  early, return a raw parser error, write a second HTTP response into the stream, or crash. Leave Python as it is so
  the rollback version doesn't change more than it has to, and test this on Rust only. SSE `error` events already
  work properly in Python, so test those on both servers.
- Show partial results from incomplete JSON, including unfinished strings. This must match what
  `jiter.from_json(..., partial_mode='trailing-strings')` gives the app. My call: use the Rust `jiter` crate if it
  provides this.
- When a `fallback` block starts, discard earlier text. The final answer uses only text after the last one.
- Keep today's messages for rejected keys, rate limits, used-up credits, other bad requests, connection/API
  failures, refusals and answers that hit the token limit. Never log API keys or book text.

**Streaming to the browser:** keep `application/x-ndjson`, with one `partial`, `result` or `error` object per line.
Skip repeated partials. A cached answer sends only `result`. Non-streaming requests still return one JSON response.

**Cancellation:** only lookups stop when the browser disconnects. As in Python, everything else, such as adding a
store book, finishes. When the browser disconnects from a lookup, close the Claude request within 1 second,
including before the first partial. Don't cache an unfinished answer. This is a small, intentional improvement on
Python, which only notices on its next write. The shared test covers cancellation after a partial; the test for
cancellation before the first partial runs on Rust only. Both use the fake Claude server to detect the closed
connection.

## Free books and audiobooks

Port the current Gutenberg, mirror/catalog, Wikisource and Internet Archive behavior, including:

- Search, parsing, filtering, sorting, paging, language mapping, ownership, size limits, timeouts and cache times.
  Outbound requests follow redirects and send today's User-Agent.
- The rules for when Gutenberg falls back to its mirror, the 10-minute search backoff, and the EPUB format order.
  A 404 from the main site doesn't go to the mirror.
- Background catalog checks at startup and every 6 hours. Refresh it if it's missing or a week old, keep the old
  copy if that fails, and never delay startup. Parse it off the async threads and reuse it until its mtime changes.
- Wikisource errors don't hide Gutenberg results. Covers are optional when adding a book. A saved empty Gutenberg
  cover file means there's no cover, and failed book downloads are cleaned up.
- Audiobook files are never downloaded. Keep the track choice, natural sort order and duration parsing.

## Configuration and commands

Keep `READER_DATA`, `READER_HOST`, `READER_PORT`, `READER_SIGNUPS`, `READER_MODEL`, `READER_LOG` and
`ANTHROPIC_API_KEY`, with their current meanings and defaults. `/api/config` reports `passkeys: true`, and `ai` is
true when the API key is set. Operational errors still go to the service log.

My calls:

- The binary is named `context-reader`. With no arguments it starts the server. `add-user NAME` and
  `set-password NAME` keep their hidden prompts, rules, messages and failure exit codes. `set-password` still signs
  that account out everywhere.
- A compiled binary can't use Python's script folder, so data defaults to `./data`. `READER_PUBLIC` sets the static
  folder, which defaults to `./public`. The service sets both paths explicitly.
- A read-only `check-data` command checks that all three JSON files can be read and every stored passkey can be
  loaded by the verifier. Missing files count as empty, as they do for the server. It reports counts and
  non-sensitive errors, never hashes, keys or session data, and exits with a failure if it finds a problem.
- Both servers accept the address overrides below for tests. They're optional, default to today's addresses, and
  aren't set in production. The CSP doesn't change with them.

| Variable | Replaces |
|---|---|
| `ANTHROPIC_BASE_URL` | Claude API base URL (the Python SDK already supports it) |
| `READER_GOOGLE_URL` | Google Translate endpoint, including its path |
| `READER_GUTENBERG_URL` | `https://www.gutenberg.org` |
| `READER_GUTENBERG_MIRROR_URL` | `https://gutenberg.pglaf.org` |
| `READER_WIKISOURCE_URL` | `https://{lang}.wikisource.org`, with `{lang}` filled in if present |
| `READER_WS_EXPORT_URL` | `https://ws-export.wmcloud.org/` |
| `READER_ARCHIVE_URL` | `https://archive.org` |

## Tests

My call: keep the shared HTTP tests in Python's `unittest`, since they can reuse most of the current client and the
software passkey device. Python stays a test dependency on the Mac but won't be needed on the VPS.

- **Both servers:** one setting chooses which server command to run. Tests use a temporary data folder, a free port
  and local HTTP fakes for every outside service. They must not import `server.py`, replace its functions or
  use the internet. Start a fresh server when a test needs clean in-memory state or different settings.
- **Existing coverage:** account for all 39 Python tests. Move anything visible through HTTP, the command line or
  data files into the shared tests. Cover the rest with Rust unit tests. List where each test went in the pull
  request or handoff, with no unexplained gaps. Run the command-line password prompts in a pseudo-terminal.
- **Extra coverage:** add tests for the risks above that aren't covered today, especially limits, interrupted
  uploads, headers, Unicode names, expired sessions, unknown JSON fields, corrupt JSON, simultaneous updates,
  Claude retries and timeouts, split SSE events, and early stream endings. Use Rust unit tests with a controlled
  clock for long waits instead of sleeping. Only cancellation before the first partial, Claude streams that end
  early, drop or time out after they start, cut-off Google replies, corrupt JSON and other differences allowed above can have Rust-only
  HTTP checks.
- **Both-way compatibility:** start with made-up data written by Python, including a known password, active session,
  passkeys, books, progress and an audiobook. Use it and change it in Rust, then do the same in Python and check
  that everything still works. Cover passkeys created by each server. Never put production data in the repo or
  test fixtures.
- **Browser:** keep `reader.mjs`, `install.mjs` and `passkey.mjs`. Replace `fake_server.py`, which changes
  functions inside Python, with the shared Claude and Google fakes. `run.sh` must be able to start either server.
  Keep the fakes' current answers and delay. The store section still uses the real Gutenberg site unless
  `SKIP_STORE=1` is set, so a failure there needs investigation but isn't automatically a port failure.
- Keep the existing Node adapter tests. Rust formatting, Clippy with warnings treated as errors, and Rust tests must
  also pass.

Before the switch, all offline tests and browser specs must pass against Rust. Report any skipped live store check.

## Deployment, switch and rollback

My calls:

- Build and test on the Mac, then send a release binary to the VPS. Don't build on the VPS. Rust isn't currently
  on the Mac's `PATH` or in `~/.cargo/bin`, so set it up once this design and the plan are approved. Check the VPS's
  CPU type before choosing a build target. The binary must run on its Ubuntu 24.04 system. Pin the Rust toolchain
  and commit `Cargo.lock`.
- Install the binary at `/srv/context-reader/context-reader` and the frontend at `/srv/context-reader/public`.
  Change only the service settings needed for the new binary and paths. Keep the API key file and sandboxing.
- Update `deploy.sh` to run the required offline checks, build for the VPS, upload without touching the data, replace
  the binary safely, restart and check both the service and `/api/config`. Ordinary Rust deploys keep the previous
  binary. Update README setup, test, account and deployment instructions too.
- **Release order (the owner's choice):** release the baseline changes and Rust together, with no Python release
  first. On 2026-11-29, the public site's frontend matched commit `c5c0d83`, apart from a script Cloudflare adds. The
  baseline frontend wasn't live, and `server.py` on the VPS wasn't checked.
- My call: roll back to the Python version that was live before the switch, since it has already run in production.
  Before installing anything, copy its whole code folder, including `server.py`, `public/`, requirements and
  `.venv`, to a separate folder that `rsync --delete` can't touch. Save the old service file too, and prepare a
  rollback service file that uses the copied folder. Check that the copied `.venv` runs from there. Also run the
  both-way compatibility test with the live `server.py`, or `c5c0d83` if they match, not just the baseline.
- Keep those rollback files for at least two weeks after the switch. Ask the owner before deleting them, then
  remove Python server code and deployment steps as a separate cleanup. Keep the shared tests and the Python
  packages they need. Keep the Python-written compatibility data as fixtures too.

**Before the switch:** without stopping the live service, run the Linux binary on the VPS as `reader`, with
`check-data` against live data. Then start it on a temporary localhost port with an empty temporary data folder and
check that it serves the app. Don't start a second server on live data. Show the owner the test results and
ask before continuing. Approving this design doesn't authorize a production change.

**Switch:**
1. Stop Python. Back up the three JSON files on the VPS, readable only by `reader` or root.
2. Run `check-data` again, install the Rust service file, reload systemd and start Rust. A short outage is fine.
3. Check the service, `/api/config` and the public site. The owner then checks an existing session, a password
   sign-in, an existing passkey, opening a book, saving its position, and both kinds of lookup. If any of these
   checks fail because of the switch, roll back.

**Rollback:** stop Rust, install the rollback service file, reload systemd, start Python and repeat the checks. This
restores the old server and frontend together, so the new store features go away until the next release. Keep the
current data so changes made since the switch aren't lost. Use the JSON backup only if data is damaged, and ask
the owner first because it would discard newer changes.

## Left to the builder

- Rust modules, internal types, error types and supporting crates, within the requirements above. Use axum and
  Tokio. Follow the passkey and Claude client decisions above.
- Organization of the tests and fakes, and the cross-build tool.
- How to divide the work after the passkey check, as long as the shared tests pass on Python before they're used to
  judge the Rust port.
