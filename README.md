# 0101

A payment coin that anyone can mine on an ordinary computer, built to withstand quantum computers from the first block.

**Status: early development.** Anyone can start a network for testing. There is no coin with any value yet.

| | |
| --- | --- |
| Mining | RandomX v2 on CPUs, with settings unique to 0101 |
| Signatures | ML-DSA-87, with an SLH-DSA-SHAKE-256s backup key in every address |
| Blocks | A blockDAG, one block per second, up to 1 MB each |
| Supply | 84 coins per block, halving every 125 million blocks, capped below 21 billion |
| Premine | None |

- [Design](docs/DESIGN.md): what is being built and why
- [Roadmap](docs/ROADMAP.md): what is done and what comes next

## Download

[The test version](https://github.com/Kshot3000/0101/releases) runs on Windows, macOS and Linux. [This guide](docs/JOIN.md) explains how to start a network or join one. The coins have no value.

## Build

You need [Rust](https://rustup.rs), CMake and a C++ compiler.

```sh
cargo test --workspace
```

The tests need about 3 GB of free memory, because they include the full mining mode.

To make a package like those that people will download, with all programs for your system:

```sh
python3 scripts/package.py
```

It also unpacks the package, creates a wallet and mines a few blocks with it. CI does the same on Windows, macOS and Linux.

## Run a node

Every node takes part in the network, as with other coins. One person starts a network:

```sh
cargo run --release -p zero1-node -- start-network
```

It prints an invitation. With that, others join from their own computers:

```sh
cargo run --release -p zero1-node -- join <invitation>
```

From the second time on, `zero1-node` without anything else is enough. `zero1-node status` shows what it is doing, and `zero1-node --help` lists the rest. [This guide](docs/JOIN.md) explains it step by step. So far, all networks are for testing, and their coins have no value.

## Open the program with a window

```sh
cargo run --release -p zero1-app
```

It runs a node, keeps a wallet and mines, without a terminal. The first time, it asks whether to join a network, start one, or try things out alone. On Linux it needs a desktop with OpenGL.

The terminal programs use the same files, so you can switch between them.

## Use the wallet

```sh
cargo run --release -p zero1-wallet -- create
```

This shows 24 words that bring the wallet back on any computer, and your first address. `zero1-wallet balance` shows your coins, `zero1-wallet send <address> <amount>` pays someone, and `zero1-wallet --help` lists the rest. All but the simplest commands need a running node.

## Mine

With a node running, start the miner in another terminal and give it an address of your wallet:

```sh
cargo run --release -p zero1-miner -- --address <address>
```

Mining takes about 2.1 GB of memory and gives way to other programs. `zero1-miner test` measures the speed of your computer without a node, and `zero1-miner --help` lists the options.

## Try things out alone

With `--network local`, all three programs use a private network that exists only on your computer, where mining is easy. The only node of such a network needs the miner's option `--alone`.

## License

0101 is open source. You may use it under either the [MIT license](LICENSE-MIT) or the [Apache License 2.0](LICENSE-APACHE), whichever you prefer.

Unless you say otherwise, any contribution you submit for inclusion is licensed under both, with no extra terms. Every dependency must be open source too, which CI checks.

The [words](crates/wallet/src/words.txt) of the backup phrase come from [BIP 39](https://github.com/bitcoin/bips/blob/master/bip-0039.mediawiki) under the MIT license. The bundled copy of [RandomX](crates/randomx/README.md) keeps its own BSD 3-clause license, and the font [Archivo](crates/app/fonts/OFL.txt) the SIL Open Font License.
