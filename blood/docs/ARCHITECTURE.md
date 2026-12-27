# Architecture

One program: a front end for each terminal, and a hub in the background that owns the
conversations. The logic is pure and is told what happens; the system does what it is given as values.

```
 app      what is asked of the program, the one loop: Event → hub or front end → Do → system
  ├ ui       keys → what is asked; what is told → bytes for a terminal or a pipe      pure
  ├ hub      sessions, tools, commands, the protocol between hub and front ends       pure
  │  └ llm   the conversation, the agent loop, each provider's API                    pure
  ├ os       the contract: `Do`, `Event`, `Files`, `Machine`, and their state machines  pure
  ├ windows  the same for Windows
  └ unix     the same for Linux and macOS (compiled; not yet run on either)
```

## Systems

- **`app/main.blood` alone knows that there are systems.** Blood lets only `main` provide layers; it
  picks them with one `if std.os.target() is .Windows`, which the compiler settles. Everything
  else is the same text everywhere.
- **`os` is what they have in common**: services, events, `Machine` (what a system says of itself:
  its name, shell, folders, environment, as values), and the state machines every implementation
  has to follow, with their models. It has no capabilities and no FFI, so no call can slip in.
- **A system's package has all of it and nothing else**: FFI is allowed there only, by name;
  `@target` marks its foreign calls. Neither `llm`, `hub` nor `ui` may name a system, assume `/` or
  a drive letter, or look for a shell or a home: they are told, and take paths apart with
  `harness.os.path`.
- **A part is written per system only if Blood's `std` has none that is as good**, in size and in
  speed. The clock is `std`'s. Files, arguments and the environment are ours on Windows: `std`'s
  are 95 KB of the program there, ours a few; `Files.Std` puts the same service on `std`.

## Layers and effects

- **Pure means the compiler says so.** `llm`, `hub` and `ui` get no capabilities in their
  `package.blood`, and their functions say in `needs` what little they use. They take events and
  the time as arguments, and return what is to be done as values (`Do`).
- **The system is one function**: `turn(todo, until) -> events` (`os/do.blood`, `os/event.blood`). It
  does what there is to do, waits, and tells all that came. Both are values, so a log, a
  recording or a test stands in its place as another function, and nothing in between has to name
  an implementation or hold its state. `System` is a `linear` struct that only `main` opens and closes.
- **What answers at once is a service**: `Files`, and Blood's own `Clock`. Code says in `needs` that it
  uses them, `main` picks the layers, tests put `Files.Std` on a file system in memory.
- **A hub is always on the other side**, also where it is inside the program: what one side does
  (`Send`, `Heard`, `Close`) is what the other is told (`Said`, `Sent`, `Gone`). `Server.near` turns one
  into the other, and no front end can tell the difference.
- **One loop, one place to wait.** `turn` waits on the queue the system has for that (Windows: a
  completion port, to which HTTP, pipes and jobs report by themselves). No file stays open, either.
  The loop owns all state: no locks, no channels, no thread per source. Idle, nothing wakes. Blood's
  own channels, mutexes and flags would bring its task scheduler along: 100 KB.

## Size

`push` and `clone` of Blood's `std` are put into every caller, also when it builds for size (blood#8924).
Outside of loops that have to be fast they are called through `harness.once`: 35 KB less.

## What is open and what is closed

| To add | Write |
|---|---|
| a vendor with a known API | a row in `llm/vendors.blood` |
| an API | a variant of `Api`: the compiler then names every place that has to know it |
| a tool | its input as a struct (schema and reader are derived), and its row and arm in `hub` |
| a `/` command | a row in the table of commands, and its arm |
| a system | a package with its `System`, its `Files` and its `Machine`, and its branch in `main` |
| something else that is asked of a system | a variant of `Do`: the compiler then names every system that lacks it |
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

Readers and writers of JSON (what providers say, what is kept of a session) and of the protocol, tool schemas, and the tables of models, keys and
commands. Nothing of the kind is parsed or looked up in a generic form at run time.
