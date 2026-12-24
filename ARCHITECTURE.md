# Architecture: who talks to whom over which channels

The diagrams below describe the end state: a cloud of devices where the user
and CI can add devices, flash them, and work with peripherals in both
directions.

All diagrams are Mermaid; they render on GitHub and in VS Code (the Markdown
Preview Mermaid plugin).

## Two main actors, to avoid confusion

- The **stand** (full name: integration stand) is an autonomous bmcloud
  appliance: it connects to the cloud itself (outgoing WSS), drives the
  peripherals itself — CAN, RS232, RS485, UART, GPIO, power keys, RTT over
  SWD — and reports its own state. No separate computer next to it is needed.
  In the server API it remains a "device": it has a token, it reports state.
- The **DUT** (device under test) is what we test. It is wired to the stand.
  The server knows nothing about it; all communication goes through the stand.

## The main rule: the server is the only meeting point

Nobody connects to anybody directly. The browser talks only to the server.
CI talks only to the server. The stand talks only to the server (and only
*outbound*, so it works behind any NAT with no open ports). The server is a
switch: it relays peripheral flows between them.

```mermaid
flowchart LR
    user["User<br/>(browser, web UI)"]
    ci["CI<br/>(GitHub Actions, GitLab)"]
    server["bmcloud server<br/>REST + web UI + stream relay"]

    subgraph stand["A lab or anywhere (NAT is no obstacle)"]
        box["Stand<br/>CAN, RS232, RS485, UART,<br/>GPIO, power, RTT"]
        dut["DUT — the device under test"]
    end

    user -- "HTTPS: pages, login" --> server
    user -- "WS: live data (terminals)" --> server
    ci -- "HTTPS: REST requests (api token)" --> server
    box -- "one outgoing WSS connection:<br/>control, jobs, streams,<br/>blob transfers (firmware)" --> server
    box -- "wires: SWD/RTT, UART, RS232,<br/>RS485, CAN, GPIO, 24 V" --> dut

    linkStyle 0,2 stroke:#16a34a,stroke-width:2px
    linkStyle 1,3 stroke:#2563eb,stroke-width:2.5px
```

Color code for all diagrams: **blue 🔵 — WS/WSS**, **green 🟢 — HTTP(S)**,
gray or untagged — physical wires and local hops. Sequence-diagram messages
carry the same emoji tags.

## Three channels — the answer to "which channels does it run on"

| # | Channel | Who with whom | Protocol | What is carried |
|---|---------|---------------|----------|-----------------|
| 1 | **Control** | stand → server | one outgoing WSS connection | token, **the peripheral list** (capabilities), commands: jobs, open/close a stream, blob transfers; liveness — WS ping/pong |
| 2 | **Requests** | user and CI → server | HTTPS REST — stays forever | create a device, upload firmware, acquire/release, send/fetch data |
| 3 | **Peripheral streams** | stand ↔ server ↔ consumer | inside the stand's WSS; for the consumer — a WS subscription or REST | UART/RTT/RS bytes, CAN frames, GPIO levels, events: registers, core dump |

Who gets reworked and who doesn't:

- **The stand speaks WSS only; users and CI speak REST only.** Exactly one
  leg migrates REST → WSS: stand → server. CI requests are short and
  one-shot — REST is ideal for them and stays. Stand polling dies: the server
  must push commands to the stand, and streams need continuous transfer.
- **Channel 1 is one connection**, all flows are multiplexed inside it:
  jobs, `uart0` bytes, `can0` frames, blob transfers. Each flow has its own
  id (a stream).
- **Blobs (firmware now, core dumps at stage 3) ride the same WSS** as
  chunked transfers, not as separate HTTP downloads: one TLS context on the
  ESP32, one auth path, reconnect-and-retry for free. The price is paid by
  the transfer design:
  - chunks of 8–16 KB, an ack window of a few chunks in flight;
  - control frames (WS pings, commands) always overtake bulk chunks in the
    send queue — on both ends;
  - `sha256` + size travel with the job; the stand verifies both **before**
    it starts flashing;
  - `self_update` rides the job too: `true` = a stand self-update — the stand's own
    firmware rides the same transfer, no separate update path;
  - one generic transfer mechanism (`begin` / `chunk` / `end` + transfer id),
    reused later for artifact uploads in the opposite direction.
