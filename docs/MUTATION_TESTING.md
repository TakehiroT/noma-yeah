# Mutation Testing

NomaYeah uses [cargo-mutants](https://mutants.rs/) to measure the robustness of its
test suite by generating systematic mutations of production code and verifying that existing tests
detect them.

## Installation

Install the exact version pinned here so all local runs use the same mutation engine:

```bash
cargo install cargo-mutants --locked --version 27.0.0
```

Current pinned version: **27.0.0**. Check the [crates.io page](https://crates.io/crates/cargo-mutants)
for newer releases and update this document when upgrading.

## Running locally

Run from a clean, disposable worktree at the repository root:

```bash
cargo mutants --config .cargo/mutants.toml --in-place
```

Both options are required in this repository:

- `--config .cargo/mutants.toml` loads the repository-root configuration explicitly.
- `--in-place` mutates the checkout itself instead of copying the whole repository for each run.
  The recorded runs below used it with the crate under `src-tauri/`; the crate now lives at the
  repository root and this exact command has not been re-run since that move.

`--in-place` temporarily edits source files for each mutant and restores them afterward. Use a
dedicated clean worktree, do not edit concurrently, and confirm `git status` contains only intended
changes when the run finishes.

`examine_globs` are relative to the crate root, which is the repository root. For example,
`"src/audio/silence.rs"` is `src/audio/silence.rs` in the repository tree. The configured globs remain authoritative;
adding `--file` does not subtract other files already selected by `examine_globs`.

Output lands in `mutants.out/` (gitignored via the `/mutants.out*/` rule in `.gitignore`).
A summary is also printed to stdout at the end of the run.

## Interpreting results

| Status     | Meaning                                                                         | Action                                                                              |
| ---------- | ------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------- |
| `caught`   | An existing test detected the mutant and failed as expected.                    | No action required.                                                                 |
| `missed`   | The mutant survived — no test caught the behaviour change.                      | Add a focused regression test or document and exclude a proven equivalent mutant.   |
| `timeout`  | The test suite hung, likely due to an infinite loop introduced by the mutation. | Confirm the cause; exclude only a proven non-terminating mutant with its rationale. |
| `unviable` | The mutant did not compile. Benign false positive.                              | Exclude the pattern via `exclude_re` in `.cargo/mutants.toml` if it is noisy.       |

## Current scope and exclusions

See `.cargo/mutants.toml` for the authoritative definition. Summary as of Phase 2-a-3:

- **Included**: `src/audio/riff.rs`, `src/audio/silence.rs`, `src/audio/normalize.rs`,
  `src/audio/fade.rs`, and `src/audio/metadata.rs` — RIFF I/O, boundary detection, window RMS,
  integer PCM codecs, trim/pad orchestration, the fade curve, and RIFF-to-ID3 metadata mapping.
- **Excluded**: `src/audio/mp3.rs` — unsafe FFI boundary; mutating unsafe code risks SEGV
  during test runs and produces no useful coverage signal.
- **Excluded patterns** (`exclude_re`):
  - `fn fmt(...)` implementations (Display/Debug) — they do not affect behaviour and generate
    many uninteresting mutants.
  - `replace > with == in RiffFile::emit` and `replace > with >= in RiffFile::emit` — these two
    guards require ~4 GiB of payload to exercise through `emit()` in a unit test, which is not
    feasible. Their correctness is validated by numeric-invariant tests in the riff.rs test module.
  - Proven-equivalent `silence.rs` replacements in boundary equality, frame-count
    overestimation, PCM24 bit assembly, and PCM8 wrapping conversion.
  - Four scan-loop replacements that prevent cursor progress or continue past zero and therefore
    only produce timeouts. The surrounding terminating paths remain mutation-covered.
  - Note: `src/audio/metadata.rs` now delegates LIST/INFO parsing to `src/metadata/codec/wav.rs`,
    so the legacy `extract_list_info` regex exclusions were removed from `.cargo/mutants.toml`.

## Windows caveats

- **Path length**: If cargo-mutants fails to create its temporary mutant tree with a path-length
  error, run `git config --global core.longpaths true` and retry.
- **PowerShell execution policy**: `cargo install` post-scripts may be blocked. Use `cmd.exe` or
  Git Bash for the install step if you see a policy error.
- **Antivirus**: Some AV tools flag rapid file creation/deletion (cargo-mutants writes many temporary
  crates). Adding `mutants.out/` to your AV exclusion list speeds up runs significantly.

## Relation to local release gates

cargo-mutants is intentionally **not** part of a blocking PR or release pipeline. The compilation
time per mutant makes it impractical as a general gate, so mutation runs are executed locally on demand.

Run the relevant configured scope locally before submitting mutation-hardening changes or large
changes to `src/audio/`. Record the per-file outcome counts in the pull request.

## Run history

| Date (JST) | Version | Scope                    | Mutants | Caught | Missed | Timeout | Unviable | Duration | Notes                                                                                          |
| ---------- | ------- | ------------------------ | ------- | ------ | ------ | ------- | -------- | -------- | ---------------------------------------------------------------------------------------------- |
| 2026-04-22 | 27.0.0  | `src/audio/riff.rs`      | 94      | 52     | 4      | 0       | 38       | ~22 min  | Phase 2-a-2 baseline (before hardening)                                                        |
| 2026-04-22 | 27.0.0  | `src/audio/riff.rs`      | 90      | 52     | 0      | 0       | 38       | ~20 min  | Phase 2-a-2 hardened; 4 allocation-infeasible overflow-guard mutants excluded via `exclude_re` |
| 2026-07-18 | 27.0.0  | `src/audio/silence.rs`   | 162     | 91     | 49     | 4       | 18       | ~39 min  | Phase 2-a-3 baseline before focused tests and exclusions                                       |
| 2026-07-18 | 27.0.0  | `src/audio/silence.rs`   | 152     | 134    | 0      | 0       | 18       | ~29 min  | Phase 2-a-3 hardened; equivalent and non-terminating mutants excluded                          |
| 2026-07-18 | 27.0.0  | `src/audio/normalize.rs` | 76      | 26     | 7      | 0       | 43       | ~11 min  | Phase 2-a-3 baseline before focused tests                                                      |
| 2026-07-18 | 27.0.0  | `src/audio/normalize.rs` | 76      | 33     | 0      | 0       | 43       | ~8 min   | Phase 2-a-3 hardened; no normalize exclusions required                                         |
| 2026-07-18 | 27.0.0  | `src/audio/fade.rs`      | 44      | 39     | 1      | 0       | 4        | ~11 min  | Phase 2-a-3 baseline before midpoint assertion hardening                                       |
| 2026-07-18 | 27.0.0  | `src/audio/fade.rs`      | 44      | 40     | 0      | 0       | 4        | ~9 min   | Phase 2-a-3 hardened; no fade exclusions required                                              |
| 2026-07-18 | 27.0.0  | `src/audio/metadata.rs`  | 60      | 42     | 8      | 0       | 10       | ~15 min  | Phase 2-a-3 baseline before malformed-boundary tests and exclusions                            |
| 2026-07-18 | 27.0.0  | `src/audio/metadata.rs`  | 58      | 48     | 0      | 0       | 10       | ~11 min  | Phase 2-a-3 hardened; two proven-equivalent boundary mutants excluded                          |

Note: The 4 count decrease from baseline 94 to hardened 90 reflects mutants that were moved
from the pool via `exclude_re` in `.cargo/mutants.toml` (RiffFile::emit overflow guards: two
`> → ==` and two `> → >=` replacements). These were unreachable in test environments because
exercising emit() at the u32::MAX boundary would require ~4 GiB of allocation; they were not
caught by new tests. See `.cargo/mutants.toml` comments for the full rationale.

The metadata scope similarly decreases from 60 to 58 because two LIST/INFO boundary mutants are
proven equivalent and excluded. The focused tests catch the other six baseline survivors.

## Related history

- **Phase 2-a-1**: introduces tooling configuration and documentation.
- **Phase 2-a-2**: runs cargo-mutants locally, analyses survived mutants in `riff.rs`,
  and adds regression tests to close all coverage gaps — achieving 0 missed.
- **Phase 2-a-3**: widens the scope one module at a time. All five configured audio
  modules now have zero missed and zero timeout outcomes.
