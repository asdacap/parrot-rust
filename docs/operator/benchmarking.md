# Benchmarking with headless runs

Run Parrot as a one-shot agent for coding-agent benchmarks such as
[DeepSWE](https://deepswe.datacurve.ai/run), which drives a CLI agent inside a
sandboxed task environment through [Pier](https://github.com/datacurve-ai/pier).
A benchmark run gives Parrot one task prompt, lets it work to completion, and
records what it did.

## Webless build

Benchmarks need a self-contained binary. Build one without the embedded web UI
so the build needs no retained frontend output:

```sh
cargo build -p parrot-cli --no-default-features --locked
```

This produces a chat-and-serve-only `parrot` binary. The `web` cargo feature
embeds `web/dist` and is on by default. A build without it refuses `parrot web`
with a clear error and otherwise behaves the same.

For a fully static release binary suitable for sandbox installs, build the same
feature set for a musl target (the target must be installed, and cross
compilation needs a matching musl C compiler for the bundled PTY helper):

```sh
cargo build -p parrot-cli --no-default-features --locked \
    --target x86_64-unknown-linux-musl --release
```

Package the resulting `parrot` binary at the root of a gzip tarball named
`parrot-x86_64-unknown-linux-musl.tar.gz` for the Pier install step below.

## One-shot chat

`parrot chat --basic --new-session` with a task prompt or piped stdin runs
exactly one agent turn and exits. The exit code is 0 when the turn completed
and 1 when it failed:

```sh
parrot chat --basic --new-session --model openai/gpt-5.5 "Fix the failing test"
```

Add `--jsonl <file>` to write a machine-readable event log of everything the
session emitted. The file is append-only, one JSON object per line, flushed as
each event arrives. Only the one-shot path writes the log.

Each line has this shape:

```json
{"id": "...", "agent_session_id": "...", "payload": {"type": "tool_started", "tool_call_id": "...", "tool_name": "..."}}
```

The `payload.type` key is the snake_case oneof field name from
`proto/parrot.proto` (`Event.payload`), for example `turn_started`,
`text_chunk`, `reasoning_chunk`, `tool_call_chunk`, `tool_started`,
`tool_finished`, `turn_ended`, `turn_failed`, `request_usage_recorded`, and
`session_usage_snapshot`. All remaining field names are the proto field names.
Payload values follow these rules:

- Optional fields are omitted when unset.
- Proto enums serialize as their integer value, except a compaction's
  `trigger` and a request's `purpose`, which serialize as their names.
- Repeated and nested message fields (for example `yielded_process` and
  `artifacts`) are omitted. Repeated scalar fields such as `tool_call_ids`
  remain arrays.
- Events appear in stream order. `RequestUsageRecorded` carries per-provider-
  request token counts, costs, and tool call ids, which trajectory consumers
  use for context and cost metrics. Its `purpose` is `turn` for a turn's
  request and `compaction` for each request a compaction makes, which has no
  tool call ids and leaves the context size at zero.

## Steerable JSONL input

Add `--jsonl-input` to feed the session one JSON command per stdin line instead
of one whole prompt. Each line holds a `text` string and an optional
`non_interrupting` boolean:

```json
{"text": "Fix the failing test"}
```

The run is a sequence of turns. The first line starts the first turn. A line
that arrives while a turn is running is delivered as a steer and joins that
turn. A completed turn leaves the session idle, and a line that arrives while
the session is idle is queued to start the next turn, because there is no
running turn left to steer into.

Set `non_interrupting` to `true` to add guidance without releasing an active
`wait` or the incoming-input wait inside `exec_command`:

```json
{"text": "Also check the documentation", "non_interrupting": true}
```

The marked message still joins the running turn at the next normal input-promotion
point. It also does not release a later wait while the message remains pending.
It is not queued for a separate turn. While idle, the marked message starts a
turn as usual. Omission or `false` preserves ordinary steer behavior. Process
completion, timeouts, cancellation, and other wake causes remain unchanged.

Blank lines are ignored. A line without a `text` string or with a non-boolean
`non_interrupting` value ends the run with exit code 1. The run continues to stdin
EOF and ends when the running turn settles. The exit code is 0 when every turn completed
and 1 otherwise. Use `--jsonl-input` with `--basic` or a non-terminal output.

Use `--jsonl <file>` with `--jsonl-input` to log the events of every turn to
one file. Without `--jsonl`, `--jsonl-input` still steers but writes no event
log.

```sh
printf '%s\n' '{"text": "Fix the failing test"}' '{"text": "Also add a changelog entry"}' \
    | parrot chat --basic --new-session --jsonl /logs/agent/parrot.jsonl --jsonl-input
```

## Running DeepSWE with the Pier wrapper

The `pier/` directory in this repository holds a small Python package with a
Pier agent for Parrot. Install Pier, clone the benchmark tasks, and point Pier
at the wrapper:

```sh
uv tool install git+https://github.com/datacurve-ai/pier
git clone https://github.com/datacurve-ai/deep-swe
pip install -e ./pier

export OPENAI_API_KEY=...
pier run -p deep-swe/tasks --agent-import-path parrot_agent:ParrotAgent \
    --model openai/gpt-5.5 --env docker
```

The wrapper installs Parrot from a release tarball URL. The default is
`https://github.com/asdacap/parrot-rust/releases/latest/download/parrot-x86_64-unknown-linux-musl.tar.gz`,
which you can override with the `binary_url` and `binary_sha256` agent kwargs.
The wrapper then runs
`parrot chat --basic --new-session --jsonl /logs/agent/parrot.jsonl` inside the
task directory, and converts the JSONL event log into Pier's trajectory format
for scoring and the trajectory viewer. It passes provider API keys through the
agent `env` block and derives the network allowlist from the model's provider
endpoint. A `provider_config` agent kwarg (the same provider shape as Parrot's
YAML config) can point the model at a gateway or custom endpoint.

Start with a single task while wiring everything up:

```sh
pier run -p deep-swe/tasks/<task-id> --agent-import-path parrot_agent:ParrotAgent \
    --model openai/gpt-5.5 --env docker
```

### Credentials and model selection

Provider API keys flow from the Pier job environment into the sandbox through
the agent `env` block or `--env-file`. The model's provider id selects the key,
so `openai/...` takes `OPENAI_API_KEY`. A `provider_config` agent kwarg can add
a gateway with its own `api_key_env`. OAuth-backed providers such as `chatgpt`
have no environment key, so prefer API-key providers for benchmark runs.

Pass the model as a fully qualified `provider/model` string. Parrot resolves
it against the configured providers plus the models.dev catalog, which it
fetches eagerly at startup. The wrapper allowlists `models.dev` for that fetch.
The config's `model_aliases` are user-session state and are not reachable in a
fresh sandbox.

### Iterating with a local build

Pier bakes the agent install into a per-trial docker image keyed by the
install spec fingerprint, so repeat runs with an unchanged install spec reuse
the image. To benchmark an uncommitted local build, serve the tarball from the
host and point `binary_url` at it:

```sh
cargo build -p parrot-cli --no-default-features --locked
tar -czf /tmp/parrot.tar.gz -C target/debug parrot
python3 -m http.server 8765 --bind 0.0.0.0 --directory /tmp &

pier run -p deep-swe/tasks/<task-id> --agent-import-path parrot_agent:ParrotAgent \
    --model openai/gpt-5.5 --env docker \
    --ak binary_url=http://<host-ip-on-docker-bridge>:8765/parrot.tar.gz
```

Use the host IP on the docker bridge (often `172.17.0.1`) or an address the
container can reach. The wrapper adds the `binary_url` host to the network
allowlist. A local URL only works with `--env docker`. For `--env modal`, push
the tarball to a URL the sandbox can reach.

### Running Terminal-Bench

[Terminal-Bench](https://www.tbench.ai/run) currently recommends version 4.1.0.
The separate job configuration in `pier/terminal-bench.yaml` uses the existing
Parrot wrapper, Modal sandboxes, and five attempts per task. It does not change
DeepSWE or FrontierSWE runs. Some tasks require GPUs, so use a GPU-capable
sandbox account for the full suite.

Pier reads local tasks but does not download Harbor registry datasets. Install
both runners, then download the pinned dataset with Harbor. Run these commands
from the repository root:

```sh
uv tool install 'harbor==0.25.0'
uv tool install 'datacurve-pier==0.3.1' --with-editable ./pier
harbor download 'terminal-bench/terminal-bench@4.1.0' \
    -o pier/datasets/terminal-bench-4.1.0
```

Authenticate Modal, then export the API key for your selected model and start
the job:

```sh
uv tool run --from 'datacurve-pier==0.3.1' modal setup
export OPENCODE_GO_API_KEY=...
pier run --config pier/terminal-bench.yaml
```

The configuration uses `opencode-go/glm-5.3-flash/high`, matching the previous
DeepSWE run. To use another model, edit `agents[].model_name` and its
`kwargs.provider_config` in the YAML, then export the matching API key. Use a
fully qualified `provider/model`. Pier does not apply `--model` alone to agents loaded
from a configuration file. The wrapper uses the latest published Parrot musl
binary unless you pass `--ak binary_url=<url>`.

For an initial single-task, single-attempt run:

```sh
pier run --config pier/terminal-bench.yaml \
    --path pier/datasets/terminal-bench-4.1.0/terminal-bench \
    --n-tasks 1 --n-attempts 1
```

The configuration allows four concurrent trials and preserves the tasks'
resource requirements. Dataset downloads under `pier/datasets/` are ignored by
Git. Results use Pier's default `jobs/` directory and can be inspected with
`pier view`. This runs Terminal-Bench through Pier, not the official Harbor
agent runner. Check the benchmark's submission requirements before comparing
or submitting results.

### Running FrontierSWE v2

[FrontierSWE v2](https://github.com/Proximal-Labs/frontier-swe-v2) ships
Harbor-format tasks, so the same Pier command shape applies. Pier currently
rejects the `network_mode = "allowlist"` value these tasks declare at parse
time, so clone the tasks and patch the agent-phase policy to `public` first:

```sh
git clone https://github.com/Proximal-Labs/frontier-swe-v2
sed -i 's/network_mode = "allowlist"/network_mode = "public"/' \
    frontier-swe-v2/tasks/*/task.toml

pier run -p frontier-swe-v2/tasks --agent-import-path parrot_agent:ParrotAgent \
    --model <provider>/<model> --env docker
```

With `public`, the agent has unrestricted internet and the wrapper's
allowlist is inert. The tasks' `no-network` declarations are verifier-side
only. Parrot never runs there. Expect heavy resource requirements per task
(up to 16 CPUs, 131 GB RAM, 512 GB storage, and GPUs on some tasks), and a
72000-second agent timeout from each `task.toml`. Parrot's per-turn provider
request cap comes from the selected profile's `max_turns`. All bundled
profiles default to 1000000 requests. Explicit user-configured profile limits
override that default. Running the benchmark's intended harness, `px-eval`,
would need the wrapper repackaged as a Harbor agent directory instead of a
Pier import path.

The benchmark maintainers handle leaderboard submissions. Contact them through
the DeepSWE run page for details.