- **Transition period:** the device leg is WSS-only — job push
  (`Job` at creation and as a backlog on reconnect, at-least-once),
  `JobReport` back, firmware as chunked blob transfers, peripheral streams
  (`StreamOpen` on open and re-pushed on reconnect, `StreamData` both ways,
  `StreamClose`), liveness — WS ping/pong (30 s of silence hangs up); the
  old REST job polling/report, state and stream-pickup endpoints are
  removed. The consumer side: CI scripts use REST (open, write, cursor
  read); the web terminal subscribes with a WS (`/streams/{id}/ws`) and
  gets chunks pushed. The subscription is the interim lease — the last
  subscriber detaching closes the stream and the stand releases the
  peripheral (real leases arrive later).

## Diagram 1. Stand connection and the peripheral list from the device

The peripheral list is not hard-coded in the server — the stand reports what
it has. A new peripheral in the firmware appears for all consumers by itself.

```mermaid
sequenceDiagram
    participant U as User
    participant S as Server
    participant B as Stand

    U->>S: 🟢 create a device (name)
    S-->>U: 🟢 device token
    Note over U,B: the token is baked into the stand firmware at stand setup (once)
    B->>S: 🔵 WSS connect + token
    S-->>B: 🔵 connection accepted
    B->>S: 🔵 capabilities — what I have:<br/>uart0, rs232_0, rs485_0, can0, gpio0..7, rtt0
    S->>S: store the device's peripheral list
    B->>S: 🔵 WS ping every ~10 s (the server stack answers pong)
    Note over B,S: 30 s of silence — the server hangs up, the device is offline
    U->>S: 🟢 open the device
    S-->>U: 🟢 online, the peripheral list, their state
```

## Diagram 2. DUT flashing (the existing scenario, unchanged in essence)

```mermaid
sequenceDiagram
    participant CI as CI
    participant S as Server
    participant B as Stand
    participant D as DUT

    CI->>S: 🟢 POST flash the device (binary, api token)
    S->>S: job pending, firmware in storage
    S-->>B: 🔵 job: firmware #42 (sha256, size)
    B->>S: 🔵 transfer: request firmware #42
    S-->>B: 🔵 transfer: chunks of 8–16 KB, control frames overtake bulk
    B->>B: verify sha256 + size before flashing
    B->>D: flash over SWD (or via a bootloader over UART/RS232)
    B->>S: 🔵 status flashing → done or failed
    CI->>S: 🟢 how is the job?
    S-->>CI: 🟢 done
    Note over B,D: while and after flashing you can read UART/RTT at the same time — next diagram
```

## Diagram 3. Peripherals in both directions — the heart of the whole idea

The consumer is the user (a live terminal in the browser) or CI (a script).
The channel mechanics are the same; only the way in differs: the browser
subscribes with a WebSocket and gets data pushed,
CI makes short REST requests: "send bytes", "what accumulated", "wait for
line X".

```mermaid
sequenceDiagram
    participant P as Consumer<br/>(user or CI)
    participant S as Server
    participant B as Stand
    participant D as DUT

    P->>S: 🟢 open uart0, 115200 baud (occupy the peripheral)
    S->>B: 🔵 open stream uart0
    B->>D: configure the UART pins

    rect rgb(235, 245, 255)
        Note over P,D: WRITE — data goes to the DUT
        P->>S: 🟢 write: "AT+VERSION\n"
        S->>B: 🔵 stream uart0, bytes
        B->>D: TX pin → to the device
    end

    rect rgb(235, 255, 235)
        Note over D,P: READ — data comes from the DUT
        D->>B: RX pin: "VERSION=1.2.3\n"
        B->>S: 🔵 stream uart0, bytes
        S->>S: put into the session buffer and the log
        S-->>P: 🟢/🔵 browser — WS push,<br/>CI — REST fetch (or a WS subscription)
    end

    P->>S: 🟢 close uart0 (release)
    S->>B: 🔵 close the stream
```

