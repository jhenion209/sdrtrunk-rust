# sdrtrunk-rust

Headless P25 Phase 1 trunking recorder for Linux with a web UI: a Rust port of
sdrtrunk's receive, decode and record path. GPL-3.0-or-later. `README.md` has
features, settings and install steps. This repository is public: no secrets or
personal data in code, tests or commits.

## Crates

| Crate | Holds |
|---|---|
| `sdrtrunk-edac` | error correction (BCH, Golay, ...) |
| `sdrtrunk-dsp` | filters, channelizer, mixers |
| `sdrtrunk-p25` | demodulators (C4FM, LSM), framing, control channel |
| `sdrtrunk-source` | Airspy and RTL-SDR tuners |
| `sdrtrunk-audio` | IMBE voice (bundled mbelib) |
| `sdrtrunk-web` | web UI, database, recording, streaming, baseband capture |
| `sdrtrunk-cli` | the `sdrtrunk-rust` program |

## Checks (there is no CI: run them before every pull request)

    cargo test --workspace
    cargo clippy --workspace --all-targets -- -D warnings
    cargo build --release -p sdrtrunk-cli

The code is not rustfmt-formatted. Never run `cargo fmt`: it would rewrite most
files. Match the style around the change.

## Rules

- Decoder behaviour follows the Java original. The `java_*.rs` tests compare
  with vectors generated from it: when one fails, the port is wrong, not the
  vector. A deliberate difference gets a comment that says why.
- The receive path must never wait on disk, network or the database. Writers
  take a bounded queue and count what they drop.
- Encrypted transmissions are never written.
- File names and tags match sdrtrunk's, because other tools read them.
- Tuner code runs on Linux only; on macOS it is compiled out, so build on
  Linux before merging a tuner change.
- A changed setting or feature changes `README.md` in the same commit.
