# bmcloud roadmap

Only the build order and the readiness criteria live here. How it all works —
in [ARCHITECTURE.md](ARCHITECTURE.md). No dates: a stage ends when its
criterion is met, not when a date arrives. The acceptance check for stages 2
and 4 is the pilot scenario: real tests of an existing device with CAN,
RS232, RTT and its own WS server.

## Stage map

```mermaid
flowchart TD
    p0["Stage 0 — done"] --> p1["1 — Data channel (WSS agent)"]
    p1 --> p2["2 — Bridges and CI"]
    p2 --> p3["3 — Runs: logs, artifacts"]
    p2 --> p4["4 — Hardware stand"]
    p3 --> p5["5 — Local scenarios"]
    p4 --> p5
    p5 --> p6["6 — Later"]
```

## Stage 0 — what already exists

| Component | State |
|---|---|
| Server: auth, api tokens, devices, firmwares, flash_jobs, web UI | works |
| Firmware v1: connect, state reporting, firmware pickup (REST polling) | superseded — its REST endpoints are removed (stage 1) |
| `streams.rs` in the server | works (REST era) |

## Stage 1 — Data channel (PC agent)

Goal: the server gains the ability to **push commands** to the stand, and
streams flow both ways. The stand → server leg moves from REST polling to
WSS (see ARCHITECTURE.md, "Three channels").

- [x] `GET/WS /device/ws`: one outgoing WSS connection, capabilities;
      liveness — WS ping/pong, online/offline = live socket; busy/error
      exist only in the job context
- [x] WS epoch, jobs: the server pushes `Job` over the socket (on upload and
      as a backlog on reconnect, at-least-once), the stand answers
      `JobReport` (FLASHING claims + refreshes the watchdog, DONE/FAILED
      finish); the REST job/state endpoints are removed
