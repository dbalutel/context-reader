# Rust Server Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans to implement this plan task-by-task.
> The owner said to go ahead, so there's no separate plan review. Build it natively in one session. Steps use
> checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace `server.py` with a Rust server that works with the same frontend, API and data, and can be rolled back.

**Architecture:** Run the same HTTP tests, with local fakes for outside services, against Python and then Rust. The
Rust server uses axum and reads JSON state from disk as needed. One process-wide lock covers each JSON update.

**Tech Stack:** Rust 1.100.1, axum 0.8, Tokio, reqwest (rustls), serde_json, webauthn-rs-core 0.6.2, jiter 0.19;
Python `unittest` for shared tests; the existing Node and browser tests.

**Spec:** `docs/superpowers/specs/2026-11-29-rust-server-design.md`. `server.py` at commit `992b7a0` defines anything the
spec doesn't change. Executors read both.

## Global Constraints

- Work on the `rust-server` branch. Don't push, deploy, or connect to the VPS without the owner's approval.
- Don't change `public/`. In `server.py`, change only the outside addresses listed in the spec.
- Keep the data formats and preserve unknown fields. Never use production data in tests or fixtures.
- Shared tests don't import `server.py` or use the internet. Don't weaken one to make Rust pass.
- Books: 100,000,000 bytes. Covers: 8 MiB. JSON: 64 KiB. Selections: 1,000 Unicode characters.
- Never log passwords, hashes, session tokens, API keys, passkey data or book text.
- Don't hold the JSON lock during network requests or request-body reads. Run scrypt and catalog parsing off async threads.
- Pin Rust 1.100.1 in `rust-toolchain.toml` and commit `Cargo.lock`. Before each Rust commit, `cargo fmt --check`,
  `cargo clippy --all-targets -- -D warnings` and `cargo test` must pass.
- Commit each task separately with the required co-author line.

## Review Focus

1. A synced passkey with both backup flags set, stored without flags: sign-in works (Task 1).
2. A corrupt `users.json`: requests fail, and the file's bytes don't change (Task 4).
3. Two progress updates at the same time: both are saved, along with any unknown fields (Task 6).
4. The browser disconnects before Claude's first text: the Claude request closes within 1 second (Task 7).
5. A Cyrillic character or SSE event is split between network chunks: the text is correct (Task 7).

## Files

| Path | Purpose |
|---|---|
| `src/main.rs`, `src/cli.rs`, `src/config.rs` | Startup; commands; settings and service addresses |
| `src/storage.rs` | Paths, JSON reads, safe writes and the update lock |
| `src/http.rs` | App state, routes, errors, shared headers and static files |
| `src/accounts.rs`, `src/passkeys.rs` | Passwords, sessions, throttling; passkey checks and challenges |
| `src/library.rs` | Books, uploads, covers and metadata changes |
| `src/lookup.rs`, `src/claude.rs` | Lookup rules, Google, cache and NDJSON; Claude client |
| `src/store.rs`, `src/store/{gutenberg,wikisource,archive}.rs` | Store routes and cache; one file per source |
| `tests/http/{support,fakes}.py`, `tests/http/test_*.py` | Server launcher, clients and fakes; shared tests |
| `tests/http/COVERAGE.md` | Where each of the 39 original tests went |
| `tests/compat/` | Both-way data tests and made-up data |

---

### Task 1: Prove existing passkeys work

