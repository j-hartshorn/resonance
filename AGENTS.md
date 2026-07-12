# Resonance

Vision: `docs/vision.md`. Settled design decisions: `docs/decisions.md`.

## Tracer bullets, not layers

This app is built as a sequence of vertical slices. Every increment is a thread from top to bottom that can be exercised and verified end to end - a tracer bullet, not a layer.

- **Build the thinnest slice that proves the next behaviour.** Verify it works, then widen it.
- **Slices are small.** A tracer bullet is a single fine-grained increment, not a milestone. Example ladder: a CLI binary that runs → it opens the machine's audio and reacts to it → it plays a file to the output → two of them exchange audio over loopback. Each rung is runnable and verifiable on its own; the larger end-to-end capabilities are reached by climbing, never by jumping.
- **Never build horizontally.** No capability, module, or abstraction exists until a slice needs it. "We'll need it later" is not a slice.
- **A slice is done when it's demonstrable** - runnable and verifiable from the outside, not "the module is written".
- **Grow the architecture by refactoring under working slices**, not by scaffolding ahead of them.

When planning any piece of work, the first question is: what is the thinnest end-to-end slice? If the plan reads as "build module A, then module B, then wire them up", it's wrong - reshape it until every step ends with something that provably works.

## Dependencies

- Add crates with `cargo add` so the manifest pins the latest version from the live index. Never hand-write version numbers from memory - training data lags the ecosystem.
- Verify API claims against the resolved crate source in `~/.cargo/registry`, not recollection. Crates here move fast (cpal 0.18 reworked its whole error model, device naming, and made `default_input_config()` fallible).

## Git history

- Always merge feature branches into `main` with `git merge --no-ff`, even when a fast-forward is possible, so the branch topology remains visible.
