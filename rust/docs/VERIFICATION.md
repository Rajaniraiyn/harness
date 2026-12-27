# Verification conventions

How a property is written once and run at every layer (see
[ARCHITECTURE.md §2](ARCHITECTURE.md#2-verification-layers)).

## 1. Shape

Where a test lives says what it may see:

* examples sit beside the module they are about (`mod tests`);
* properties are in the crate's `src/verify.rs`: the `prop_*` functions, then
  `mod tests` (L1, L2), then `mod proofs` (L4);
* `tests/` holds what needs only a crate's public API, or the built binary.

`verify.rs` looks like this:

```rust
// src/lib.rs
#[cfg(any(test, kani))]
mod verify;
```

```rust
// src/verify.rs
//! Properties of the decoder. Each `prop_*` is the single source of truth;
//! the harnesses below only choose inputs.

use crate::Decoder;

/// Any bytes, any split: no panic, progress, ≤ 1 key per byte, and the keys
/// equal those of the same bytes fed in one piece.
pub(crate) fn prop_split_invariant(bytes: &[u8], cuts: &[u8]) { /* asserts */ }

// L1 (cargo test: random inputs) and L2 (cargo bolero … --engine libfuzzer).
#[cfg(test)]
mod tests {
    #[test]
    fn split_invariant() {
        bolero::check!()
            .with_type::<(Vec<u8>, Vec<u8>)>()
            .for_each(|(bytes, cuts)| super::prop_split_invariant(bytes, cuts));
    }
}

// L4 (cargo kani): every input up to the bound.
#[cfg(kani)]
mod proofs {
    #[kani::proof]
    #[kani::unwind(9)]
    fn split_invariant_bounded() {
        let bytes: [u8; 5] = kani::any();
        let cut: u8 = kani::any();
        super::prop_split_invariant(&bytes, &[cut]);
    }
}
```

Rules:

* `prop_*` functions assert with messages; they never return `bool`.
* L1 harnesses use `bolero::check!()`; the full path of the `#[test]`
  (`verify::tests::split_invariant`) is the name for `mise run fuzz <crate>
  <harness>`.
* Verus or Kani: pure arithmetic and state counts go to Verus, which checks each
  function against its contract, for all values, in under a second
  (`rt/src/queue/crew.rs`: `verus_spec` attributes other builds do not see;
  `rt/proofs/crew.rs` includes the real module). Parsers over bytes stay with
  Kani, which needs no contracts, only a bound.
* `mise run prove` skips what already holds (each task's `sources` and `depends`
  in `mise.unix.toml` say what counts as a change), so keep proofs in the crate
  whose code they are about.
* What makes a Kani proof slow is the size of its formula, and what makes that
  large is code it need not have looked at:
  * `assume` does not prune: a branch it rules out is still explored. Stub
    what cannot be reached with a function that panics
    (`vt::verify::proofs::never`): that prunes it and proves it unreached.
  * A loop inside a loop is unrolled for each round. Prove the inner function
    alone and stub it (`json`: `hex4`, `plain`).
  * Invent bytes when they are asked for rather than slicing an array at an
    unknown length; draw small numbers from a `u8`.
  * Split by the first bytes, one proof each: less memory, side by side.
  After reshaping a proof, break the code once and see it fail.
* L4 harnesses are explicit `#[kani::proof]` functions with fixed-size inputs
  and an `unwind` bound; keep each under a minute. Unicode tables are out of
  scope for Kani (use ASCII domains or stub the table lookups).
* Prefer an *inductive* proof where the state is a few numbers: assume any
  valid state, apply one operation, assert it is valid again
  (`rt::queue::crew`). It holds for runs of any length, with no unwind bound.
* Where a well-tested crate does the same job, keep it as a dev-dependency
  and compare against it (`net::http` against `http`).
* Exhaustive small-domain tests (every 1–2 byte input, every cursor × op) are
  plain `#[test]`s in `verify.rs` too; under Miri they sample (`cfg!(miri)`).
* A state machine with few choices is checked in all of them, not a sample:
  `agent::verify::every` runs a property once for each way its questions can
  be answered (86,400 conversations in 3 s), on the code itself, with no model
  that could differ from it.
* What Unicode says is looked up before we compile: `mise run graphemes` writes
  one table of a byte for each code point (kept once where they repeat) from
  what `unicode-segmentation` and `unicode-width` do. Neither is in the program;
  the tests compare with both, for every code point there is, alone and between
  others, and for every four in a row of all the classes.
* A fuzz crash or a failing DST seed becomes a named `#[test]` replaying that
  exact input (bolero also replays its corpus under `src/__fuzz__/`).

## 2. Invariant checkers for simulation

State machines expose `fn check(&self)` (or `debug_check`) that asserts every
structural invariant (cursor on a grapheme boundary, tokens disjoint, menu
selection in range, …). The simulator calls it after every step; unit tests
call it after every operation. It is compiled in all builds but only called
from tests/sim, so it costs nothing in the release binary.

## 3. Pure-crate guard rails

Three, the strongest that fits:

1. **`#![no_std]`.** What has no business with the OS cannot name it: the
   compiler refuses, and `mise run check-targets` builds these crates for
   `x86_64-unknown-none`, dependencies included. (Tests and proofs have `std`.)
2. **Types.** A value that has a limit gets a type that has it, made once where
   the value comes in: `ansi::Size` has no 0, so nobody divides by it and
   nobody checks. The compiler then leaves out the check and its panic. Numbers
   that must not be mixed up get names (`proto::SessionId`). Limits
   between constants are `const _: () = assert!(…)`.
3. **Clippy**, for `app`, `hub`, `proto` and `os`, which need `std::io::Error`,
   paths or locks (`core::io` is not stable):

`clippy.toml` (root) denies clocks, threads, filesystem, environment, process,
stdio, sockets and `HashMap`/`HashSet` in the pure crates. OS-shell crates
(`rt`, `net`, `term`, `ipc`, `store`, `sim`) have their own `clippy.toml`. If a pure
crate needs one of these, it takes it as an argument instead.

## 4. Unsafe

* Only OS-shell crates contain `unsafe`. Pure crates add `#![forbid(unsafe_code)]`.
* One unsafe operation per block, each with a `// SAFETY:` comment stating the
  invariant and where it is established.
* Unsafe that does not cross FFI (queues, task cells, slabs) is covered by
  Miri, under 16 schedules each, and by loom models (`cfg(loom)`).
