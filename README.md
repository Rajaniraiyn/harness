# harness

A small coding agent for the terminal, and the pieces to build others from:
a pure agent core, one lossless message format over the Anthropic Messages
and OpenAI Responses APIs, and thin shells over each OS. It is built on each OS's own machinery — the terminal or
console directly, the OS scheduler for async work, the OS HTTP stack and TLS
for networking — and built so every piece of logic can be simulated
deterministically, fuzzed, and, where it pays, proved.

The REPL is an inline chat: the transcript goes into the terminal's own
scrollback, the prompt stays as a small footer region below it, with `@`
mentions of the work tree's files and `/` commands.

```sh
mise install                  # the toolchain; the rest is installed when a task first needs it
export ANTHROPIC_API_KEY=…    # and/or OPENAI_API_KEY and others, see below
mise run dev                  # build and run (dev profile)
mise run build                # release binary, fast and small: target/dist/harness
mise run build-min            # the smallest: target/dist/min/harness
harness fix the failing test  # words are the first message
git diff | harness            # not on a terminal: plain lines in, replies out
```

There are no flags to learn; the environment says the rest (`harness --help`):

| Variable | |
|---|---|
| `ANTHROPIC_API_KEY`, or `ANTHROPIC_AUTH_TOKEN` | Claude models |
| `OPENAI_API_KEY` | OpenAI models, through the Responses API |
| `DEEPSEEK_API_KEY`, `MINIMAX_API_KEY`, `MOONSHOT_API_KEY`, `OPENROUTER_API_KEY`, `XAI_API_KEY`, `ZAI_API_KEY` | the models of these; any number of keys can be set |
| `ANTHROPIC_BASE_URL`, `OPENAI_BASE_URL` | another server speaking the same protocol; it may need no key |
| `HARNESS_MODEL` | the model to start with, `id` or `provider/id`; `/model` lists and switches, mid-conversation too |
| `HARNESS_COMPACT` | from how many tokens on an idle conversation is summed up by itself (100000; `0`: never, and it is not kept in the cache either) |

In the conversation, `/help` lists the commands: `/model`, `/effort` (how hard
the model thinks) and `/resume` show what there is to pick from in place of
the input line, or take the answer at once (`/model opus`, `/effort high`,
`/resume 2`); `/compact` sums the conversation up and goes on with that, with
care for what you name (`/compact the API design`); `/rewind` goes back to
before one of your messages, to say it in other words (files stay as they
are); `/fork` goes on in a new session and leaves this one as it is; `/usage`
counts the tokens and dollars; `/clear`, `/exit`.

Another model has to read the whole conversation again, and so may another
effort. Before that is paid for, you are asked, and can compact first. For the
same reason a conversation left alone is kept in the provider's cache for half
an hour (at Anthropic that takes a request without a reply every 4.5 minutes,
at a fraction of what reading it anew costs), and a long one is
compacted before the cache forgets it. `/usage` counts all of that. In the
middle of the work a conversation is compacted once it takes a quarter of what
the model can read (or 100,000 tokens, if that is more), and the work goes on.
So it does after a lost connection, a reply that got too long, or a server
that is busy for a minute.

What you send while the model works waits above the input line and reaches it
with its next step. Up takes it back to edit; Esc stops the reply and sends it
now.

Commands work through a pipe too:

```sh
printf '/effort high\nfind the bug in src/shell.rs' | harness
```

To look around without a key, `mise run play` starts it against scripted
replies on this machine: ask it to "summarize this repo", or "what is the
meaning of life".