**Files:** Create `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, `src/main.rs`, `src/passkeys.rs`,
`tests/compat/make_passkeys.py`, `tests/compat/verify_rust_passkeys.py`, `tests/compat/passkeys.json`. Add `/target/`
to `.gitignore`.

**Interfaces — Produces:**
- `StoredPasskey { id: String, key: String, count: u32 }`
- `RelyingParty { id: String, origin: String }`
- `load_key(&StoredPasskey) -> Result<COSEKey, PasskeyError>`
- `verify_login(&RelyingParty, &serde_json::Value, &[u8], &StoredPasskey) -> Result<u32, PasskeyError>`; returns the new count
- `verify_registration(&RelyingParty, &serde_json::Value, &[u8]) -> Result<StoredPasskey, PasskeyError>`

`&[u8]` is the challenge. The returned `key` is the raw COSE key, in the encoding Python stores.

- [ ] Write `make_passkeys.py` with a software device. For EdDSA, ES256 and RS256 (2048-bit), register a passkey with
  Python `webauthn`, save only `id`, `key` and `count`, and create a sign-in response. Confirm Python accepts it. Add an
  ES256 case with both backup flags set. Write the made-up cases to `passkeys.json`.
- [ ] Write Rust tests: `python_passkeys_sign_in` (all four cases), `rejects_changed_login` (signature, challenge, type,
  origin, RP ID, missing user presence or verification, different `id` and `rawId`), `rejects_old_count`
  (`0→0` passes; `5→5` and `5→4` fail), `rejects_backed_up_but_not_eligible`, and `attestation_policy`
  (accepts valid `none`, packed self-attestation and `fido-u2f` (with user verification set), and rejects the four
  formats in the spec).
- [ ] Run `cargo test passkeys`. Expected: the new tests fail because verification isn't implemented.
- [ ] Implement the interfaces with `webauthn-rs-core`. Compare the origin string exactly, and make the Python checks
  the library skips (`id`/`rawId`, credential type, token binding). When rebuilding a `Credential` for sign-in, take
  its backup eligibility from that response. The response's signature covers this value, and the sign-in succeeds only
  if that signature is valid. Python doesn't compare the value with earlier sign-ins either.
- [ ] Run `cargo test passkeys`. Expected: all pass. If an algorithm or synced passkey can't work, try the spec's
  lower-level library option. If that fails too, stop and ask the owner.
- [ ] Write a Rust test helper that outputs the result of `verify_registration`. Use it in `verify_rust_passkeys.py` to
  register all three key types in Rust and verify their sign-ins in Python. Expected: all pass.
- [ ] Record any other stricter library checks, such as `crossOrigin: true` and RSA key size, in the spec. If one could
  reject a stored passkey or a normal sign-in, stop and ask. Commit.

### Task 2: Shared HTTP tests, passing on Python

**Files:** Modify `server.py` (addresses only), `tests/e2e/run.sh`. Create `tests/http/`. Replace
`tests/e2e/fake_server.py` with a launcher for the shared fakes.

**Interfaces — Produces:**
- `READER_SERVER=python|rust` chooses the server. It defaults to `python` until Task 9.
- `ServerProcess(env=None, data=None)`: `.base`, `.data`, `.start()`, `.stop()`, `.restart()`
- `Client(base).req(method, path, body=None, headers=None) -> (status, body, headers)`
- `FakeServices`: `.env`, `.requests`, `.script(service, responses)`, `.wait_closed(service, timeout)`; its scripts control
  status, headers, body chunks, delays and dropped connections

- [ ] Write `test_overrides.py`, which checks that each address in the spec's table reaches its fake. Run it. Expected:
  every address except `ANTHROPIC_BASE_URL` fails.
- [ ] Add the overrides to `server.py` and rerun. Expected: pass.
- [ ] List all 39 tests in `COVERAGE.md`, each with its shared or Rust unit test. Move behavior visible from outside the
  server into `test_{accounts,passkeys,library,lookup,store,static,cli}.py`. Keep the assertions. Start a new server
  instead of resetting Python variables, and use a pseudo-terminal for password prompts.
- [ ] Add shared tests for: size limits at and just over the maximum, interrupted uploads, `HEAD`/`ETag`/304/security and
  cache headers, encoded path traversal and symlinks leaving `public/`, `Straße` and Cyrillic names, expired
  sessions, unknown fields, `null`/boolean/number updates, simultaneous updates, both lookup modes, and the
  Claude request body and headers, retry counts, SSE errors and fallback.
- [ ] Run `READER_SERVER=python .venv/bin/python -m unittest discover -s tests/http -t .`, then the original Python tests.
  Expected: all pass. If Python fails a new test, correct the test to match the baseline, unless the spec lists the
  difference. Run those cases on Rust only.
- [ ] Make `run.sh` start either server with the shared Claude and Google fakes. Keep their current answers and
  `FAKE_CLAUDE_DELAY`. Run `SKIP_STORE=1 tests/e2e/run.sh`. Expected: every spec passes on Python. Commit.

### Task 3: Server foundation and static files

**Files:** Create `src/{config,storage,http}.rs`. Modify `src/main.rs`.

**Interfaces — Produces:**
- `Config::from_env() -> Result<Config, ConfigError>`
- `Store::read(&self, file: JsonFile) -> Result<Map<String, Value>, StorageError>`
- `Store::update<T>(&self, f: impl FnOnce(&mut Transaction) -> Result<T, AppError>) -> Result<T, AppError>`; it can update
  several JSON files under one lock
- `AppState { config, store, client, ... }`, `router(AppState) -> Router`, and `AppError`, which returns today's
  `{"error": ...}` response

- [ ] Write Rust tests `missing_json_is_empty`, `corrupt_json_is_not_overwritten`, `failed_update_writes_nothing` and
  `unknown_fields_survive`. Run `cargo test storage`. Expected: fail.
- [ ] Implement settings, storage, `/api/config`, errors and static files. Match Python's order of route, sign-in and
  method checks. Open static files only after checking that their resolved path is inside `public/`.
- [ ] Run `cargo test` and `READER_SERVER=rust .venv/bin/python -m unittest tests.http.test_static`. Expected: pass. Commit.

### Task 4: Accounts and commands

**Files:** Create `src/{accounts,cli}.rs`. Modify `src/{main,http}.rs`. Test in
`tests/http/test_{accounts,cli,rust_only}.py`.

**Interfaces — Produces:** `casefold(&str) -> String`, `valid_name(&str) -> bool`,
`hash_password(&str, &[u8]) -> Result<String, AppError>`, `session_user(&AppState, &HeaderMap) -> Result<Option<User>, AppError>`,
`start_session(&AppState, &User, &HeaderMap) -> Result<Response, AppError>`, `client_ip(&HeaderMap, SocketAddr) -> String`
and `Throttle`.

- [ ] Write Rust tests `python_scrypt_vector` (made with Python's `hashlib`), `names_match_python` (Python results for
  accented, combining, Cyrillic, `Straße` and punctuation cases) and `throttle_window_expires` (controlled clock).
  Add the Rust-only HTTP test `test_corrupt_users_is_not_overwritten`. Run them. Expected: fail.
- [ ] Implement account routes, cookies, sessions, first-account adoption, `add-user`, `set-password` and the read-only
  `check-data`. `check-data` uses Task 1's `load_key`, and its tests cover valid, missing and corrupt files and bad keys.
- [ ] Run `cargo test` and the account, command and Rust-only HTTP tests with `READER_SERVER=rust`. Expected: pass. Commit.

### Task 5: Passkey routes

**Files:** Modify `src/{passkeys,http}.rs`. Test in `tests/http/test_passkeys.py`.

**Interfaces — Consumes:** Task 1's verification functions and Task 4's sessions and throttle. **Produces:**
`Challenges::issue(Purpose, Option<&str>) -> [u8; 32]` and
`Challenges::take(&Value, Purpose, Option<&str>) -> Result<Option<Vec<u8>>, PasskeyError>`, where
`Purpose` is `Login` or `Add`.

- [ ] Write Rust test `challenge_is_single_use_and_expires`: a wrong purpose or account uses up the challenge, and it
  expires after 300 seconds on a controlled clock. Run `cargo test challenge`. Expected: fail.
- [ ] Implement the five routes. Return the same options JSON as Python. After verification, reread `users.json` under
  the lock to save the count or check for duplicates. My call: also check the count and that the passkey still
  exists there, so simultaneous sign-ins can't move it backwards.
- [ ] Run `cargo test` and the shared passkey tests with `READER_SERVER=rust`. Expected: pass. Commit.

### Task 6: Library

**Files:** Create `src/library.rs`. Modify `src/http.rs`. Test in `tests/http/test_library.py`.

**Interfaces — Produces:** `clean_patch(&Map<String, Value>) -> Map<String, Value>`,
`add_to_library(&AppState, NewBook) -> Result<Value, AppError>`, `owned_by_source(&AppState, &str, &str) -> Result<Option<Value>, AppError>`
(user ID, then source) and `image_type(&[u8]) -> Option<&'static str>`. `NewBook` has `owner`, `filename`, `path` and
`fields: Map<String, Value>`.

