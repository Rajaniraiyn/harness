# The harness in Blood

An experiment: the core of the harness, written again in [Blood](https://github.com/anomalyco/blood)
0.0.19 to see how small it gets and how much can be checked. The Rust one is the real one.

```sh
mise trust && mise install   # Blood, and the Clang it links with (1.8 GB, only here)
mise run build-min           # build/harness-min; `build` is the faster one
mise run test                # models, simulations, properties
mise run check               # types, ownership, capabilities, lints
mise run uninstall           # all of it gone again
```

`ANTHROPIC_API_KEY` or `OPENAI_API_KEY`, and optionally `*_BASE_URL` and `HARNESS_MODEL`; then
`build/harness-min`, or `build/harness-min "a question" | cat`.

## How it is made

| | |
|---|---|
| `llm`, `sse`, `price` | Anthropic's Messages and OpenAI's Responses API, one conversation for both |
| `agent` | the loop, a state machine |
| `session`, `keys`, `edit`, `text` | what is typed and what is shown |
| `net`, `shell`, `main` | the only ones that touch the system |

- **Effects.** A function without `needs` cannot do I/O; the compiler sees to it. So everything but
  the last row is a pure function of events, and tests can run those in any order.
- **Capabilities.** `package.blood` lists what the program may use. Network is not on it: requests
  go through the system's libcurl alone.
- **Refinement types and contracts.** `type Retry = u64 where self <= 4`. Constants are checked by
  the compiler, everything else when it runs: these are not proofs.
- **A model** (`agent_tests`) of the agent, in every state it can reach and with every event there:
  calls are answered before anything else is sent, text is not shown twice, every turn ends. Then
  the real `Agent`, fed response bodies of both APIs, has to match the model on every edge.
  The bounds: 3 messages, 2 rounds of 2 calls each. Four bugs put into the model must be found.
- **A simulation** (`session_tests`) from a seed: broken connections, commands in any order, a user
  who types into all of it. `blood test -k "whatever happens" --seeds 1000`

## What it does not have

The hub and its shared sessions, the file finder, pickers, compaction, keeping the cache warm,
other vendors, Windows and macOS. Blood is young and says so; its own TLS is unaudited, hence curl.
If the program traps (a failed check), the terminal may be left in raw mode: `reset`.