Keys need not be in a file or in your shell: [fnox](https://fnox.jdx.dev) comes
with the other tools and keeps them in the keychain of your OS (macOS Keychain,
Windows Credential Manager, the Secret Service on Linux). `fnox.toml` has their
names.

```sh
fnox set ANTHROPIC_API_KEY      # asks for it
fnox exec -- mise run dev       # with all that are set; this costs money
```

The nearest `AGENTS.md` (or `CLAUDE.md`) up to the repository's top is pointed
out to the model, which reads it itself.

The agent runs shell commands without asking and without a sandbox. A command
that outlasts its timeout (2 minutes, or what the model says) goes on in the
background until it ends or the session does. Output too long for the model is
kept whole for a week, readable by you alone: in `~/.local/state/harness/output`
on Linux, in `harness/output` in your temporary directory on macOS, in
`%LOCALAPPDATA%\harness\output` on Windows.

### Many terminals, one core

The first terminal starts the program once more in the background, as the hub;
every terminal of yours is a front end of it, over a private socket. The
conversations, connections and tools are the hub's, each in the directory and
with the environment of the terminal it was opened from. So another terminal
costs little, and

* `/resume` lists the other sessions, those of this directory first. Several
  terminals can be on the same one: each shows all of it and can speak.
* Leaving while a reply is under way asks whether it goes on in the background
  or stops (`/exit background`, `/exit stop`).
* The hub is `agent-hub` in lists of processes, so that `pkill harness` does not
  end it by accident.
* The hub leaves 10 seconds after the last terminal, once nothing runs.

### Sessions are kept

Every conversation is written down as it goes, a line of JSON for each message,
in a file that only grows: `~/.local/state/harness/sessions` on Linux,
`~/Library/Application Support/harness/sessions` on macOS,
`%LOCALAPPDATA%\harness\sessions` on Windows, readable by you alone. `/resume`
lists the saved ones after those that run, and goes on where they stopped, also
after a crash; what you went back from with `/rewind` is still in the file. A
long conversation comes back from its last summary, and the model is told where
to search for the rest. Nothing is ever deleted: remove what you do not want
kept. What commands printed is in there too, and so are secrets they printed.
A question through a pipe is not kept.

The model can hand a task to another agent: one with a fresh eye, or a copy of
itself that knows the conversation (cheap, as the provider has that in its
cache). It sees only the report. Up to eight work side by side, in the same
directory; the model is told to never have two change the same files, but
nothing enforces that.

Through a pipe, and on Windows before 11, the same hub runs inside the process
and shares nothing.

## Layout

| Crate | Kind | What |
|---|---|---|
| `text` | pure | graphemes, display width |
| `ansi` | pure | terminal control sequences as values, joined at compile time |
| `vt` | pure | terminal input decoding (bytes, console records → keys, paste, focus, replies) |
| `edit` | pure | editor model: buffer with atomic tokens, undo, kill ring, history, menu, keymap |
| `paint` | pure | inline painter: prompt region frames, transcript into scrollback |
| `screen` | pure | VT screen model (test oracle, the simulator's terminal) |
| `find` | pure | `.git/index` candidates, fuzzy ranking |
| `json` | pure | JSON codecs and tool schemas derived at compile time, borrowing from the input |
| `sse` | pure | server-sent events from bytes cut anywhere |
| `llm` | pure | the message format, and each provider's protocol to and from it |
| `agent` | pure | the loop: conversation, retries, tools; a driver over any runtime |
| `os` | pure | capability traits: `Terminal`, `Fs`, `Env`, `Conn`, `Listener` |
| `proto` | pure | what front ends and the hub say to each other, over any byte stream |
| `hub` | async glue | the shared core: sessions, models, tools, commands, `@` search, history, for any number of front ends |
| `app` | async glue | the terminal front end: the prompt, keys, how things look |
| `rt` | OS shell | async runtime on Windows Thread Pool / GCD / epoll, plus a deterministic `sim` backend |
| `qos` | OS shell | per-thread scheduling intent |
| `net` | OS shell | HTTP and WebSocket on WinHTTP / NSURLSession / libcurl, pluggable transport |
| `term` | OS shell | termios / Windows console |
| `ipc` | OS shell | the hub's private socket on each OS, and starting the hub |
| `sim` | test | deterministic world, fault injection, `dst` seed runner |
| `src/` | binary | environment → `Config`, the shell tool, wiring |

Design: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) · contracts:
[docs/CRATES.md](docs/CRATES.md) · verification conventions:
[docs/VERIFICATION.md](docs/VERIFICATION.md) · behaviour of the previous
implementation: [docs/reference/](docs/reference/).

## Verification layers

| Task | Layer |
|---|---|
| `mise run test` | L0 unit/golden + L1 property tests (bolero, random inputs) |
| `mise run e2e` | the real binary against local servers for both APIs ([emulate](https://emulate.dev); offline, no keys); `HARNESS_BIN=<path>` tests another build of it |
| `mise run fuzz <crate> <harness> [secs]` | L2 coverage-guided fuzzing of the same harnesses |
| `mise run dst [--seeds N \| --seed S \| --check-determinism]` | L3 deterministic simulation of the whole app |
| `mise run prove` | L4 proofs (Verus, Kani) of what changed since they last held; `prove:vt` for one crate, `mise run --force prove` for all |
| `mise run miri` | L5 undefined-behaviour check |
| `mise run loom` | L6 concurrency models of the runtime and the body exchange |
| `mise run verify` | the everyday gate: lint, L0/L1 and the proofs, e2e, a short DST sweep |
| `mise run check-targets` | clippy for Linux, macOS and Windows from any host, tests included, with the flags of the release builds too, and the pure crates for no OS at all |
| `mise run models` | the table of models (windows, efforts, prices) anew from [models.dev](https://models.dev); review the diff |

## Building alongside agents

Tasks take turns, machine-wide, through mise's task locks: two cargo commands
at a time (release builds, Miri and fuzzing run alone), one set of proofs. A
task that waits says for whom. Each ends after 30 minutes (proofs 15), and no
prover may take more than 6 GB. A bare `cargo` command waits for nobody, so
prefer the task.

Tasks for every OS are in `mise.toml`, those that need Linux or macOS (Kani,
fuzzing) in `mise.unix.toml`, the recorded profile in `mise.linux.toml`;
elsewhere they do not exist. None has been run on macOS or Windows yet.
