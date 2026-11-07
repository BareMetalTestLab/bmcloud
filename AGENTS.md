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
| `bmcloud-server/src/devices.rs` | device CRUD, state reporting |
| `bmcloud-server/src/firmwares.rs` | firmware storage, flash jobs, device job polling; a `flashing` job with no report for 10 min fails |
| `bmcloud-server/src/streams.rs` | data-plane REST era: streams, seq cursors, `out_pending`, hex-encoded chunks |
| `bmcloud-server/src/device_ws.rs` | device WSS channel: heartbeat, capabilities |
| `bmcloud-server/src/db.rs` | SQLite schema. No migrations: `CREATE TABLE IF NOT EXISTS` only — adding a column means a new table version or a deliberate decision |
| `bmcloud-server/src/errors.rs` | `AppError` enum → HTTP via `IntoResponse` |
| `bmcloud-server/src/bin/farm.rs` | device simulator for manual checks |
| `bmcloud-server/static/` | web UI (served by the server) |
| `bmcloud-server/tests/` | integration tests |
| `ansible/` | deployment; `inventory.ini` is local-only on purpose |

## Rules

- Match the existing handler style (see `devices.rs`, `streams.rs`):
  `AppError` for all failures, auth via `AuthUser`/`AuthDevice` extractors,
  `state.db.lock()` held for the whole handler, code comments in English.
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
