# Resonance

Vision: `docs/vision.md`. Settled design decisions: `docs/decisions.md`.

## Tracer bullets, not layers

A spec defines one major vertical change with externally observable end-to-end behaviour. If it is phased, each phase is the thinnest independently shippable and demonstrable vertical widening of that behaviour. When Planning is used, an unphased spec has one plan and a phased spec has one plan per phase; each plan produces one PR. Straightforward specs may skip Planning. Each plan task is one atomic commit. Tasks need not each be end-to-end, but must leave the branch coherent and use red-green TDD plus appropriate regression testing where applicable.

- **Build the thinnest slice that proves the next behaviour.** Verify it works, then widen it.
- **Slices are small.** Example ladder: a CLI binary that runs → it opens the machine's audio and reacts to it → it plays a file to the output → two of them exchange audio over loopback. Each rung is runnable and verifiable on its own; the larger end-to-end capability is reached by climbing, never by jumping.
- **Never split or build by technical layer.** No capability, module, or abstraction exists until a vertical slice needs it. "We'll need it later" is not a slice.
- **A slice is done when it's demonstrable** - runnable and verifiable from the outside, not "the module is written".
- **Grow the architecture by refactoring under working slices**, not by scaffolding ahead of them.

## Dependencies

- Add crates with `cargo add` so the manifest pins the latest version from the live index. Never hand-write version numbers from memory - training data lags the ecosystem.
- Verify API claims against the resolved crate source in `~/.cargo/registry`, not recollection. Crates here move fast (cpal 0.18 reworked its whole error model, device naming, and made `default_input_config()` fallible).

## Git history

- Always merge feature branches into `main` with `git merge --no-ff`, even when a fast-forward is possible, so the branch topology remains visible.

## Style

Follow docs/rust-api-style-guide.md when writing rust code
