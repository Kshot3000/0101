# 0101

A payment coin that anyone can mine on an ordinary computer, built to withstand quantum computers from the first block.

**Status: early development.** There is no network and no coin yet.

| | |
| --- | --- |
| Mining | RandomX v2 on CPUs, with settings unique to 0101 |
| Signatures | WOTS for an address's first payment, then ML-DSA-87, with an SLH-DSA-SHAKE-256s backup key in every address |
| Blocks | A blockDAG, one block per second, up to 1 MB each |
| Supply | 84 coins per block, halving every 125 million blocks, capped below 21 billion |
| Premine | None |

- [Design](docs/DESIGN.md): what is being built and why
- [Roadmap](docs/ROADMAP.md): what is done and what comes next

## Build

You need [Rust](https://rustup.rs), CMake and a C++ compiler.

```sh
cargo test --workspace
```

The tests need about 3 GB of free memory, because they include the full mining mode.

## License

0101 is open source. You may use it under either the [MIT license](LICENSE-MIT) or the [Apache License 2.0](LICENSE-APACHE), whichever you prefer.

Unless you say otherwise, any contribution you submit for inclusion is licensed under both, with no extra terms. Every dependency must be open source too, which CI checks.

The bundled copy of [RandomX](crates/randomx/README.md) keeps its own BSD 3-clause license.
