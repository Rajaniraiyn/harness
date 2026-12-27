# harness

A small coding agent for the terminal, written more than once: the same program in several languages.
All talk to Anthropic, OpenAI and others that speak their APIs, and share one hub in the background between
your terminals.

| | Windows binary | |
|---|---|---|
| [`blood/`](blood) | 455 KB | worked on now; not yet run on Linux or macOS |
| [`rust/`](rust) | 650 KB | complete; [its README](rust/README.md) tells how to use it |

Each folder stands by itself, with its own tools and tasks. With [mise](https://mise.jdx.dev):

```sh
cd blood                       # or rust
mise install
export ANTHROPIC_API_KEY=…     # or OPENAI_API_KEY and others
mise run dev                   # build and run
mise run build                 # the small release binary
```

It runs shell commands without asking and without a sandbox.

Design: [`blood/docs/ARCHITECTURE.md`](blood/docs/ARCHITECTURE.md),
[`rust/docs/ARCHITECTURE.md`](rust/docs/ARCHITECTURE.md).