The same scheme works for any peripheral; only the shape of the "data"
changes:

| Peripheral | Write (toward the DUT) | Read (from the DUT) |
|------------|------------------------|---------------------|
| UART, RTT, RS232, RS485 | bytes to TX | bytes from RX |
| CAN | a frame: id + data | a stream of frames with timestamps |
| GPIO / 24 V ports | set the output to 0/1 | read the input |
| Power (keys) | on / off / power-cycle | state, current (if a sensor exists) |

Busy rule: an open peripheral occupies the stand — the second consumer
gets "busy, please wait" (a 409 on the lease; leases are described in
"Common rules" below).

### Events and artifacts: registers on a hardfault

Streams carry more than bytes and frames — there is a third payload type:
**structured events** (`registers`, `coredump`, `reset_reason`...).
The stand creates an event; the server attaches it to the current job as an
artifact.

Crash registers come by two paths:

| Path | How | When it works |
|------|-----|---------------|
| SWD — the main one | the stand detects the crash (reset, watchdog, a silent RTT/UART) → halts the core over SWD → reads R0–R15, xPSR, SP, PC and a stack fragment | always, even if the firmware is dead for good |
| With help from the firmware | the hardfault handler itself writes the dump to RAM/flash or sends it over RTT/UART — the stand packages it into an event | if the firmware is still alive and has the handler |

```mermaid
sequenceDiagram
    participant D as DUT
    participant B as Stand
    participant S as Server
    participant CI as CI
    D-->>D: hardfault — the firmware died
    B->>D: SWD: halt, read registers and stack
    B->>S: 🔵 "registers" event
    S->>S: attach to the current job
    CI->>S: 🟢 GET /jobs/{id}/artifacts
    S-->>CI: 🟢 registers.json, the log, the verdict
```

Artifacts are visible in the web UI next to the job log and are fetched over
REST. Decoding (symbols, source lines) is a job for a separate tool:
the platform only catches, stores and delivers.

## Diagram 4. A full CI test from start to finish

This is what a typical run looks like once everything is built. CI knows
neither the stand's address nor its network — only the bmcloud server and
the api token.

```mermaid
sequenceDiagram
    participant CI as CI (test script)
    participant S as Server
    participant B as Stand
    participant D as DUT

    CI->>S: 🟢 acquire the device esp32-stand-1
    CI->>S: 🟢 flash firmware.bin
    S-->>B: 🔵 job: firmware (sha256, size)
    B->>S: 🔵 transfer acks, control frames overtake bulk
    B->>B: verify sha256 + size
    B->>D: SWD flashing
    B->>S: 🔵 job done

    CI->>S: 🟢 power: turn channel 1 on
    S->>B: 🔵 power ch1 on
    B->>D: 24 V is applied

    CI->>S: 🟢 read uart0, wait for the line "BOOT OK" (timeout 10 s)
    S->>B: 🔵 open stream uart0
    D->>B: "BOOT OK" on the RX pin
    B->>S: 🔵 stream uart0, bytes
    S-->>CI: 🟢 pattern found

    CI->>S: 🟢 can0: send frame 0x123
    S->>B: 🔵 stream can0, frame 0x123
    B->>D: the frame goes onto the bus
    D->>B: answer frame 0x456 on the bus
    B->>S: 🔵 stream can0, frame 0x456
    S-->>CI: 🟢 answer frame 0x456

    CI->>CI: checks passed — the test is green
    CI->>S: 🟢 power: off, release the device
    S->>B: 🔵 close the streams, power off
```

## How CI works with the stand: three levels of convenience

All three levels talk to the same server API; what differs is how much
ready-made software sits between the test and the peripherals. The level is
chosen per CI; the stand and the server are the same in every case.

### Level 1 — pure REST (no tools, curl out of the box)