- [ ] Write Rust tests `patch_types_match_python` and `truncates_characters_not_bytes` (2,001 Cyrillic characters become
  2,000). Run `cargo test library`. Expected: fail.
- [ ] Implement the book, file and cover routes. Stream uploads to `.part` files and delete them if the request fails
  or is cancelled. Stream book downloads with `Content-Length`. Check ownership before reading a PATCH body, then
  check it again under the lock.
- [ ] Run `cargo test` and the shared library tests with `READER_SERVER=rust`, including simultaneous progress updates.
  Expected: pass. Commit.

### Task 7: Lookups

**Files:** Create `src/{lookup,claude}.rs`. Modify `src/http.rs`. Test in `tests/http/test_{lookup,rust_only}.py`.

**Interfaces — Produces:** `clean_text(&str, usize) -> String`, `shape(&Value, &[&str], &str, bool) -> Value` (the final
argument is `is_final`), `SseParser::push(&mut self, &[u8]) -> Result<Vec<SseEvent>, ClaudeError>` and
`Claude::ask(&self, &LookupRequest, Option<mpsc::Sender<Value>>) -> Result<Value, LookupError>`. `LookupRequest` holds
the lines, context, source, target, title and author.

- [ ] Save the fake's record of Python's Claude request as a test fixture. Leave out the API key and headers that
  identify the SDK or computer. Compare the method, path, query, body and API/beta/content headers.