- [x] Wire format — protobuf; the contract lives in
      [bmcloud-proto](https://github.com/BareMetalTestLab/bmcloud-proto)
      (a git submodule, pinned tags): one envelope per WSS binary frame,
      `DeviceMessage` / `ServerMessage`, payload types `bytes`, `can_frame`,
      `event` (events are laid in now, they will be needed at stage 3)
- [x] Blob transfers over the same WSS: firmware rides the socket after the
      Job push — 8 KB chunks (the stand's static nanopb buffer is sized by
      it; was 16 KB, narrowed to spare MCU RAM), a sliding window on
      cumulative acks, sha256 +
      size verified by the stand before flashing. A dropped socket restarts
      the transfer from byte 0 (the still-pending job is re-pushed). The
      stand speaks WSS only; artifacts in the opposite direction come at
      stage 3
- [x] Streams over the device channel: `StreamOpen` pushed on open and
      re-pushed on every reconnect while the stream stays open (the stand
      reconfigures), consumer writes travel as `StreamData`, stand payloads
      append to the cursor buffer — byte flows only, CAN frames and events
      later; the device-side stream REST endpoints and `out_pending` are
      removed (writes need a live socket: 409 offline)
- [x] Consumer WS face `/streams/{id}/ws`: chunks pushed as they land
      (buffer replayed first), writes ride back as hex frames; the
      subscription is the interim lease — the last subscriber detaching
      closes the stream and frees the peripheral on the stand
- [ ] Tech debt: `device_ws.rs` takes a blocking DB mutex inside the async
      socket loop — stream frames ride it now too, fine at terminal scale,
      must be moved off the async context (spawn_blocking or a dedicated
      DB task) before real volumes
- [ ] PC agent (Linux, the same logic as the stand firmware): local
      `ttyUSB`, `socketcan`, TCP — into streams
- [ ] Leases: acquire / release / timeout / 409 + Retry-After
- [x] Legacy device REST removed: job claim/report and state reporting ride
      the WSS channel only; the firmware download is the last REST piece on
      this leg (until blob transfers). Firmware v1 must be flashed with the
      WS-era stand firmware

**Done when:** a remote DUT's UART is visible in real time from a remote
machine; two simultaneous consumers don't conflict — the second waits for
the lease.

## Stage 2 — Bridges and CI

Goal: existing tests work with the stand without rewriting (level 2,
ARCHITECTURE.md, "How CI works with the stand").

- [x] bmc test client served from the cloud itself (`GET /bmc.sh`):
      flash and stream open/expect/send verbs for user CI, one `curl` line,
      no checkout
- [ ] The `bmcloud` CLI (Rust, same workspace): `lease`, `flash`, `power`,
      `forward`, `wait` — the grown-up successor of `/bmc.sh`, same verbs
- [ ] `forward`: `--uart` (socket://), `--can` (socketcand), `--tcp` (a tunnel
      to DUT services: the robot's WS, Modbus TCP)
- [ ] `read-until` on the server (waiting for a pattern next to the buffer)
- [ ] The agent can run local tools on command (the existing flashing CLI
      and RTT) — until it has its own SWD
- [ ] `bmcloud-mcp`: an MCP server over the level 1 REST — AI agents as
      first-class CI consumers. Tools: `list_devices`, `flash`,
      `stream_read_until`, `can_send`, `power`, `lease`. Token scopes apply:
      read-only tokens see, flash/power need explicit grants

**Done when:** the pilot scenario goes through bmcloud with changes only to
the port configuration, the CI script and one RTT-reading function — the
tests and fixtures themselves untouched. Manual runs work without a VPN.
An agent in an MCP client flashes the DUT and reads the log without a
single curl.

## Stage 3 — Runs: logs, artifacts, history

Goal: a job becomes a run — with a log, a verdict and artifacts.

- [x] A cursor buffer per stream (a network break doesn't ruin the test)
- [ ] Job artifacts: log, `registers.json`, `coredump.bin`
      (`GET /jobs/{id}/artifacts`)
- [ ] Events from the agent: registers on a crash — from the firmware
      handler or halt-by-SWD
- [ ] UI: run history, artifacts next to the log

**Done when:** a failed nightly run is diagnosed without walking to the
stand: log + registers + the cause are visible in the web UI.

## Stage 4 — Hardware stand

Goal: the PC agent is replaced by hardware; the protocol stays the same.

- [ ] Frankenbench: an ESP32-C5 devkit + a CAN module + a relay module
- [ ] Stand firmware on the same WSS protocol (stage 1 unchanged)
- [ ] Stand self-update: the same flash channel with `Job.self_update` (the server
      pushes it already), the stand writes its own image
- [ ] SWD: DUT flashing, RTT, register reading on a crash
- [ ] Power and 24 V IO replace the pilot's uhubctl and Modbus IO
- [ ] Ordering a custom board — **after** the API stabilizes on the
      frankenbench

**Done when:** the pilot moves from the PC agent to the frankenbench without
test changes.

## Stage 5 — Local and load scenarios

Goal: the generator and the stopwatch live at the pin (ARCHITECTURE.md,
"Load tests").

- [ ] `stand.scenario(...)`: parameters to the stand, a JSON with the
      numbers back
- [ ] The `rs232_load` scenario: N requests at the line limit,
      p50/max/losses

**Done when:** an RS232 load test with p50/max assertions passes from CI and
survives WiFi flapping (store-and-forward).

## Stage 6 — later

Multi-device runs (a sensor + a gateway), the pytest plugin (level 3),
CAN FD via MCP2518, an Ethernet variant of the board, modular expansion
slots.

## What we deliberately don't do

| We don't do | Why |
|---|---|
| Dump decoding (symbols, source lines) | external tools; the platform catches, stores, delivers |
| An observability platform (logs/metrics from field firmware) | Spotflow/Memfault territory, a different product |
| A universal modular ecosystem upfront | one SPI slot with an EEPROM ID; modules follow real demand |
| Our own CAN FD on the first hardware | TWAI can't; MCP2518 when asked |
