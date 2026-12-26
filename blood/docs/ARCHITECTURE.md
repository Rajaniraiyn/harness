# Architecture

One program: a front end for each terminal, and a hub in the background that owns the
conversations. The logic is pure and is told what happens; the system is behind services.

```
 app    main, and the one loop: Event → hub or front end → Do → services
  ├ ui   keys → what is asked; what is told → bytes for a terminal or a pipe      pure
  ├ hub  sessions, tools, commands, the protocol between hub and front ends       pure
  │  └ llm   the conversation, the agent loop, each provider's API                pure
  └ os   Events · Http · Programs · Link · Console, a layer for each system
```

## Layers and effects

- **Pure means the compiler says so.** `llm`, `hub` and `ui` get no capabilities in their
  `package.blood`, and their functions say in `needs` what little they use. They take events and
  the time as arguments, and return what is to be done as values (`Do`).
- **A seam is a service** (`os/services.blood`). The loop `needs { Events, Http, Programs, Link, Console }`
  and never names an implementation. `main` alone picks the layers. Files and the clock are
  Blood's own services, `std.sys.Fs` and `std.sys.Clock`, whose layers in memory are for tests.
- **A layer can wrap another**: a log, a recording or a limit is `layer Http.Log: Http needs { Http }`,
  and nothing else changes.
- **One loop, one place to wait.** `Events.next` is the only call that waits, on the queue the
  system has for that (Windows: a completion port, to which HTTP, pipes and jobs report by
  themselves). The loop owns all state: no locks, no channels, no thread per source. Idle, nothing
  wakes. Blood's own channels, mutexes and flags would bring its task scheduler along: 100 KB.

## What is open and what is closed

| To add | Write |
|---|---|
| a vendor with a known API | a row in the table of providers |
| an API | a variant of `Api`: the compiler then names every place that has to know it |
| a tool | its input as a struct (schema and reader are derived), and its row and arm in `hub` |
| a `/` command | a row in the table of commands, and its arm |
| another system or HTTP stack | a layer of the service |
| another front end | a program that speaks `harness.proto`, or one that has the hub inside |

Sets we own are enums, so that a missing case does not compile. Only what others may
supply is a service. There is no registry and no dynamic plugin at run time.

## What catches mistakes

1. Types: enums with data in place of flags, `where` limits, `linear` handles.
2. Models (`verify`): every reachable state of the agent, the hub, a request's life and the
   handover between hubs; the real code has to match the model.
3. Properties: readers with any bytes in any pieces, the painter against a terminal.
4. A few tests with real processes, sockets and consoles.

## Built by the compiler

Readers and writers of JSON and of the protocol, tool schemas, and the tables of models, keys and
commands. Nothing of the kind is parsed or looked up in a generic form at run time.
