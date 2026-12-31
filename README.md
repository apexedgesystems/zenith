# Zenith

Real-time operations interface for flight software: [Apex CSF](https://github.com/apexedgesystems/apex_csf), NASA cFS, and F-prime.

Zenith connects to targets over per-target wire protocols -- one
console for Apex CSF (TCP/APROTO), NASA cFS (CCSDS SPP over UDP),
and F-prime (CCSDS TM frames over a listening TCP port), all
running side by side -- provides a REST API for commanding and
telemetry, and serves a real-time web UI for visualization,
configuration, and system management. Zero hardcoded
component knowledge -- all application-specific behavior comes from
per-target build artifacts (struct dictionaries, app manifest, plot
layouts, command catalog) loaded at deploy time, and the layers above
the transport are protocol-neutral by construction: each target
declares its full transport (protocol, carrier, ports, connect-time
init) in config, command surfaces a protocol lacks answer 501, and a CI
boundary test forbids generic code from referencing any one protocol
family or flight framework.

```
+--------------------+   TCP: SLIP + APROTO    \
|  Apex Application  | <---------------------->  \
|  (Pi, Thor, ...)   |      full command surface   \
+--------------------+                              \   +--------------------------+
                                                     >  |        Zenith            |
+--------------------+   UDP: CCSDS space packets   /   |   Rust backend (axum)    |
|    NASA cFS        | ---------------------------->    |   React frontend         |
|  (CI_LAB/TO_LAB)   |   zenith arms the downlink  /    |   SQLite + WAL pool      |
+--------------------+                            /     |                          |
                                                 /      |   - REST API             |
+--------------------+   TCP: CCSDS TM frames   /       |   - WebSocket telemetry  |
|     F-prime        | ------------------------/        |   - Multi-target         |
|   (deployment)     |   dials IN; zenith listens       +--------------------------+
+--------------------+                                             |
                                            Per-target definitions (TOML) +
                                            generated artifacts (JSON)
                                            +--------------------------+
                                            |  app_manifest.json       |
                                            |  structs/*.json          |
                                            |     or records.json      |
                                            |  telemetry.json          |
                                            |  commands.json           |
                                            |  on_connect.json         |
                                            +--------------------------+
```

## Per-Target Plugin Architecture

Zenith ships with zero application knowledge. Each target you want to
control gets its own config directory with the build artifacts that
describe what's running on that target:

```
targets/
  pi-ops-demo/            # An Apex application
    app_manifest.json     # Component registry: fullUid, name, type, instance
    structs/              # apex_data_gen output, one JSON per component;
                          #   a field may name an entry in the file's
                          #   enums table ("enum": "DriveMode") and the
                          #   UI shows the value's name beside the number
      ApexExecutive.json  #   - struct definitions with field types and offsets
      Scheduler.json      #   - categories: STATIC_PARAM / TUNABLE_PARAM /
      WaveGenerator.json  #     STATE / INPUT / OUTPUT / TELEMETRY
      SystemMonitor.json
      ...
    telemetry.json        # Plot layout presets (which channels to chart)
    commands.json         # Per-component command catalog (quick commands,
                          #   typed field forms, response decoding hints)

  cfs-cpu1/               # A cFS instance
    app_manifest.json     # Same schema, different generator (cfs-dictgen)
    structs/              # Layouts extracted from the flight build's DWARF
    telemetry.json
    on_connect.json       # Named steps sent on connect (enable the downlink)

  fprime-demo/            # An F-prime deployment
    records.json          # Record dictionary: one table of channel id, name,
                          #   type, size + the packet/record header shape, byte
                          #   order, and the wire layout of undecoded records
    telemetry.json
```

The same backend binary serves any configured target. A target
definition names the directory and the conventional filenames inside
it are found automatically:

```toml
[[targets]]
name = "Pi - Ops Demo"
host = "192.168.1.119"
dir = "/data/targets/pi-ops-demo"   # everything above, by convention
```

Individual paths (`manifest`, `structs_dir`, `telemetry_config`,
`commands_config`, `connect_init`) still override the convention for
directories that do not follow it. An aproto-slip target's directory
can also be handed to a **running** zenith -- Add Target takes it, and
the target comes up with named channels, its command catalog, and its
curated plots, without restarting the server or dropping other
targets' links. Add Target creates aproto-slip targets only and
refuses a directory with connect steps (`on_connect.json`): stream
protocols (the cFS and F-prime targets) and connect-init sequences are
configured in `config.toml`.

The config directory is always generator output, one generator per
framework, all emitting the same neutral format: apex targets use
`apex_data_gen`; cFS targets use `tools/cfs-dictgen` (extracts
exact struct layouts from the flight build's DWARF debug info --
the same binaries the software runs, so dictionaries cannot drift
from the wire); F-prime targets use `tools/fprime-dictgen` (a pure
transform of the deployment's build-generated JSON dictionary into
a record dictionary -- record-shaped telemetry is a first-class
dictionary form, one readable table of channel ids, names, types,
and sizes, plus the byte layout of every channel it does not
decode so the walker steps over them -- plus display layouts).
Dictionaries carry a generator-measured `byte_order` stamp, so
big-endian wires (F-prime by spec, big-endian flight processors by
ELF ident) decode correctly with zero configuration.

## Pages

| Page              | Purpose                                                                                                                                                                                                                                                                                                                                                 |
| ----------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Login**         | Shown when auth is on and nobody is signed in: user name and password, a refusal shown in place. After an idle or absolute expiry the same form covers the page the session ended on, which stays mounted but hidden, so unsent input survives and nothing is resent.                                                                                   |
| **Dashboard**     | Per-target health cards auto-discovered from struct dicts, flagged by the target's health rules, enum-typed values shown by name. Executive summary banner. Component registry with status dots (probed by command on apex targets; "telemetry heard in the last 30 s" on telemetry-only links). Connect / disconnect / add target.                     |
| **Telemetry**     | Multi-signal strip charts with hover crosshair, per-plot time windows, threshold lines, drag-to-reorder, layout presets from `telemetry.json`, user-saved layouts in DB, pause/resume, 2-column grid, PNG/CSV export, historical data backfill. Tiered (downsampled) history renders as min/max envelope bands with mean [min..max] crosshair readouts. |
| **Operations**    | System controls: Sleep/Wake, Pause/Resume, Set Verbosity, Restart Executive (with auto-reconnect). Per-component Lock/Unlock with visual lock state. Library hot-swap (lock + upload .so + reload + auto-unlock). In-page audit feed of issued commands.                                                                                                |
| **Command**       | Generic APROTO command console: pick a component from the catalog, fill typed fields, send. Quick command presets. Response display with "Interpret as..." dropdown that decodes the raw bytes against any per-target struct of matching size.                                                                                                          |
| **Tunables**      | Edit TUNABLE_PARAM blocks for any component (auto-discovered). Decoded field table with editable values per the struct dict types. Apply button does TPRM upload + RELOAD_TPRM. Variable-length TPRM support for Scheduler-style header + entries layouts.                                                                                              |
| **INSPECT**       | Browse any registered data block on any component for any category (STATIC_PARAM / TUNABLE_PARAM / STATE / INPUT / OUTPUT). Decoded field table with type info. Auto-refresh toggle (1 Hz) for live state debugging.                                                                                                                                    |
| **File Transfer** | Drag-and-drop file upload to any path on the target via APROTO. Single-file with size cap. Per-target export of telemetry as CSV.                                                                                                                                                                                                                       |
| **Storage**       | Live capacity gauge against the configured cap with fill rate and time-to-cap projection, per-target usage bars with trim/delete controls, the pipeline accounting table (decoded = written + counted drops), FIFO/retention counters, retention-ladder card (per-band populations), manual downsample.                                                 |
| **Audit Log**     | Append-only log of operator actions: every command, tunable update, file upload, target connect/disconnect/add/remove, library swap, storage trim, delete and downsample; with auth on also sign-in (console or token), refusals, sign-out, session expiry and the streams it closed. Filterable by actor / target / IP / status. Auto-refresh option.  |

## Sidebar Features

- Live target list with connection state dots (green connected; amber
  listening, for a tcp-listen target waiting for its deployment to
  dial in or a UDP target not yet heard from; grey down)
- **Per-target storage strip** -- shows samples + bytes per target
- **Right-click target menu**: Connect / Disconnect, Copy address,
  **Auto-reconnect toggle** (persisted across browser sessions),
  Export telemetry CSV, Trim oldest 25%, Remove target
- Add Target form for runtime target creation (aproto-slip targets;
  other protocols are declared in `config.toml`)

## Stack

| Layer         | Technology                                                                                 |
| ------------- | ------------------------------------------------------------------------------------------ |
| Backend       | Rust (axum, tokio, rusqlite)                                                               |
| Frontend      | React 19, TypeScript strict, Canvas API                                                    |
| Storage       | SQLite (WAL mode) with read connection pool (1 writer + N readers)                         |
| Protocol      | APROTO over TCP + SLIP framing                                                             |
| Tests         | `cargo test --lib --bins` (215 + 33 tests) + Vitest with React Testing Library (157 tests) |
| Benches       | criterion + pprof flamegraphs                                                              |
| Auth          | Console sign-in with server-side sessions; JWT bearer tokens for API clients (default off) |
| Rate limiting | Per-IP token bucket on POST endpoints (when auth is on)                                    |
| Deploy        | Docker (multi-stage Rust + Node -> trimmed Debian root on scratch)                         |

## Build Artifacts (from Apex release)

| Artifact            | Generator                             | Purpose                                                             |
| ------------------- | ------------------------------------- | ------------------------------------------------------------------- |
| Struct dict JSONs   | `apex_data_gen`                       | Field-level decoding of telemetry, params, state, inspect responses |
| `app_manifest.json` | `make zenith-target`                  | Component registry: fullUid, name, type, instance index             |
| `telemetry.json`    | `make zenith-target` (then customize) | Plot layout presets (auto-generated defaults, user-customizable)    |
| `commands.json`     | `make zenith-target`                  | Per-component command catalog with field types                      |
| TPRM binaries       | `apex_tprm_compile`                   | Runtime configuration loaded by apex on startup                     |

Uploaded tunable payloads carry the TPRM format A v4 prelude (magic,
version, reserved bytes, a 64-bit size, target uid, layout hash, body
CRC), which the vehicle verifies before any payload reaches a
component. Apex CSF vehicles built from apex_csf 2543279 (2026-09-10)
or later require it, and earlier ones refuse it. The byte-level
contract lives in `compat/tprm/` -- a deliberate copy of the
producing repo's golden vectors, taken from apex_csf 5bda98c; the
backend conformance suite fails CI on any divergence, and the copy's
README documents the refresh procedure. The contract and the demo
target directories under `targets/` were proven against apex_csf
d8d003c.

## Refreshing a Target Directory

Everything under `targets/<name>/` is disposable generator output --
no file in it is hand-maintained. When the producing repo's
components change:

```bash
# in the apex repo
make apex-data-db && make zenith-target APP=MyApp
# in zenith
rm -rf targets/<name> && cp -r <apex>/build/*/zenith_targets/MyApp targets/<name>
```

The committed target files are prettier-formatted, so run `make format`
after the copy; raw generator output fails `make format-check`
otherwise.

On the next startup zenith re-syncs config-seeded layouts to the new
file (stale ones removed, changed ones updated) and leaves DB-saved
user layouts untouched. Operator-curated layouts belong in the
database (save them from the Telemetry page); the layout picker
flags any saved layout whose channels no longer exist in the
refreshed dictionaries. Back curation up with
`GET /api/targets/{id}/telemetry/layouts/export`.

## Quickstart

### Run the published image

Nothing to build. The image carries a default config and the demo
target directories for all three frameworks, so it boots as is:

```bash
docker run -d --name zenith --network host --read-only \
  -v zenith-data:/var/lib/zenith \
  ghcr.io/apexedgesystems/zenith:latest
# http://localhost:8080
```

Or with compose, which adds the restart policy and the capability
limits:

```bash
curl -O https://raw.githubusercontent.com/apexedgesystems/zenith/main/deploy/docker-compose.yml
docker compose up -d
```

That file runs the latest release; the copy attached to each release
after v0.2.0 runs that release. Pin a release after v0.2.0 with
`ZENITH_IMAGE=ghcr.io/apexedgesystems/zenith:<tag>`: the file's settings
are for images that run the server as uid 10001, and v0.2.0, which runs
as root, goes with its own release's compose file and
`ZENITH_IMAGE=ghcr.io/apexedgesystems/zenith:v0.2.0` (that file names
`latest` too).
Three settings come from the environment when set: `ZENITH_PORT`
(the front door, default 8080), `ZENITH_DB_PATH` (default
`/var/lib/zenith/zenith.db`, inside the persistent volume), and
`ZENITH_AUTH_SECRET` (see Authentication and Audit). Everything else
is the config file.

To run your own targets, write a `config.toml` (the Configuration
section below is the reference; the bundled default is
[deploy/config.toml](deploy/config.toml)) and mount it with the
target directories:

```bash
docker run -d --name zenith --network host --read-only \
  -v zenith-data:/var/lib/zenith \
  -v "$PWD/config.toml:/etc/zenith/config.toml:ro" \
  -v "$PWD/targets:/data/targets:ro" \
  ghcr.io/apexedgesystems/zenith:latest
```

The container runs on the host network on purpose: each target's
definition describes its own transport (what it dials, what it
listens on) and the transport layer binds exactly that, so no
per-target port publishing is ever needed.

The server runs as the zenith user, uid and gid 10001, with no
capabilities. The entrypoint starts as root only to hand
`/var/lib/zenith` to that user when anyone else owns it (a volume an
earlier release wrote as root, a fresh bind mount), so an upgrade needs
no manual step. Under the compose files' capabilities root reads the
directory as any other user would, so a bind mount holding a directory
others cannot read (mode 0700, say) cannot be handed over: chown it to
10001:10001 on the host, or start the container once with Docker's
default capabilities. Files mounted into the container, such as the
config and the target directories, must be readable by that user, and
the directories searchable. Started with `--user 10001:10001` the
entrypoint skips the hand-over, and the data directory must already be
writable by that user. A database placed elsewhere (`[storage] path` or
`ZENITH_DB_PATH`) must be writable by uid 10001 too, and so must its
directory. With no capabilities, the server cannot bind a port below
1024 on the host network, for the front door or a target's listen port.

The root filesystem can be read-only, as these examples run it: the
server writes only `/var/lib/zenith`, where SQLite also keeps its
temporary files. Under `--read-only` that directory must be a mounted
volume (without one the container refuses to start); a throwaway run
can mount `--tmpfs /var/lib/zenith` there instead.

The image checks its own health: `zenith --health-check` asks the front
door that `/etc/zenith/config.toml` and `ZENITH_PORT` declare, as the
zenith user and without touching the data directory. Docker runs the
check on a cadence and reports the container healthy at the first check
that passes; the cadence is how often it looks, not a limit on how long
a server takes to become healthy. While the container is starting,
which is until its first passing check or 180 s, whichever comes first,
failed checks do not count, and Docker Engine 25 and later run the
check every second. From then on the check runs every 10 s and failed
checks count, three in a row reading unhealthy; a first pass inside
the 180 s ends that grace at once. So on Engine 25 and later a server
that starts promptly shows as healthy in `docker ps` about a second
after it answers. An older engine runs the check every 10 s from the
start, and the same server shows as healthy up to that much later than
it answers. The image's health
check does not inherit the server's `--config` or `--port` arguments. To
change the port, set `ZENITH_PORT` for both; if the server uses a
different config or listen address, supply a matching container health
check. The image carries only what the server and its entrypoint run:
`docker exec` finds `sh`, coreutils and util-linux, but not apt, bash or
wget, nor grep, sed, find, diff, gzip or perl, and no file with a setuid
or setgid bit. dpkg and its database stay, so a scanner sees every
package.

To give the server a device node, pass it with `--device` and add the
group that owns it on the host, by number, with `--group-add`
(`ls -n /dev/ttyUSB0`; dialout, 20, on Debian and Ubuntu): the server
reaches the device only through that group.
[deploy/docker-compose.yml](deploy/docker-compose.yml) carries the same
as a commented example.

To run the flight side of the bundled demos yourself, two
walkthroughs stand up the stock frameworks from scratch and end at
zenith charts: [docs/DEMO_CFS.md](docs/DEMO_CFS.md) and
[docs/DEMO_FPRIME.md](docs/DEMO_FPRIME.md). The apex ops demo ships
with Apex CSF.

### Build from source

```bash
# 1. Generate the target config directory from the apex build
#    (in the apex repo; emits manifest, struct dicts, commands, and
#    a default telemetry layout in one step)
make apex-data-db && make zenith-target APP=MyApp
cp -r build/*/zenith_targets/MyApp targets/my-target

# 2. Optional: curate plot layouts IN THE UI and save them -- saved
#    layouts live in zenith's database, not in the target directory.

# 3. Configure
cat > config.toml << 'EOF'
[server]
host = "0.0.0.0"
port = 8080

[storage]
path = "/var/lib/zenith/zenith.db"
retention_hours = 24            # Telemetry older than this is deleted; 0 keeps it
max_db_size_mb = 2048

# Optional age-based retention ladder: newest window at full
# resolution, older data as envelope buckets (mean + min/max +
# count) so spikes stay visible while the cap holds far more
# history. See config.toml for the [storage.tiers] keys. The coarse
# tier starts at mid_horizon_hours: unless retention_hours is 0 or
# longer, retention deletes what it would hold, and boot warns.

[[targets]]
name = "My Target"
host = "192.168.1.100"
port = 9000
manifest = "/data/targets/my-target/app_manifest.json"
structs_dir = "/data/targets/my-target/structs"
telemetry_config = "/data/targets/my-target/telemetry.json"
commands_config = "/data/targets/my-target/commands.json"
auto_connect = false
EOF

# 4. Build and run
make run

# 5. Open browser
# http://localhost:8080
```

## Build, Test, Bench

| Command              | Purpose                                                                                                         |
| -------------------- | --------------------------------------------------------------------------------------------------------------- |
| `make run`           | Build production Docker image and start the container                                                           |
| `make run-clean`     | Same but with `--no-cache` -- use when frontend source changed and Docker layer cache is stale                  |
| `make stop`          | Stop the running container                                                                                      |
| `make dev`           | Build + run in foreground (logs to stdout)                                                                      |
| `make test`          | Run **both** backend and frontend test suites                                                                   |
| `make test-backend`  | Backend only: the library's and the server's tests (currently 215 + 33)                                         |
| `make test-frontend` | Frontend only: `vitest run` (currently 157 tests)                                                               |
| `make coverage`      | Both suites once, instrumented; per-file tables and reports in `coverage/` (see docs/TESTING.md)                |
| `make bench`         | Run criterion benches (`protocol`, `storage`, `decoder`)                                                        |
| `make format`        | Run every pre-commit hook over the repo; the formatters fix in place                                            |
| `make format-check`  | The same hooks; fails, showing the diff, when any of them changes a file (CI mode)                              |
| `make lint`          | Clippy with `-D warnings`, then the TypeScript type check and ESLint, in Docker                                 |
| `make fmt-check`     | `cargo fmt -- --check` in Docker, as CI runs it                                                                 |
| `make smoke-boot`    | Boot the built image three ways and check its health, posture, bundled targets and an orderly stop (CI runs it) |
| `make secret-scan`   | Scan the tree and SECRET_SCAN_RANGE commits for secrets with gitleaks (CI runs it)                              |
| `make verify`        | The pull request checks on this checkout, in one command (`make -k verify` reports every part)                  |
| `make clean`         | Remove build output: cargo target directories, frontend packages and bundle, coverage reports                   |
| `make clean-data`    | Remove this checkout's containers and its data volume: the telemetry database is deleted                        |

Builds, tests and lint run inside Docker -- no local Rust or Node
toolchain required. `make format` and `make format-check` run pre-commit
on the host, where the cargo fmt hook needs `cargo` with rustfmt;
`make smoke-boot` needs `docker`, `curl` and `jq` there,
`make version-check` `jq`, and `make secret-scan` `docker`, `git` and
GNU `tar`. `make verify` runs
all of these, so it needs all of that, and it is not identical to the
hosted checks: its hooks can fix files in place, and it scans the
pull request's commits only when `SECRET_SCAN_RANGE` names them
([docs/TESTING.md](docs/TESTING.md) lists the differences).

The `make run` target uses `docker compose build` (not raw
`docker build`) so the resulting image is tagged correctly for compose.
Mixing `docker build -t zenith` with `docker compose up` produces two
unrelated images and silently runs the stale one. The Makefile guards
against this.

## Configuration

```toml
[server]
host = "0.0.0.0"
port = 8080

[auth]
enabled = false                # Sign-in, tokens + rate limiting (default off)
secret = "change-me-in-production"
# session_idle_min = 30        # Console session ends after this long
                               # without input (0: no idle limit)
# session_max_hours = 10       # ...and this long after sign-in
# cookie_secure = true         # Session cookie over HTTPS only; false
                               # for plain HTTP on a trusted network

[storage]
path = "./data/zenith.db"
retention_hours = 24           # Telemetry older than this is deleted; 0 keeps it
max_db_size_mb = 2048          # Size-based FIFO kicks in above this

[[targets]]
name = "Pi - Ops Demo"
host = "192.168.1.119"
port = 9000
auto_connect = false           # Auto-connect on startup
manifest = "/data/targets/pi-ops-demo/app_manifest.json"
structs_dir = "/data/targets/pi-ops-demo/structs"
telemetry_config = "/data/targets/pi-ops-demo/telemetry.json"
commands_config = "/data/targets/pi-ops-demo/commands.json"

[[targets]]
name = "cFS cpu1"              # A NASA cFS instance, same engine
host = "127.0.0.1"             # Commands dial out to CI_LAB here
port = 1234
protocol = "ccsds-spp"         # Space packets...
carrier = "udp"                # ...as datagrams (default: "tcp")
listen_port = 2234             # Local port TO_LAB pushes telemetry to
connect_init = "/data/targets/cfs-cpu1/on_connect.json"
                               # Named init steps sent on connect
                               # (e.g. enable the downlink); generated
manifest = "/data/targets/cfs-cpu1/app_manifest.json"
structs_dir = "/data/targets/cfs-cpu1/structs"
telemetry_config = "/data/targets/cfs-cpu1/telemetry.json"
[targets.apid_map]             # Wire APID -> component uid routing
"0x000" = "0x00C00000"

[[targets]]
name = "F-prime Demo"          # An F-prime deployment, same engine
host = "127.0.0.1"
port = 50050
protocol = "tm+ccsds-spp+records"  # CCSDS TM frames -> space
                               # packets -> id-addressed records
carrier = "tcp-listen"         # The deployment dials IN to zenith
listen_port = 50050
tm_frame_size = 1024           # Mission constant of the build
dir = "/data/targets/fprime-demo"  # records.json + telemetry.json inside
```

A target's definition fully describes its transport: the protocol
(`aproto-slip`, `ccsds-spp`, `slip+ccsds-spp`, `tm+ccsds-spp`,
`tm+ccsds-spp+records`, `raw-slip`), the
carrier (`tcp` dials host:port and reads the stream; `udp` binds
`listen_port` on every interface for inbound datagrams and sends
outbound ones to host:port, listening until its first datagram, from
any sender, and connected from then on; `tcp-listen` binds `listen_port` on every interface and accepts
the target dialing in -- the push-to-ground pattern, with the
connected state tracking the live session, not the bound listener), and an optional `connect_init`
sequence -- a generated
on_connect.json of named steps (bytes + per-step delays) sent in
order on every connect, for stacks that emit nothing until a ground
message enables their downlink. Steps are opaque bytes to zenith;
their names appear in logs and in the connect audit record, and a
step that fails to send tears the link down rather than leaving it
half-armed. Unknown protocols or carriers, a UDP carrier without a
listen port, a broken connect_init file, and two targets claiming
one listen port all refuse to boot. The deployment needs no per-target network config: the
container runs on the host network and binds exactly what
definitions declare.

A target's `health` list is the dashboard's display policy: which
fields read as bad, and when. A bare name means bad when nonzero
(the apex error counters are the default list); a table names one
comparison against a number:

```toml
health = [
  "is_slipping",                          # bad when nonzero
  { field = "last_cmd_result", ge = 2 },  # 1 is an ACK; 2 and up are NACKs
  { field = "board_link", eq = 2 },       # 0 never used, 1 up, 2 lost
]
```

Operators are `eq`, `ne`, `ge`, `gt`, `le`, `lt`, one per rule; a
rule with none or several refuses to boot. Field names match
lowercased with underscores stripped. This is ground-side judgement,
not vehicle truth, so it stays in the zenith config rather than the
generated bundle.

An apex target that pushes no telemetry of its own can be polled
instead: each `[[targets.poll]]` row reads one data block with INSPECT
at `rate_hz` while the link is up and feeds it into telemetry as if
the target had pushed it, decoded as the block of the category it
asked for; a read whose size matches no block of that category is
dropped, counted (`category_mismatch_drops` in `/api/metrics`) and
logged. `uid` is the component's fullUid (`0x` hex or decimal),
`category` the block's (0 STATIC_PARAM .. 4 OUTPUT), and `rate_hz` at
most 50 (default 5); polls share the command path with operators. A
row that cannot run refuses to boot.

```toml
[[targets.poll]]
uid = "0x00DE00"
category = 4                   # OUTPUT
rate_hz = 5.0
```

## Config Validation

On startup, zenith validates all loaded artifacts and logs warnings
for issues. Warnings are non-fatal.

- **Manifest:** application name present, Executive component
  (UID `0x000000`) exists, no duplicate UIDs, valid hex format.
- **Struct dicts:** fields don't extend past struct size, structs
  with nonzero size have field definitions.
- **Telemetry config:** layouts have names, plots have channels.

## Concurrency Model

- **One writer connection** to the SQLite DB (Mutex<Connection>) for
  inserts, FIFO deletions, layout writes.
- **Pool of up to 8 reader connections** (Mutex<Vec<Connection>>) for
  history queries, latest values, layout reads, audit log reads.
  Multiple readers run truly in parallel against WAL.
- **One AprotoClient per target**, owned by the target's task. Holds
  a writer and reader split over the same TCP socket: ACK responses
  flow back through an `mpsc::channel` to the command caller, push
  telemetry flows through a `broadcast::channel` to the WebSocket
  subscribers.
- **Per-target sample broadcast** -> writer task that batches into
  `insert_batch` calls (~50 samples or empty rx, whichever first).

## API Summary

```
# System
GET    /api/health                               # DB writability + per-target state, "degraded" on DB failure
GET    /api/metrics                              # Per-target pipeline counters (drops, failures, latency)
GET    /api/version
GET    /api/audit?limit=N&offset=N
POST   /api/auth/login                           # Bearer token for API clients
POST   /api/auth/ws-ticket                       # Trade a bearer token for a 30s WebSocket ticket
GET    /api/auth/session                         # Console session: user, deadlines, server clock (401 without one)
POST   /api/auth/session                         # Sign in; sets the session cookie
POST   /api/auth/session/refresh                 # Keep-alive after operator input (restarts the idle limit)
DELETE /api/auth/session                         # Sign out; ends the session, clears the cookie

# Targets
GET    /api/targets
POST   /api/targets/add                          # Add an aproto-slip target at runtime (dir optional)
POST   /api/targets/{id}/connect                 # Its state as connect returns: connected or listening (already_ if it was up); 502 if down again by then
POST   /api/targets/{id}/disconnect
POST   /api/targets/{id}/remove
POST   /api/targets/{id}/restart                 # Restart executive (deferred ACK before execve)

# Commands
POST   /api/targets/{id}/noop
GET    /api/targets/{id}/health
GET    /api/targets/{id}/inspect/{uid}?category=N&offset=N&length=N
POST   /api/targets/{id}/command                 # Generic: full_uid and opcode ("0x" hex or decimal), payload_hex
GET    /api/targets/{id}/registry
GET    /api/targets/{id}/commands

# Parameters (TUNABLE_PARAM)
GET    /api/targets/{id}/params
GET    /api/targets/{id}/params/{uid}
POST   /api/targets/{id}/params/{uid}/update     # v4-stamped upload; verify-before-apply on readback-capable targets
POST   /api/targets/{id}/params/{uid}/verify     # vehicle-side VERIFY of the staged payload, no apply
GET    /api/targets/{id}/tprm/staged             # staged-bank digest (declared identity + verdict per file)

# Telemetry
WS     /api/targets/{id}/telemetry/live
GET    /api/targets/{id}/telemetry/latest
GET    /api/targets/{id}/telemetry/history?channel=&start_ms=&end_ms=&limit=
GET    /api/targets/{id}/telemetry/csv
GET    /api/telemetry/stats                      # totals, cap, net fill rate, time-to-cap projection
POST   /api/telemetry/downsample                 # Last hour kept; older rows to 1 min envelopes (audited)

# Operator Preferences (display policy; per target or global)
GET    /api/prefs/{scope}/{kind}                 # scope: global | target:{id}
GET    /api/prefs/{scope}/{kind}/{name}
PUT    /api/prefs/{scope}/{kind}/{name}          # JSON value; 32KB cap on the value as stored, checked after parsing
DELETE /api/prefs/{scope}/{kind}/{name}

# Telemetry Layouts
GET    /api/targets/{id}/telemetry/layouts
POST   /api/targets/{id}/telemetry/layouts/save
DELETE /api/targets/{id}/telemetry/layouts/{layout_id}
GET    /api/targets/{id}/telemetry/layouts/export

# Storage
GET    /api/targets/{id}/storage                 # sample count, channel count, byte estimate
POST   /api/targets/{id}/storage/trim            # Delete the oldest `count` samples (0: none; unset: a quarter)
POST   /api/targets/{id}/storage/delete          # Delete all samples for target

# Files
POST   /api/targets/{id}/upload                  # Generic file upload (base64)
POST   /api/targets/{id}/components/{uid}/library  # Lock + upload .so + reload + auto-unlock

# Struct Dictionaries (per-target)
GET    /api/targets/{id}/structs
GET    /api/targets/{id}/structs/{component}
GET    /api/structs                              # Global fallback dict (usually empty)
GET    /api/structs/{component}                  # Same
```

## Authentication and Audit

Setup: generate a password hash with `zenith --hash-password` (reads
the password from stdin, prints an argon2 PHC string), then set
`[auth] enabled = true`, `username`, `password_hash`, and a `secret`
of at least 16 characters. The secret signs API tokens and is never a
login credential. With auth enabled, startup refuses to boot with the
default secret, a missing or malformed hash, `session_max_hours = 0`,
or a `session_idle_min` longer than `session_max_hours`.

With auth on, the console opens on its own login page. Signing in
creates a session on the server; the browser holds only an opaque id
in a cookie its scripts cannot read (HttpOnly, SameSite=Strict,
Path=/, and Secure unless `[auth] cookie_secure = false`). The server
enforces two limits on every session:

- **Idle** (`session_idle_min`, default 30; 0 turns it off): the
  session ends this long after its last keep-alive. The console sends
  a keep-alive only after operator input (pointer, keyboard, touch),
  at most once a minute. Polling, reloads and the telemetry stream
  never extend a session, so an unattended console signs itself out.
  Two minutes before the idle deadline the console offers to stay
  signed in.
- **Absolute** (`session_max_hours`, default 10): the session ends
  this long after sign-in, whatever its activity. The console states
  the end time during the last ten minutes.

When a session ends (either limit, or Sign out), the server refuses
its requests and closes its telemetry streams (WebSocket close code
1008); target links stay connected and recording continues. After an
expiry the console asks for the password over the page it was on, so
anything typed there is kept; nothing that was refused is resent, and
the next action is the operator's. A reload keeps the session, and so
does a server restart: the database stores a SHA-256 of each session
id, never the id itself.

A request that carries the session cookie with any method but GET,
HEAD and OPTIONS, and a telemetry socket upgrade, must come from the
console's own origin: the browser's `Sec-Fetch-Site:
same-origin` or, from a browser that sends no such header, an `Origin`
equal to `Host`. Anything else is refused with 403. Requests with a
bearer token are not subject to this rule.

API clients use bearer tokens, as before:

- All `/api/*` routes except `/api/auth/login`, signing in and out at
  `/api/auth/session`, and `/api/health` require
  `Authorization: Bearer <jwt>` or a console session. Tokens carry
  `sub` and `exp` (24 h); the token's subject, or the session's user,
  is recorded as the actor on every audited action.
- API clients open the telemetry socket by trading the bearer token at
  `POST /api/auth/ws-ticket` for a 30 s single-purpose ticket passed as
  `?ticket=`. The ticket opens the telemetry socket and nothing else: on
  another route, or sent as a bearer token, it is refused. Long-lived
  tokens on a query string are rejected so they can never reach request
  logs (which record method and path only, never query strings). A
  signed-in console opens the socket with its session and is refused
  tickets, so no token ever reaches the browser.
- Per-IP token bucket rate limit of 10 req/sec (burst 30) on POST
  endpoints, sign-in included. Returns 429 when exceeded. Idle buckets
  are evicted.

When auth is disabled (the default for development), the middleware
is a pass-through, all endpoints are open, there is no login page and
no cookie, no rate limiting applies, and audit entries record the
anonymous actor "operator". This is a deliberate trusted-LAN
development posture; see Deploying Beyond a Trusted LAN for any host
others can reach.

Independent of auth, every request is bounded: history and CSV row
limits clamp at 200k, uploads cap at `[server] upload_max_mb`
(default 50) with remote paths required to be relative and
traversal-free, cross-origin API access is denied unless
`[server] cors_allowed_origins` lists origins, and audit rows prune
after `[storage] audit_retention_days` (default 90; 0 keeps
forever).

The audit log captures every state-changing action regardless of
whether auth is on, and with auth on also sign-in, at the console or
the token login, refused sign-in (recorded under the configured user
name, or "(unknown user)" for any other name, so a password typed into
the wrong field is never logged), sign-out, each session's expiry
(once, under its user, with the limit that ended it: idle or absolute,
also when it expired while the server was down), and telemetry streams
closed because their session ended. View it at `GET /api/audit` or via
the Audit Log page in the UI. Each entry has timestamp, actor, action,
target, detail, status, and source IP.

## Deploying Beyond a Trusted LAN

The default posture is a trusted LAN: auth off, every endpoint open.
For any host others can reach, turn auth on and serve the console over
HTTPS:

1. Generate a password hash:
   `docker run --rm -i ghcr.io/apexedgesystems/zenith:latest --hash-password`
   reads the password from stdin and prints an argon2 PHC string.
2. In `config.toml` set `[auth] enabled = true`, `username` and
   `password_hash`. Leave `secret` out of the file and pass it as
   `ZENITH_AUTH_SECRET` (at least 16 characters, generated, never
   reused; startup refuses the default secret while auth is on).
3. Bind the front door to the loopback (`[server] host = "127.0.0.1"`)
   and put a reverse proxy on the same host in front of it that
   terminates TLS, passes the original `Host` header through, and
   passes WebSocket upgrades through for
   `/api/targets/{id}/telemetry/live` (the console's telemetry stream).
4. Open the proxy's HTTPS address and sign in on the login page.
   Operators are then signed out after `session_idle_min` without
   input and after `session_max_hours` in any case (see
   Authentication and Audit).

Run the container as deploy/docker-compose.yml does: a read-only root
filesystem, and every capability dropped but the three the entrypoint
uses to hand over the data volume (`--read-only --cap-drop ALL
--cap-add CHOWN --cap-add SETUID --cap-add SETGID` with `docker run`).
The server itself runs as uid 10001 and keeps no capability.

The session cookie is Secure by default, so browsers send it over
HTTPS only (and over plain HTTP to `localhost`, for local testing). To
serve plain HTTP on a trusted network instead, set
`[auth] cookie_secure = false`; if the cookie is refused, the login
page says so.

API clients log in at `POST /api/auth/login`, send the token as
`Authorization: Bearer`, and trade it at `POST /api/auth/ws-ticket`
for a 30 s ticket that opens the telemetry socket. Long-lived tokens
never ride the query string; only that ticket does, so request logs
stay clean.

Console sessions are same-origin only. A UI served from another
origin uses bearer tokens: list its origin in `[server]
cors_allowed_origins`. Otherwise leave the list empty (same-origin
only).

With auth on, every `/api/*` route except login, signing in and out,
and health requires a bearer token or a live console session, the
per-IP rate limit applies to POSTs, and every audited action carries
the token's subject or the session's user. The audit log is on
regardless.

## Releases

The declared version lives in the workspace `Cargo.toml`;
`frontend/package.json` and the two lockfiles, which record it too,
must match it. `make version-check` (host side: `jq`) compares
`Cargo.toml`, `frontend/package.json` and the two places
`frontend/package-lock.json` records the version, and
`make version-check TAG=vX.Y.Z` also proves a tag. It does not read
`Cargo.lock`: the locked builds do, so a test run, an image build or a
release rehearsal fails on a `Cargo.lock` that is behind. A release
tag is `v` and a
[Semantic Versioning 2.0.0](https://semver.org/spec/v2.0.0.html)
version, `vX.Y.Z` or `vX.Y.Z-<pre-release>` such as `vX.Y.Z-rc1`, of
at most 128 characters (it is also the image tag); the release
workflow refuses any other tag.
[CHANGELOG.md](CHANGELOG.md) keeps an `Unreleased` section that each
feature branch adds to; a release turns it into a `vX.Y.Z - date`
section. Entries are written for the person upgrading: what changed
for them, one line each, breaking changes first. Engineering detail
stays in commit messages.

To cut a release:

1. Bump the version in `Cargo.toml` and `frontend/package.json`, then
   refresh the lockfiles, which change only in their version lines:

   ```bash
   docker compose run --rm dev sh -c \
     'cargo update --workspace && cd frontend && npm install --package-lock-only --ignore-scripts'
   ```

   Without this the locked builds refuse the bump (`Cargo.lock`) and
   `make version-check` does (`frontend/package-lock.json`, which
   `npm ci` would install from regardless). Retitle the changelog
   section and run `make version-check`.

2. Merge that change to main.
3. Rehearse the merged commit: `gh workflow run release.yml --ref main`
   (below).
4. Tag that commit `vX.Y.Z-rc1` and push the tag. The candidate is
   published under its own tag as a pre-release and leaves `:latest`
   alone; it is the first run of the push, the comparison with the
   booted build and the publish job. Pull it and check it.
5. Tag the same commit `vX.Y.Z` and push the tag.

The release workflow checks that main holds the tagged commit,
and the tag against the declared version and the changelog, before any
build starts, builds the image
natively for amd64 and arm64, boots each build with its bundled config
and checks what it serves and that the server runs unprivileged
(`make smoke-boot`), builds it again with
SBOM and provenance attestations to push it, stops unless the pushed
image is the booted build (`tools/pushed-image-check.sh`), publishes
the multi-arch manifest as
`ghcr.io/apexedgesystems/zenith:vX.Y.Z` and `:latest`, and creates
the GitHub release with that changelog section as its body and the
compose file (its default image set to the tag), the image manifest and
SHA256SUMS attached. A
pre-release tag (`vX.Y.Z-rc1`) publishes under its own tag, marks
the release as a pre-release, and leaves `:latest` alone.

The rehearsal, `gh workflow run release.yml --ref main` on the commit to
be tagged, runs the checks and both builds with a throwaway version and
pushes nothing. A green rehearsal proves that commit builds and boots
on both architectures, declares one version and has its changelog
section. The push, the comparison with the booted build and the publish
job run only on a tag, which is why a candidate tag comes before the
release's. That main holds a commit says where it came from, not that
its tree passed the pull request checks: those ran on the pull request,
and `gh workflow run ci.yml --ref main` runs them on the merged commit.
Workflow actions are pinned by commit; dependabot proposes their
updates.

## License

MIT
