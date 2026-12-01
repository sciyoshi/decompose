# decompose

![decompose logo](assets/logo.svg)

**Run your stack at native speed.**  
`decompose` is a Rust process orchestrator for local development and agentic coding loops.

No image builds. No container cold starts. No bridge-network translation overhead.  
Just your real processes, fast, with a familiar compose-like interface.

![decompose tui demo](assets/tui-demo.gif)

## Documentation

- [Getting started](docs/src/getting-started.md)
- [Managing a running project](docs/src/managing-projects.md)
- [Environment and interpolation](docs/src/environment.md)
- [Output and scripting](docs/src/output.md)
- [Troubleshooting](docs/src/troubleshooting.md)
- [Configuration reference](docs/src/configuration.md)

## Installing

### From crates.io

```bash
cargo install decompose
```

Requires Rust 1.88 or later. If you don't have Rust installed, grab it from [rustup.rs](https://rustup.rs/).

### Prebuilt binaries

Download a tarball for your platform from the [latest release](https://github.com/sciyoshi/decompose/releases/latest), extract it, and put `decompose` on your `$PATH`. Builds are published for:

| Target | OS | Arch |
|---|---|---|
| `x86_64-unknown-linux-gnu` | Linux | x86_64 |
| `aarch64-unknown-linux-gnu` | Linux | ARM64 |
| `aarch64-apple-darwin` | macOS | Apple Silicon |

Quick install example (macOS Apple Silicon):

```bash
curl -sL https://github.com/sciyoshi/decompose/releases/latest/download/decompose-aarch64-apple-darwin.tar.gz \
  | tar xz -C /usr/local/bin
```

### With Nix

Run without installing:

```bash
nix run github:sciyoshi/decompose -- up
```

Or install into your profile:

```bash
nix profile install github:sciyoshi/decompose
```

You can also add it as a flake input in your own `flake.nix`:

```nix
inputs.decompose.url = "github:sciyoshi/decompose";
```

The flake also exposes a `devShell` for contributors — `nix develop` drops you into a shell with `cargo`, `rustc`, `rustfmt`, and `clippy` pinned.

### With Flox

The owner of the personal `sciyoshi` FloxHub catalog can install the published
package into a Flox environment:

```bash
flox install sciyoshi/decompose
```

Releases publish to `sciyoshi/decompose` for
Apple Silicon macOS and ARM64 and x64 Linux. The personal `sciyoshi` catalog is
only accessible to its owner.

To build and publish a new version from this repository:

```bash
flox build decompose
# Commit and push all build inputs before publishing.
flox publish --org sciyoshi decompose
```

Flox reads the package version from `Cargo.toml` and publishes for the host
platform. The release workflow runs on all three platforms
when a version tag is pushed, then installs each published package to verify it.
CI authenticates with the `FLOX_FLOXHUB_TOKEN` environment secret in the GitHub
`flox` environment.
The token must have publishing access to the `sciyoshi` catalog.
The workflow can also be dispatched manually with an existing release tag.
For packaging-only corrections after a release, its optional `flox-source-ref`
input selects a pushed source revision for Flox; its package version must still
match the release tag. Binary assets continue to use the original release tag.

### From source

```bash
git clone https://github.com/sciyoshi/decompose
cd decompose
cargo build --release
```

The binary will be at `target/release/decompose`. You can also use `cargo install --path .` to install it directly into your Cargo bin directory.

### Shell completions

`decompose completion <shell>` prints a ready-to-source completion script for
`bash`, `zsh`, `fish`, `powershell`, or `elvish`. The bash, zsh, fish, and
PowerShell scripts also do dynamic completion: on `start`, `stop`,
`restart`, `kill`, `logs`, `exec`, `run`, and `up`, tab-completion pulls
service names from `decompose config --json`, and `--session` /
`--project-name` values are pulled from `decompose ls --json`. The helpers
forward `--file`, `-e`/`--env-file`, `--session`/`--project-name`, and
`--disable-dotenv` to the backing config call so completion is correct in
multi-project and multi-session setups. `jq` is optional but recommended;
without it, a `sed` fallback parses the JSON.

The Nix flake installs bash, zsh, and fish completion files into the package
output automatically. `cargo install decompose` installs the same completion
generator as part of the `decompose` binary; Cargo does not support installing
shell completion files or editing shell startup files during `cargo install`,
so Cargo users should source or write the generated script as shown below.

**bash** — add to your `~/.bashrc`:

```bash
source <(decompose completion bash)
```

Or install system-wide once (e.g. under `bash-completion`):

```bash
decompose completion bash | sudo tee /etc/bash_completion.d/decompose > /dev/null
```

**zsh** — drop the script somewhere in your `$fpath`:

```bash
mkdir -p ~/.zfunc
decompose completion zsh > ~/.zfunc/_decompose
# then, in ~/.zshrc, before `compinit`:
#   fpath=(~/.zfunc $fpath)
#   autoload -U compinit && compinit
```

Or source directly in `~/.zshrc`:

```bash
source <(decompose completion zsh)
```

**fish**:

```bash
decompose completion fish > ~/.config/fish/completions/decompose.fish
```

**PowerShell** — add to your `$PROFILE`:

```powershell
decompose completion powershell | Out-String | Invoke-Expression
```

**elvish** — write to a module file and `use` it from `rc.elv`:

```bash
decompose completion elvish > ~/.config/elvish/lib/decompose.elv
# then add `use decompose` to ~/.config/elvish/rc.elv
```

## Why this is better for day-to-day coding

- **Native performance**: run directly on host processes and filesystems.
- **Faster inner loops**: no Dockerfile rebuilds just to iterate on app code.
- **Lower complexity**: no container networking setup for every local workflow.
- **Agent-friendly**: predictable JSON/table output and deterministic control from other tabs.
- **Familiar UX**: `up`, `ps`, `down`, compose-style YAML, dependencies, replicas.

## Built for humans and agents

- `decompose up` starts in the background and waits for initialization and readiness.
- `Ctrl-C` or TERM stops an environment launched by `up --foreground` and waits for cleanup. When `up --foreground` attaches to an existing environment, Ctrl-C only detaches.
- `up`, `up -d`, and `up --tui` start environments that outlive their client. Leaving `attach`, `logs -f`, or the TUI does not stop services.
- `decompose up -d` starts and returns immediately.
- `decompose up --foreground` starts and streams logs.
- `decompose up` (also `up --wait` or `up -d --wait`) waits for initialization and readiness, with an inline progress display on terminals and lifecycle messages when redirected. Use `--json` for one final machine-readable result.
- Interactive `up` also reports startup progress and completion through [OSC 7501](https://www.superlogical.com/rex/docs/build/program-status), supported by Rex. Set `DECOMPOSE_NO_PROGRAM_STATUS=1` to disable these reports; JSON, redirected output, and `TERM=dumb` never emit them.
- `decompose ps` reports empty state instead of error when nothing is running.
- Use `decompose down` from any tab/agent to stop the environment.

## Reproducible with Nix

This repo ships a `flake.nix` so you can pair **Nix + decompose** and get most of Docker's local-dev benefits (isolated environments, consistent versions across machines) without container runtime overhead.

```bash
nix develop
cargo test
```

Nix pins the toolchain and dependencies; `decompose` orchestrates native processes on top of that reproducible environment.

## Commands

```
decompose up [-d|--detach] [--wait] [--foreground] [--no-deps] [SERVICE...]
decompose down
decompose ps
decompose attach
decompose logs [-f|--follow] [-n|--tail N] [SERVICE...]
decompose start [SERVICE...]
decompose stop [SERVICE...]
decompose restart [SERVICE...]
```

Global flags (`--file`, `--session`, `-e`, `--disable-dotenv`, `--json`,
`--table`) go **before** the subcommand:

```bash
decompose --file compose.yml --session myproject ps --json
```

## CLI usage examples

### Basic lifecycle

```bash
# Start everything in the background
decompose up -d

# Check what is running
decompose ps

# Follow all logs
decompose logs -f

# Tear down the environment
decompose down
```

### Starting specific services

```bash
# Start only the web and api services (dependencies are started automatically)
decompose up -d web api

# Start services without pulling in dependencies
decompose up -d --no-deps web
```

### Managing individual services

```bash
# Stop a single service
decompose stop worker

# Start it back up
decompose start worker

# Restart one or more services
decompose restart web api
```

### Viewing logs

```bash
# Stream logs from all services
decompose logs -f

# Show the last 100 lines from a specific service
decompose logs -n 100 web

# Follow logs for two services
decompose logs -f api worker
```

Service output is stored as JSONL under
`$XDG_STATE_HOME/decompose/<instance>/logs/` (default:
`~/.local/state/decompose/<instance>/logs/`). Each replica has its own files,
with a readable service prefix, a hash of the service name, and a replica
index. The identity stays the same when scaling changes the display name
from `api` to `api[1]`. Small `.meta.json` files let readers select services
without scanning unrelated output.

Records contain a UTC `timestamp` formatted with nanoseconds, `service`, `replica`,
display `name`, `stream` (`stdout`, `stderr`, or lifecycle `event`), `message`,
and `partial`. Combined output merges available records by capture timestamp;
equal timestamps use a stable file-order tie-breaker. There is no global
sequence counter or guaranteed ordering between independent processes.

Output is split at 64 KiB of input, keeping UTF-8 characters intact. Oversized
lines appear as multiple display lines; `partial: true` marks size-limited
chunks. Invalid UTF-8 is replaced for display. Readiness regexes match each
chunk individually. Readers retain incomplete JSON records between polls.
Each replica retains at most four 10 MiB files (40 MiB total); older generations
are deleted. A follower that falls behind retention cannot recover deleted
output. Logs reset when a new daemon starts, but survive individual service
restarts and reloads.

Daemon diagnostics remain separate in `<instance>.log`, reset at daemon
startup. CLI and TUI output remains human-readable. The new CLI can still
read an older daemon's combined text log. **On-disk compatibility:** older
CLIs and scripts reading `<instance>.log` cannot read the new service logs;
upgrade those readers before starting a daemon with this storage format.

### Multi-file configuration

```bash
# Merge a base config with development overrides
decompose --file base.yml --file dev.yml up -d

# Check status using the same file set
decompose --file base.yml --file dev.yml ps
```

### Including reusable services

```yaml
include:
  - ${FLOX_ENV}/share/decompose/nats.yaml
  - path: ${FLOX_ENV}/share/decompose/temporal.yaml
    processes: [temporal] # includes transitive dependencies
processes:
  nats:
    environment: {NATS_PORT: '4223'} # inherits the fragment's command
```

Includes merge in order, then local definitions override them. Duplicate imported
processes require an explicit local definition. Included files use the root
project's `.env` and relative service paths. Use `${DECOMPOSE_PROJECT_DIR}` for
writable data and `${DECOMPOSE_FILE_DIR}` for assets next to a fragment.
`decompose config --json` reports process provenance.

The flake exposes `lib.mkFragment { pkgs, name, src, substitutions }` to package
YAML with absolute binary store paths. See the [include and packaging guide](docs/src/fragments.md)
for merge rules, path handling, and a complete Nix example.

### Output modes

```bash
# Machine-readable JSON (useful in scripts and CI)
decompose ps --json

# Human-friendly table
decompose ps --table

# Pipe JSON into jq
decompose ps --json | jq '.processes[] | select(.state == "running")'
```

### Session isolation

```bash
# Run two independent environments from the same directory
decompose --session staging up -d
decompose --session canary  up -d

# Inspect each independently
decompose --session staging ps
decompose --session canary  ps

# Tear down one without affecting the other
decompose --session staging down
```

### Attaching to a running environment

Use an instance ID from `decompose ls` to target an environment from any
directory, for example `decompose --session 0123456789abcdef ps` or
`decompose --session staging attach`. A named session's instance ID is the
name itself; other environments use a 16-character hash of their config paths.
Session names may contain ASCII letters, digits, `-` and `_` (up to 64
characters) and must start with a letter or digit.

```bash
# Start detached, then reattach from another terminal
decompose up -d
decompose attach

# Ctrl-C detaches without stopping the daemon
```

### Environment files

```bash
# Load an extra env file
decompose -e secrets.env up -d

# Skip automatic .env loading
decompose --disable-dotenv up -d
```

## Output modes

Text is the default, including in pipes and CI. Global `--json` selects
structured results and diagnostics; `--table` explicitly selects text.
Finite commands emit one result on stdout, while logs and attached sessions
emit JSON Lines. Command failures go to stderr once. `run`/`exec` child streams,
help/version, and completion scripts retain their native output.

This changes the previous implicit piped JSON and result shapes. See
[CLI output and migration](docs/cli-output.md) for schemas, exceptions, and
updated scripting examples.

## Runtime model

- Per-environment daemon, isolated by working directory + config path hash.
- Local socket IPC via [`interprocess`](https://docs.rs/interprocess/latest/interprocess/local_socket/index.html).
- XDG-aware paths:
  - socket: `$XDG_RUNTIME_DIR/decompose/<instance>.sock` (fallbacks applied)
  - state: `$XDG_STATE_HOME/decompose/<instance>.pid` and `.log`

## Configuration reference

### Config file discovery

If `-f/--file` is omitted, decompose looks for the first matching file in the
current directory:

1. `decompose.yml`
2. `decompose.yaml`
3. `compose.yml`
4. `compose.yaml`

When using automatic discovery, `decompose.override.yaml` in the current
directory is loaded on top of the discovered file if it exists. Explicit `-f`
flags disable this automatic override; include it with another `-f` if needed.

Multiple `-f` flags merge with overlay semantics -- later files override
earlier ones.

### Quick example

```yaml
processes:
  hello:
    command: "echo hello"
  date:
    command: "date"
    depends_on:
      hello:
        condition: process_completed_successfully
```

```bash
decompose up
decompose ps
decompose down
```

### Global settings

These are top-level keys in the YAML file, alongside `processes`.

```yaml
environment:            # Global env vars applied to every process
  SHARED_KEY: value

exit_mode: wait_all     # How the daemon behaves when processes exit

disable_env_expansion: false  # Disable ${VAR} interpolation globally
```

| Field | Type | Default | Description |
|---|---|---|---|
| `include` | list | `[]` | Paths or `{path, processes?}` entries importing reusable processes and global environment. |
| `environment` | map or list | `{}` | Environment variables applied to all processes. Accepts a YAML map (`KEY: value`) or a list of `KEY=VALUE` strings. |
| `exit_mode` | string | `wait_all` | Controls daemon behavior when processes exit. One of: `wait_all` (keep running until all processes finish or `down` is called), `exit_on_failure` (stop everything if any process exits non-zero), `exit_on_end` (stop everything when any process exits). |
| `disable_env_expansion` | bool | `false` | When `true`, disables content interpolation. Include paths still expand. |
| `processes` | map | `{}` | Process definitions and partial overrides. At least one process must exist after includes and overlays are merged. |

### Process settings

Each key under `processes` defines a named service.

```yaml
processes:
  web:
    command: "npm start"
    description: "Frontend dev server"
    working_dir: "./frontend"
    environment:
      PORT: "3000"
    env_file:
      - "frontend.env"
    disabled: false
    replicas: 1
    ready_log_line: "Listening on port \\d+"
    restart_policy: on_failure
    backoff_seconds: 2
    max_restarts: 5
```

| Field | Type | Default | Description |
|---|---|---|---|
| `command` | string | *required after merging* | Shell command to run. Executed via the system shell. |
| `description` | string | `null` | Optional human-readable description. |
| `working_dir` | string | project directory | Working directory for the process. Relative paths resolve from the first root config directory, including in fragments. |
| `environment` | map or list | `{}` | Per-process environment variables. Same format as the global `environment` (map or list of `KEY=VALUE`). Merged on top of global vars. |
| `env_file` | list of strings | `[]` | Additional `.env` files to load for this process. Relative paths use the project directory; `${DECOMPOSE_FILE_DIR}` addresses fragment assets. |
| `disabled` | bool | `false` | When `true`, the process is visible in `ps` output but not auto-started by `up`. Can be started explicitly with `start`. |
| `replicas` | integer | `1` | Number of instances to run. When greater than 1, instances are named `service[1]`, `service[2]`, etc. Must be at least 1. |
| `ready_log_line` | string (regex) | `null` | A regex pattern matched against process stdout/stderr. When a line matches, the process is marked as "log ready". Required if any other process depends on this one with `process_log_ready` condition. |
| `restart_policy` | string | `no` | Restart behavior: `no` (never restart), `on_failure` (restart on non-zero exit), `always` (restart on any exit). |
| `backoff_seconds` | integer | `1` | Delay in seconds between restart attempts. |
| `max_restarts` | integer or null | `null` | Maximum number of consecutive restarts; resets after 60s of stable running. `null` means unlimited. |

### Dependencies

Use `depends_on` to control startup order. Each dependency names another
process and a condition that must be met before the dependent process starts.

```yaml
processes:
  db:
    command: "postgres -D ./data"
    readiness_probe:
      exec:
        command: "pg_isready"

  api:
    command: "cargo run"
    ready_log_line: "Listening on 0.0.0.0:8080"
    depends_on:
      db:
        condition: process_healthy

  web:
    command: "npm start"
    depends_on:
      api:
        condition: process_log_ready
```

| Condition | Description |
|---|---|
| `process_started` | The dependency has been started (default if omitted). |
| `process_completed` | The dependency has exited (any exit code). |
| `process_completed_successfully` | The dependency has exited with code 0. |
| `process_initialized` | Every current replica is running and its startup hooks have succeeded or skipped as already satisfied. |
| `process_healthy` | The dependency's readiness probe is passing. Requires `readiness_probe` to be configured on the dependency. |
| `process_log_ready` | The dependency's `ready_log_line` regex has matched. Requires `ready_log_line` to be configured on the dependency. |

Circular dependencies are detected at config load time and produce an error.

### Health probes

Both `readiness_probe` and `liveness_probe` share the same schema. The
readiness probe sets the process's "healthy" flag (used by
`process_healthy` dependency condition). The liveness probe restarts the
process if it fails.

Each probe supports one check type: `exec` (run a command) or `http_get`
(make an HTTP request).

```yaml
processes:
  api:
    command: "cargo run"
    readiness_probe:
      exec:
        command: "curl -sf http://localhost:8080/health"
      period_seconds: 10
      timeout_seconds: 1
      initial_delay_seconds: 5
      success_threshold: 1
      failure_threshold: 3

    liveness_probe:
      http_get:
        host: "127.0.0.1"
        port: 8080
        scheme: http
        path: /healthz
      period_seconds: 30
      failure_threshold: 5
```

**Probe timing fields:**

| Field | Type | Default | Description |
|---|---|---|---|
| `period_seconds` | integer | `10` | How often to run the check. |
| `timeout_seconds` | integer | `1` | Timeout for each check attempt. |
| `initial_delay_seconds` | integer | `0` | Delay before the first check after the process starts. |
| `success_threshold` | integer | `1` | Consecutive successes required to pass. |
| `failure_threshold` | integer | `3` | Consecutive failures required to fail. |

**Exec check:**

| Field | Type | Description |
|---|---|---|
| `exec.command` | string | Shell command to run. Exit code 0 means healthy. |

**HTTP check:**

| Field | Type | Default | Description |
|---|---|---|---|
| `http_get.host` | string | `127.0.0.1` | Host to connect to. |
| `http_get.port` | integer | *required* | Port number. |
| `http_get.scheme` | string | `http` | URL scheme (`http` or `https`). |
| `http_get.path` | string | `/` | Request path. |

### Shutdown configuration

Control how processes are stopped when `decompose down`, `stop`, or `kill`
is called.

```yaml
processes:
  worker:
    command: "python worker.py"
    shutdown:
      command: "python cleanup.py"   # Run before sending signal
      signal: 15                     # Signal number (15 = SIGTERM)
      timeout_seconds: 30            # Wait this long before SIGKILL
```

| Field | Type | Default | Description |
|---|---|---|---|
| `shutdown.command` | string | `null` | Optional command to run before sending the stop signal. |
| `shutdown.signal` | integer | `15` | Signal to send to the service process group (15 = SIGTERM, 2 = SIGINT, etc.). |
| `shutdown.timeout_seconds` | integer | `10` | Total graceful shutdown budget, including the shutdown command; remaining processes receive SIGKILL when it expires. |

### Shutdown and process ownership

`stop [SERVICE...]` waits for the selected services to finish cleanup and leaves
the daemon running. `down` stops all services, waits for cleanup, and exits the
daemon. Both suppress automatic restarts. Dependents stop before their
dependencies when both are selected; independent services stop concurrently.
`kill -s SIGNAL` delivers a raw signal to service process groups without running
shutdown hooks. Restart policies still apply to `kill`.

TERM and INT received by the daemon enter the same shutdown path as `down`.
The incoming signal does not change the configured service stop signal: TERM is
the default, and applications requiring INT can use `shutdown.signal: 2`.
A second TERM/INT during shutdown forces KILL, including any running shutdown
hooks, while still waiting for cleanup. Repeated `down` requests do not restart
grace periods. `down --timeout SECONDS` overrides every service's grace budget.

Shutdown runs the optional hook, signals the service group, and waits for all
live members, even if the original shell has already exited. At the deadline,
remaining members receive KILL, followed by a bounded cleanup wait. Hooks and
exec probes are also owned and reaped. Natural exits and automatic restarts
clean up descendants before declaring completion or starting a replacement.
Cleanup failures are reported as errors, rather than inferred successful from
a missing socket. After an unresolved cleanup failure, inspect the daemon log
and surviving processes before starting another environment.

An environment launched by `up --foreground` belongs to that client. If the client
disappears without requesting shutdown, the daemon stops after
`DECOMPOSE_ORPHAN_TIMEOUT` seconds (default 30); IPC polling does not extend its
lifetime. Use plain `up`, `up -d`, or `up --tui` for persistent environments. TUI `q`/Ctrl-C
detaches; `Q` stops the environment and waits for cleanup.

On Unix, ownership covers descendants that remain in the service process group.
Processes that deliberately create a new session or process group escape that
boundary and are unsupported. Killing the daemon with SIGKILL cannot run its
cleanup handlers; surviving descendants then require external cleanup. These
guarantees do not imply container-style containment.


### Environment variables

#### Precedence (lowest to highest)

Environment variables are merged in this order. Later sources override
earlier ones:

1. `.env` file in the config directory (auto-loaded unless `--disable-dotenv`)
2. Explicit env files via `-e` CLI flag
3. Global `environment` block in the YAML
4. Per-process `env_file` entries
5. Per-process `environment` block

#### Variable interpolation

String fields support `${VAR}` substitution after merging. Interpolation uses
root dotenv, then shell values, global environment, and process environment, in
increasing precedence. Reserved path anchors take precedence over declarations.
Per-process `env_file` values are loaded into children, not used for interpolation.

| Syntax | Description |
|---|---|
| `${VAR}` | Substitute the value of `VAR`. Empty string if unset. |
| `$VAR` | Same as `${VAR}`. |
| `${VAR:-default}` | Substitute `VAR` if set, otherwise use `default`. |
| `$$` | Literal `$` character (escape). |

Interpolation is applied to these fields: `command`, `description`,
`working_dir`, `env_file`, `ready_log_line`, `shutdown.command`, probe exec
commands and HTTP strings, and all environment variable values.

Disable interpolation globally by setting `disable_env_expansion: true` at
the top level.

#### Environment format

Both map and list formats are accepted anywhere environment variables are
defined:

```yaml
# Map format
environment:
  PORT: "3000"
  DEBUG: "true"

# List format
environment:
  - PORT=3000
  - DEBUG=true
```

## Migrating from Docker Compose

`decompose` is designed to feel familiar to Docker Compose users. If you already have a `docker-compose.yml`, most of it can be adapted with minimal changes.

### What maps directly

These fields work the same way (or very similarly) in both tools:

| Docker Compose field | decompose equivalent | Notes |
|---|---|---|
| `command` | `command` | Runs as a native shell command instead of inside a container |
| `environment` | `environment` | Map or list of `KEY=VALUE` entries |
| `env_file` | `env_file` | Additional `.env` files to load |
| `working_dir` | `working_dir` | Defaults to the config file directory |
| `depends_on` | `depends_on` | Supports conditions: `process_started`, `process_completed`, `process_completed_successfully`, `process_healthy`, `process_log_ready` |
| `healthcheck` | `readiness_probe` / `liveness_probe` | Similar concept, slightly different schema (see below) |
| `restart` | `restart_policy` | Supports `no`, `on_failure`, `always` |
| `deploy.replicas` | `replicas` | Directly on the process definition |
| `stop_grace_period` | `shutdown.timeout_seconds` | Time to wait before SIGKILL |
| `stop_signal` | `shutdown.signal` | Signal number (e.g., `15` for SIGTERM) |

### What doesn't apply

Since decompose runs native processes instead of containers, these Docker Compose fields have no equivalent and should be removed:

- **`image`** -- Use `command` to run the process directly (e.g., `node server.js`, `python app.py`).
- **`build`** -- No container image builds. If you need a build step, add it as a separate process with a dependency.
- **`ports`** -- No port mapping needed; processes bind to host ports directly.
- **`volumes`** -- No mount translation; processes access the host filesystem natively.
- **`networks`** -- No container networking; processes communicate over localhost.
- **`expose`**, **`links`**, **`extra_hosts`** -- Not applicable.
- **`container_name`**, **`hostname`**, **`domainname`** -- Not applicable.
- **`entrypoint`** -- Fold into `command`.
- **`cap_add`**, **`cap_drop`**, **`privileged`**, **`security_opt`** -- Not applicable.

### Config file naming

decompose auto-discovers config files in this order:

1. `decompose.yml`
2. `decompose.yaml`
3. `compose.yml` (same filename Docker Compose uses)
4. `compose.yaml`

When using automatic discovery, `decompose.override.yaml` in the current
directory is loaded on top of the discovered file if it exists. Explicit `-f`
flags disable this automatic override; include it with another `-f` if needed.

You can keep your file named `compose.yml` and decompose will find it, or rename to `decompose.yml` to avoid ambiguity.

### CLI command parity

**Works the same:**

| Command | Notes |
|---|---|
| `up [SERVICE...]` | Starts in the background and waits for readiness; `-d` skips the wait; `--foreground` streams logs |
| `down` | Stops the environment |
| `ps` | Shows process status |
| `logs [-f] [-n N] [SERVICE...]` | View/follow logs |
| `start [SERVICE...]` | Start stopped services |
| `stop [SERVICE...]` | Stop running services |
| `restart [SERVICE...]` | Restart services |

**Not implemented** (container-specific or not applicable):

`build`, `pull`, `push`, `create`, `run`, `exec`, `port`, `top`, `events`, `images`, `pause`, `unpause`, `kill`, `cp`, `wait`

### Health check conversion

Docker Compose:

```yaml
services:
  web:
    healthcheck:
      test: ["CMD", "curl", "-f", "http://localhost:8080/health"]
      interval: 10s
      timeout: 1s
      start_period: 5s
      retries: 3
```

decompose:

```yaml
processes:
  web:
    command: "node server.js"
    readiness_probe:
      exec:
        command: "curl -f http://localhost:8080/health"
      period_seconds: 10
      timeout_seconds: 1
      initial_delay_seconds: 5
      failure_threshold: 3
```

decompose also supports `http_get` probes as an alternative to `exec`:

```yaml
    readiness_probe:
      http_get:
        host: "127.0.0.1"
        port: 8080
        path: /health
        scheme: http
```

### Quick conversion checklist

1. **Rename or copy** your `docker-compose.yml` to `compose.yml` (or `decompose.yml`).
2. **Remove the top-level `services:` key** and replace it with `processes:` (or keep `services:` -- decompose uses `processes:`).
3. **Replace `image:` with `command:`** -- specify the shell command that starts each service (e.g., `python manage.py runserver`, `npm start`).
4. **Remove `build:`**, `ports:`, `volumes:`, `networks:`, and any other container-specific fields.
5. **Keep `environment:`, `env_file:`, `working_dir:`, and `depends_on:`** -- these work as-is.
6. **Convert `healthcheck:` to `readiness_probe:`** using the schema shown above.
7. **Convert `restart:` to `restart_policy:`** -- values `no`, `on-failure`/`on_failure`, and `always` are supported.
8. **Convert `deploy.replicas:` to `replicas:`** at the process level.
9. **Test** with `decompose config` to validate your converted file, then `decompose up`.

### Before and after example

Docker Compose:

```yaml
services:
  api:
    build: .
    ports:
      - "3000:3000"
    environment:
      DATABASE_URL: postgres://localhost/mydb
    depends_on:
      db:
        condition: service_healthy
  db:
    image: postgres:16
    volumes:
      - pgdata:/var/lib/postgresql/data
    healthcheck:
      test: ["CMD", "pg_isready"]
      interval: 5s

volumes:
  pgdata:
```

decompose:

```yaml
processes:
  api:
    command: "npm start"
    environment:
      DATABASE_URL: postgres://localhost/mydb
    depends_on:
      db:
        condition: process_healthy
  db:
    command: "postgres -D /usr/local/var/postgresql@16"
    readiness_probe:
      exec:
        command: "pg_isready"
      period_seconds: 5
```

### Startup initialization

Attach ordered `pre_start` and `post_start` hooks to each replica to prepare data
before spawn and create resources after its administrative endpoint is available.
Hooks support `creates` artifact guards, `unless` resource checks, independent
`wait_for` probes, deadlines, and environment/directory overrides. An `unless`
check returns 0 to skip, 1 to perform the work, and another code to fail; guarded
work is verified afterward. Guards are reevaluated on every restart without a
persistent success cache.

Depend on `process_initialized` to wait for every running replica's hooks.
`up` (or explicitly `up -d --wait`) includes initialization, and `ps`, the TUI,
and service logs expose hook progress and failures. Pre-start failure prevents spawn; post-start failure
leaves a running service available for inspection under `wait_all`. Hook failures
do not invoke restart policy. `run`/`exec` do not execute lifecycle hooks.

See the [configuration guide](docs/src/startup-hooks.md) and the
[self-contained example](examples/startup-hooks.yml). Hooks execute natively;
shared resources still require idempotent operations or application-side locking.
