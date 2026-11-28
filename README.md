# penv

penv is a Rust CLI firmware simulator designed for speed and low memory use.
It runs firmware for selected Arm and RISC-V platforms using Renode platform
descriptions (`.repl`) and scripts (`.resc`). Compatibility varies by platform
and peripheral.

## Quick start

Build with a recent stable Rust toolchain, then run a firmware image:

```sh
cargo build --release --locked
target/release/penv run --platform board.repl firmware.elf
```

To run a Renode script, point penv at the Renode checkout and the directory
containing any firmware assets referenced by the script:

```sh
target/release/penv run --script board.resc \
  --platform-root ../renode --asset-dir ./assets
```

## Validation

Run `cargo test --locked` for the Rust tests. The upstream Robot runner records
Renode test results by case ID. See the
[upstream test workflow](docs/renode-upstream-ci.md) and
[compatibility case matrix](docs/release-case-matrix.md).