- [ ] Write Rust tests for `clean_text` and `shape` using Python's results, plus `sse_split_at_every_byte` (with Cyrillic
  text and CRLF), `partial_strings_match_jiter`, `fallback_clears_text` and `retry_rules`. `retry_rules` covers the SDK's
  connection errors/timeouts, 408, 409, 429, 5xx and `x-should-retry`. It also covers `retry-after-ms`, then
  `retry-after` (seconds or a date), then 0.5 s doubling to a maximum of 8 s and reduced by up to 25%. There are two
  retries. Run `cargo test`. Expected: fail.
- [ ] Add the Rust-only HTTP tests `test_early_end_is_not_cached` (complete and incomplete JSON), `test_dropped_stream`,
  `test_stalled_stream` and `test_disconnect_before_first_text`. The first three return "could not be reached" in both
  lookup modes. For the last, the fake's connection must close within 1 second.
- [ ] Implement lookups. Match the SDK's 30 s connection and per-read timeouts, with no limit on the whole stream. Retry
  only before a successful response starts. Require `message_stop` before returning or caching an answer. Tie the
  Claude request to the browser's response so a disconnect cancels both.
- [ ] Run `cargo test` and the shared and Rust-only lookup tests with `READER_SERVER=rust`. Expected: pass. Commit.

### Task 8: Free books and audiobooks

**Files:** Create `src/store.rs`, `src/store/{gutenberg,wikisource,archive}.rs`. Modify `src/{main,http}.rs`. Test in
`tests/http/test_store.py`.

**Interfaces — Consumes:** Task 6's library functions. **Produces:** `SearchResult { books: Vec<Value>, more: bool }`,
`gutenberg::search`, `wikisource::search` and `archive::search`. Each is async and returns `Result<SearchResult, AppError>`.

- [ ] Write Rust tests for OPDS, catalog authors and sorting, Wikisource filtering, Archive languages, natural track order
  and durations (`1496.5`, `24:56`, `1:02:03` and invalid), using results from Python. Add controlled-clock tests for
  the 6-hour cache, the 10-minute backoff, and the 7-day age limit for the catalog. Run `cargo test store`. Expected: fail.
- [ ] Implement the store routes and background catalog refresh. Keep Python's order for fallbacks, the rule that 404s
  don't use the mirror, size limits, saved empty covers and failed-download cleanup.
- [ ] Run `cargo test` and the shared store tests with `READER_SERVER=rust`. Expected: pass. Commit.

### Task 9: Full compatibility and browser tests

**Files:** Create `tests/compat/test_round_trip.py`. Modify `tests/e2e/run.sh`, `tests/http/COVERAGE.md`.

- [ ] Write `test_python_rust_python` as described in the spec. Run it with the Python server from `992b7a0` and with
  `c5c0d83`, the likely rollback version. Use `git archive` to put each version in its own temporary folder.
- [ ] Make Rust the default for `READER_SERVER`. Run all the HTTP tests on both servers, the compatibility, Rust and Node
  tests, and `SKIP_STORE=1 tests/e2e/run.sh` with Rust. Then run the browser tests with the live store. Expected: all
  offline checks pass. Investigate and report any live store failure or skipped check.
- [ ] Check that `COVERAGE.md` covers all 39 original tests and that `git diff 992b7a0 -- public` is empty. Commit.

### Task 10: Deployment files and handoff

**Files:** Modify `deploy/deploy.sh`, `deploy/context-reader.service`, `README.md`. Create
`deploy/context-reader-python.service` and `deploy/CUTOVER.md`.

- [ ] Choose a cross-build tool and test its Linux binary locally in an Ubuntu 24.04 container. Support x86-64 and ARM64
  until the VPS's CPU type is known. `deploy.sh` checks it before building.
- [ ] Update the files as the spec describes. `deploy.sh` mustn't do the first switch: it stops unless the Rust service is
  already installed. `CUTOVER.md` gives the exact steps for the rehearsal, switch and rollback. It puts the old code,
  frontend and environment in a separate folder and pauses for owner approval before production changes.
- [ ] Run `bash -n deploy/deploy.sh`. Use stand-ins for `ssh`, `rsync` and the build to check that a failed check stops the
  deploy, the data folder is never a target, rollback files are kept, and the first switch is refused.
- [ ] Run every offline check again and commit. Ask a fresh reviewer to check the whole branch, fix confirmed problems,
  and rerun the affected tests. Report results and any skipped checks. Don't push or deploy.