```
POST   /devices/{id}/lease                acquire the stand (409 + Retry-After if busy)
POST   /devices/{id}/streams              open a peripheral: {"periph":"uart0","baud":115200} → stream_id
POST   /streams/{sid}/data                write bytes
GET    /streams/{sid}/data?cursor=N       fetch what accumulated since the cursor
POST   /streams/{sid}/read-until          {"pattern":"BOOT OK","timeout":10} — WAITS ON THE SERVER
POST   /devices/{id}/can/can0/send        {"id":"0x123","data":[1,2,3]}
GET    /streams/{sid}/can?cursor=N        CAN frames with timestamps
POST   /devices/{id}/gpio/gpio3           {"value":1}
POST   /devices/{id}/power/ch1            {"state":"on"|"off"|"cycle"}
GET    /jobs/{id}/artifacts               job artifacts: log, registers.json, coredump.bin
DELETE /streams/{sid}, /devices/{id}/lease   close and release
```

The key primitive is `read-until`: the server itself waits for a pattern in
the stream and answers with a single response. The test doesn't poll every
100 ms or suffer jitter — "wait for line X with timeout T" runs right next
to the buffer.

### Level 2 — the `bmcloud forward` bridge: a local TCP port = the remote peripheral

This answers "I want to connect to a socket and read/write". The `bmcloud`
tool runs on the CI machine and brings up local TCP ports connected to the
stand's peripherals and to the DUT services on its network — via the relay
server:

```mermaid
flowchart LR
    subgraph runnerci["CI machine (GitHub Actions runner)"]
        tool["bmcloud forward<br/>(api token in env)"]
        test["Tests: pyserial, python-can,<br/>any TCP/WS client"]
    end
    server["bmcloud server"]
    stand["Stand"]
    dut["DUT"]

    test -- "socket://localhost:5001" --> tool
    test -- "socketcand: localhost:5002" --> tool
    test -- "ws://localhost:9001 (a DUT service)" --> tool
    tool -- "WSS: stream uart0" --> server
    tool -- "WSS: stream can0" --> server
    tool -- "WSS: TCP tunnel" --> server
    server -- "WSS relay" --> stand
    stand -- "wires + TCP to the DUT" --> dut

    linkStyle 3,4,5,6 stroke:#2563eb,stroke-width:2.5px
```

```sh
export BMCLOUD_URL=https://bmcloud.example BMCLOUD_TOKEN=... BMCLOUD_DEVICE=3
bmcloud lease acquire --wait 600            # acquire, wait in the queue up to 10 min
bmcloud flash build/fw.bin                  # flash the DUT
bmcloud power ch1 on
bmcloud forward --uart uart0:115200 --tcp 5001 &
bmcloud forward --can can0 --socketcand 5002 &
bmcloud forward --tcp 9001:robot.local:80 & # a DUT service on the stand's network (WS, Modbus TCP)
python -m pytest tests/                     # the tests run "on localhost"
bmcloud lease release
```

Compatibility comes from choosing the local port's protocol:

| Peripheral | Local port protocol | What works unchanged |
|------------|---------------------|----------------------|
| UART, RS232, RS485, RTT | a raw TCP byte stream | `pyserial`: `serial_for_url("socket://localhost:5001")` |
| CAN | socketcand (the standard CAN-over-TCP protocol) | `python-can`: `Bus(interface="socketcand", ...)` |
| A DUT service on the stand's network (WS server, Modbus TCP) | a raw TCP tunnel | any client: `websockets`, `pymodbus` — the address becomes `localhost` |

The point of the level: **tests written for hardware "right there" work with
a remote stand without code changes** — only the connection address changes.

The tool is a single static Rust binary from the same workspace as the
server (it reuses the API client types). Installing it on a runner is one
`curl` line from a GitHub Release, with no Python dependency on the runner;
cross-compilation: linux/amd64, linux/arm64, windows. pyserial and
python-can in the table are libraries in the user's tests — our code
contains neither: the bridge is compatible with them at the protocol level,
it is not written in their language.

### Level 3 — a pytest plugin (for regular users)

