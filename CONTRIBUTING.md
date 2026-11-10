# Contributing to SMD

SMD is an early implementation. The normative contract is in [the specification](spec/SMD-0.1.md); [the work plan](planning/IMPLEMENTATION.md) describes the intended sequence. Read [the current implementation status](planning/STATUS.md) before relying on a capability.

## Local checks

Install the pinned Rust toolchain and Python 3.11 or newer. Use an isolated Python environment with `tools/requirements-check-spec.txt` for specification checks (`pip install --require-hashes -r tools/requirements-check-spec.txt`).

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
python3 tools/check_spec.py
```

Use `cargo test -p <crate>` while working on a focused change. Do not regenerate dependency locks or update vendored fixtures as an incidental formatting change. The CI matrix checks Linux and macOS; a local run is not evidence for an untested platform.

## Changes and commits

Create a focused branch. Keep independently reviewable behavior changes in separate commits with descriptive imperative subjects, for example `fix(core): reject stale requirement dependencies`. Include a regression case for a correctness change. Explain the trigger, resulting behavior, validation, and material limitations in a pull request.

Keep implementation, tests and directly related documentation together. Do not commit `target/`, private workspace state, credentials, local databases, generated benchmark dumps, or unrelated changes. Check `git diff --cached --check` and inspect staged paths before committing. Never rewrite shared history or force-push without coordination.

Do not weaken expected revisions, durability, identity, or conflict semantics to improve a benchmark. Propose a specification change with a distinguishing fixture when behavior must change. Report measurements with hardware, offered load, configuration, corpus and uncertainty; retain failed cases.

## Third-party material and license

Original SMD code and documentation are offered under MIT OR Apache-2.0, at your option. Unless explicitly stated otherwise, intentionally submitted contributions use the same terms. Keep copyright and license notices for third-party material. The CommonMark conformance corpus is separately licensed; see its fixture README and [THIRD_PARTY.md](THIRD_PARTY.md).

Do not include private code, secrets, or material you lack permission to redistribute. Follow [the security reporting policy](SECURITY.md) for suspected vulnerabilities.
