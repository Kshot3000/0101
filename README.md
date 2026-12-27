# 0101

A payment coin that anyone can mine on an ordinary computer, built to withstand quantum computers from the first block.

**Status: early development.** There is no network and no coin yet.

| | |
| --- | --- |
| Mining | RandomX v2 on CPUs, with settings unique to 0101 |
| Signatures | ML-DSA-87, with an SLH-DSA-SHAKE-256s backup key in every address |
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

To make a package like those that people will download, with all programs for your system:

```sh
python3 scripts/package.py
```

It also unpacks the package, creates a wallet and mines a few blocks with it. CI does the same on Windows, macOS and Linux. No packages are published yet.

## Open the program with a window

```sh
cargo run --release -p zero1-app
```

It runs a node, keeps a wallet and mines, without a terminal. There is no public network yet, so it uses a private one that exists only on your computer. Once the public test network has started, new versions join that one and show how far they are. [This guide](docs/JOIN.md) is ready for that day, and says what others can see about you. On Linux it needs a desktop with OpenGL.

The sections below do the same in a terminal. Both use the same files, so you can switch between them.

## Run a local network

There is no public network yet. A public test network, whose coins will have no value, is being prepared. All programs already have a setting for it, `--network test`, but it has not started. You can run a private one to try things out:

```sh
cargo run --release -p zero1-node
```

It prints the options with which a second node can join. On the same computer, the second one also needs its own `--folder` and `--listen 127.0.0.1:0`. A node discards signatures older than two days, because they take up most of the disk space of a busy network. With `--keep-signatures all` it keeps everything. On the public test network, a node will only call others and take no calls. With `--public yes` you volunteer to help new nodes find the network. This opens a port of the router at your home, and anyone can then see your internet address and that you run 0101. Use `zero1-node status` to see what a node is doing, and `zero1-node --help` for the rest.

## Use the wallet

The coins of a local network have no value, but the wallet already works with them:

```sh
cargo run --release -p zero1-wallet -- create
```

This shows 24 words that bring the wallet back on any computer, and your first address. `zero1-wallet balance` shows your coins, `zero1-wallet send <address> <amount>` pays someone, and `zero1-wallet --help` lists the rest. All but the simplest commands need a running node.

## Mine

With a node running, start the miner in another window and give it an address of your wallet:

```sh
cargo run --release -p zero1-miner -- --alone --address <address>
```

`--alone` is for a node without connections, such as the only one of a private network. Mining takes about 2.1 GB of memory and gives way to other programs. `zero1-miner test` measures the speed of your computer without a node, and `zero1-miner --help` lists the options.

## License

0101 is open source. You may use it under either the [MIT license](LICENSE-MIT) or the [Apache License 2.0](LICENSE-APACHE), whichever you prefer.

Unless you say otherwise, any contribution you submit for inclusion is licensed under both, with no extra terms. Every dependency must be open source too, which CI checks.

The [words](crates/wallet/src/words.txt) of the backup phrase come from [BIP 39](https://github.com/bitcoin/bips/blob/master/bip-0039.mediawiki) under the MIT license. The bundled copy of [RandomX](crates/randomx/README.md) keeps its own BSD 3-clause license, and the font [Archivo](crates/app/fonts/OFL.txt) the SIL Open Font License.