```python
def test_boot(bmstand):
    bmstand.power.ch1.on()
    log = bmstand.uart("uart0", 115200)
    assert log.wait("BOOT OK", timeout=10)
    can = bmstand.can("can0")
    can.send(0x123, b"\x01\x02")
    frame = can.expect(0x456, timeout=0.5)
```

The fixture acquires the lease itself, brings up the bridges and guarantees
release — even if the test fails on an assertion.

The plugin is a small Python package on top of the same REST API: pytest is
Python by nature, so level 3 cannot be anything else. Levels 1–2 don't need
it; it appears last and optionally.

### Common rules for all levels

1. **Lease.** Opening a stream occupies the peripheral. The
   second consumer gets a 409. The lease lives as long as its heartbeat
   renews it; a dead runner frees itself by timer.
2. **Cursor buffer.** The server keeps a ring buffer per stream — the last
   256 chunks; it is a buffer, not an archive. A network break doesn't ruin
   the test: reconnect and continue from the same cursor; the data from the
   pause waited in the buffer.
3. **Scoped tokens.** An api token is issued per project and carries scopes:
   `read`, `write`, `flash`, `power`. Power is a separate permission — the
   most dangerous one.

## Performance and limits

An estimate for a stand on an ESP32-C5 (one RISC-V core at 240 MHz, WiFi 6,
TWAI). The figures are order-of-magnitude.

### Peripheral speeds and the real byte flow

| Peripheral | Maximum | Byte flow (worst case) |
|------------|---------|------------------------|
| UART | the chip goes up to 5 Mbit/s | up to ~500 KB/s; real tests 115.2k–921.6k → 11–92 KB/s |
| RS232 | de facto standard ≤ 230 kbit/s | ≤ 23 KB/s |
| RS485 | 2–10 Mbit/s, depends on the transceiver | 250 KB/s – 1 MB/s, the heaviest item |
| CAN (TWAI) | classic CAN 2.0 only, up to 1 Mbit/s | ~8k frames/s of 8 bytes → ~60–100 KB/s with metadata |
| CAN FD | TWAI **cannot** | only an external controller over SPI (MCP2518), ~5 Mbit/s data phase |
| RTT over bit-bang SWD | on the order of 5–20 KB/s | enough for RTT logs, not for tracing |
| GPIO, power, current | events + samples at ~1 kHz | < 10 KB/s |

### Ceiling 1 — bandwidth

```mermaid
xychart-beta
    title "Peripheral flows against the WSS ceiling, KB/s (order-of-magnitude values)"
    x-axis ["RS232 115k", "UART 921k", "CAN 1M", "UART 5M", "WSS comfortable", "RS485 10M", "WSS limit"]
    y-axis "KB/s" 0 --> 1100
    bar [12, 92, 100, 500, 500, 1000, 1000]
```

