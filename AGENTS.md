# bmcloud — agent instructions

Cloud for bare-metal device testing: a server (axum + SQLite) with a built-in
web UI, plus a hardware test stand that connects out to it. The specification
lives in [ARCHITECTURE.md](ARCHITECTURE.md), the build order in
[ROADMAP.md](ROADMAP.md). Before any task that touches channels, streams,
protocols or the CI-facing API — read them first.

## Code map

| Path | What is inside |
|------|----------------|
| `bmcloud-server/src/users.rs`, `auth.rs` | accounts, sessions, api tokens, `AuthUser` / `AuthDevice` extractors |
| `bmcloud-server/src/devices.rs` | device CRUD; liveness = live WSS socket (online/offline) |
| `bmcloud-server/src/firmwares.rs` | firmware storage, flash jobs: WSS `Job` push + firmware transfer + `JobReport`; a `flashing` job with no report for 10 min fails |
| `bmcloud-server/src/streams.rs` | peripheral streams: open/close/write push `StreamOpen`/`StreamData`/`StreamClose` over the device channel (writes need a live socket), stand payloads append to the seq cursor buffer; consumer REST reads return hex chunks; consumer WS `/streams/{id}/ws` pushes them — the subscription is the lease, the last detach closes the stream |
| `bmcloud-server/src/device_ws.rs` | device WSS channel: capabilities, job push, chunked firmware transfers (8 KB chunks — mirrored by nanopb.options, ack window), `JobReport`, stream frames; liveness — WS ping + 30 s idle hang-up |
| `bmcloud-server/src/db.rs` | SQLite schema. No migrations: `CREATE TABLE IF NOT EXISTS` only — adding a column means a new table version or a deliberate decision |
| `bmcloud-server/src/state.rs` | shared `AppState`: the DB handle, the live WSS socket registry (`ws_connected_since`), the stream subscription registry (consumer push), the idle timeout |
| `bmcloud-server/src/errors.rs` | `AppError` enum → HTTP via `IntoResponse` |
| `bmcloud-server/src/bin/farm.rs` | WS stand simulator for manual checks: capabilities, pings, flash jobs |
| `bmcloud-server/static/` | web UI (served by the server) |
| `bmcloud-server/tests/` | integration tests |
| `bmc/` | the `bmc.sh` client: `lib.sh` (the verb library — flash, stream open/expect/send, auth and polling live here; streams are addressed by the id `bmc_stream_open` echoes; the server embeds it and serves it to user CI at `GET /bmc.sh` — the verbs are a public contract, additive changes only; streams are text-oriented, NUL bytes drop), `example.sh` (the user-facing example with local and CI instructions), `farm.sh` (every verb tested against the farm simulator, runs in the deploy workflow's test job). Real-hardware tests live in the stand's own repo, not here |
| `ansible/` | deployment; `inventory.ini` is local-only on purpose |
| `bmcloud-proto/` | the protobuf contract for the device channel (`proto/bmcloud/device.proto` — envelopes, jobs, transfers; `proto/bmcloud/streams.proto` — peripheral IO) + nanopb limits; `bmcloud-server/build.rs` regenerates the Rust types on every build (protox, no system protoc needed) |

## Rules

- Match the existing handler style (see `devices.rs`, `streams.rs`):
  `AppError` for all failures, auth via `AuthUser`/`AuthDevice` extractors,
  `state.db.lock()` held for the whole handler, code comments in English.
- Minimum comments in code. A comment only explains behavior that names
  and structure don't convey on their own — never history ("used to be…"),
  never multi-line prose. One short line, only where it aids reading.
- Every new failure mode is a new `AppError` variant plus an `IntoResponse`
  arm — never a raw `StatusCode` return.
- Binary data in JSON responses is hex (`streams.rs`), not base64.
- SQLite pitfall: `||` always produces `TEXT`, even for two blobs —
  concatenate bytes in Rust, not in SQL.
- If a change alters behavior described in ARCHITECTURE.md, update the
  document in the same change. Docs are the contract, not decoration.
- New endpoint gets place in the `api.html` table, with a short description and example request/response.
- New logic gets unit tests in-module, in the style of `devices.rs` /
  `streams.rs` tests (handlers called directly against an in-memory DB).
- Never commit secrets. `ansible/inventory.ini` is git-ignored intentionally.
- Commit messages: short imperative English subject, see `git log`.

## Commands

```sh
cd bmcloud-server
cargo test             # must pass before any commit, ~3 s
cargo run              # server at http://localhost:3000
cargo run --bin farm   # device simulator, second terminal
cargo fmt              # run before committing
cargo clippy           # fix warnings it reports
```