The ceiling is justified by the radio link ([the iperf measurement: Seeed
XIAO ESP32-C5 Wi-Fi Throughput Tester](https://wiki.seeedstudio.com/xaio_esp32c5_wifi_throughput_tester/)):

| Radio link | TCP | UDP |
|---|---|---|
| ESP32-C5, 2.4 GHz | 15–17 Mbit/s | 18–27 Mbit/s |
| ESP32-C5, 5 GHz | **27–29 Mbit/s** | ~50 Mbit/s |

WSS+TLS is roughly twice slower than raw TCP. The ceilings in the chart use
the worst case (2.4 GHz); at 5 GHz the C5 has about twice the headroom (a
real limit of ~1.5 MB/s instead of ~1 MB/s).

| Scenario | Total flow | Verdict |
|----------|------------|---------|
| typical: UART 115k + CAN 1 Mbit/s + occasional RS485 | ~200–300 KB/s | 3–5× headroom to comfortable |
| everything at maximum: UART 5M + RS485 10M at once | ~1.5–2 MB/s | above the limit: local capture, not streaming |

### Ceiling 2 — latency

```mermaid
flowchart LR
    dut["DUT"] -- "wire" --> s["Stand<br/>batching 1–5 ms"]
    s -- "WiFi + TCP: 2–10 ms<br/>(retries: spikes of 50–100)" --> srv["Server<br/>relay ~1 ms"]
    srv -- "internet: 0 ms in LAN<br/>20–60 ms from outside" --> c["CI / browser"]
```

| Path to the server | One-way | Works | Never works |
|--------------------|---------|-------|-------------|
| server in the LAN | 5–20 ms | terminal, AT commands, "send a frame — wait for the answer" | measuring DUT timings |
| server on the internet | 30–100 ms | the same, the delay is tolerable | + DUT reaction < 10 ms, bus load, bit errors |

Exact timings are local stand scenarios only (see "Load tests").

### Firmware requirements

| # | Requirement | Why |
|---|-------------|-----|
| 1 | binary stream framing, not JSON | JSON at 300 KB/s bloats and eats CPU |
| 2 | DMA on UART RX | 5 Mbit/s byte by byte ≈ 500k interrupts/s; TWAI has its own queue |
| 3 | store-and-forward: a RAM/flash buffer with resend | WiFi flapping must not ruin a test |
| 4 | one WSS connection, streams multiplexed | a separate TLS per peripheral is unaffordable |
| 5 | blob transfers over the same WSS: chunks of 8–16 KB, an ack window, control frames overtake bulk, sha256 + size verified before flashing | one TLS context and one auth path on the ESP32; priority keeps the pings alive during transfers |
| 6 | SPI expansion: MCP2518 (CAN FD), SC16IS752 (extra UART) | TWAI can't do FD, not enough pins |
| 7 | an SPI slot for a W5500 on the board | optional Ethernet against WiFi jitter |

**Verdict:** the CPU is not the bottleneck. The bottlenecks are the WSS
channel (~0.5 MB/s comfortable) and WiFi jitter; ~95% of scenarios stream as
is, big flows and exact timings are local scenarios.

## Load tests

A load test decomposes into three roles:

- the **generator** — sends requests to the device;
- the **stopwatch** — times the answers;
- the **checker** — compares the result with the expectation.

Today all three usually live in pytest on the CI machine. With bmcloud a
long pipe appears between the generator and the DUT:
CI → internet → server → WiFi → stand → wire. It has two properties:

- **the width is always enough**: RS232 at 115200 is 11.5 KB/s against a
  tunnel ceiling of ~300–500 KB/s, a 30× margin. Bytes are neither lost nor
  slowed down;
- **the round trip is long**: each "request → answer" cycle costs 60–200 ms
  instead of 2–20 with a direct connection.

So the question is not "can load run through the cloud" but "what exactly
does the test measure":

| What the test measures | Through the cloud? | What to do |
|------------------------|--------------------|------------|
| Does the DUT drop bytes under a continuous flow | yes, as is | nothing: the tunnel bandwidth is 30× the line |
| How many commands per second the DUT digests | yes, after a small change | drop the wait-for-answer between sends: send N requests back to back, count answers as they arrive (pipelining) |
| How many milliseconds the DUT thinks about an answer | **no, in principle** | move the generator and the stopwatch onto the stand — the local scenario below |

The prohibition in the third row isn't cured by tuning: a stopwatch on the
CI machine measures the path through the internet, not the device — it will
see "120 ms" while the device actually answers in 3 ms.

### A local scenario for the load test

In CI the test shrinks to "run the load and give me the numbers":

```python
@pytest.mark.asyncio
async def test_rs232_load(stand):
    result = await stand.scenario("rs232_load", requests=1000, mode="max")
    assert result.received == 1000        # nothing was lost
    assert result.latency_ms.p50 < 5      # the median device answer
    assert result.latency_ms.max < 50
```

And the executor lives on the stand — in the stand's C firmware; for the
PC agent, simply a local script — doing what pytest used to do:

```c
for (int i = 0; i < 1000; i++) {
    t0 = now_us();
    uart_write(req, sizeof(req));
    wait_response(resp, 100 /* ms */);
    t1 = now_us();
    record(t1 - t0);          // measured a centimeter from the pin — honest
}
report("rs232_load", count, p50, max);
```

The roles are distributed like this: **the generator and the stopwatch are
on the stand, the checker is in pytest**. The executor is universal and
parameterized (how many requests, at what rate, which pattern): the cloud
delivers the parameters and takes back one JSON with the numbers. The
`stand.scenario(...)` interface is the same for the PC agent (phase 1) and
the hardware stand (phase 2) — when the phases change, the test doesn't.

## Competitors and neighbors

Every cell: the core answer first, caveats in parentheses. The bmcloud column
is the target state (see the sections above); the rest is factual.

| | bmcloud | vcon.io | Labgrid | LAVA | Spotflow / Memfault |
|---|---|---|---|---|---|
| What it is | a dispatcher of integration stands | a "flash and read the UART" cloud | an open-source stand framework | a stand farm (Linaro) | observability for firmware from inside |
| Agent | the stand board or a PC agent (one outgoing WSS) | an ESP32 board (wired to the DUT) | an exporter (on a bench PC) | a dispatcher (on a bench PC) | an SDK (inside the DUT firmware) |
| Bench PC required | no (the stand is self-contained) | no (a wired board) | yes (a host for the exporter) | yes (a host for the dispatcher) | — (no bench at all) |
| Stand behind NAT | yes (one outgoing WSS) | yes (outgoing connection) | yes (exporter dials out; a public coordinator or VPN — an unorthodox setup) | partly (a reachable lab network is assumed) | — |
| Hosting | self-hosted (one binary + SQLite) | their cloud (firmware passes through their servers) | self-hosted (a Python stack) | self-hosted (multi-component, heavy) | their cloud |
| Entry cost | low (run one binary, connect a board) | low (wire a board, get a key) | high (coordinator + exporter + configs) | high (a farm to operate) | low (add the SDK) |
| DUT flashing | SWD or a bootloader (a protocol job + blob transfer) | SWD | yes (any probe the exporter drives) | yes (depends on the stand setup) | OTA only (needs live firmware) |
| CAN / RS232 / RS485 / IO / power | native (on the stand board) | no (SWD + UART only) | yes (assembled from external PDUs, relays, adapters) | partly (depends on the setup) | no |
| DUT network services (WS, Modbus TCP) | yes (a tunnel, level 2) | no | yes (if the exporter host sits on the DUT's network) | yes (on the dispatcher's network) | — (the DUT reaches the cloud itself) |
| Queue for the hardware | yes (leases; planned) | no | yes (a lease coordinator) | yes (device allocation) | — |
| Existing tests run unchanged | yes (socket://, socketcand, any TCP client) | no (tests read the log via their API) | no (tests are written against the Labgrid API) | no (jobs are written for LAVA) | — |
| Crash registers / core dump | yes (an SWD halt; a protocol event + artifact) | no | partly (through an attached debugger) | no | yes (core dumps with decoding) |
| Embedded Linux CI (boot, SSH, rootfs) | no (bare-metal focus) | no | yes (its home ground) | yes (its home ground) | — |
| Equipment ecosystem | one stand board (covers the common 80%) | — (two interfaces) | huge (years of drivers: PDUs, relays, probes) | large (board farm hardware) | — |
| Web UI out of the box | yes (devices, jobs, logs, artifacts) | yes (their dash) | no (CLI and a client library) | yes (a web UI) | yes (dashboards) |
| Works with a dead DUT | yes (external SWD access) | yes | yes | yes | no (silent when the firmware is dead) |
| Audience | small teams, distributed stands, a lab + CI | CI for firmware | embedded teams (a managed lab) | large labs | a fleet of devices in the field |

## Everything in one table

| Question | Answer |
|----------|--------|
| How does the stand sit behind NAT? | It connects to the server itself (outgoing WSS). No inbound ports are needed. |
| How does CI reach the peripherals? | Never directly. Only REST to the server; the server relays into the stand's WSS. |
| How does the user see live logs? | The browser holds a WebSocket to the server; the server forwards the stand's streams. |
| How do we learn which peripherals exist? | The stand reports the list itself on connect (capabilities). |
| What about the stand's own firmware? | It is a bmcloud device too: updated through the same "flash" mechanism. |
