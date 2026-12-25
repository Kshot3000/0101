# zero1-randomx

0101's mining hash: [RandomX](https://github.com/tevador/RandomX) version 2 with its own settings.

`vendor/RandomX` is a copy of upstream commit `d59ab58` (14 December 2026), without its docs and audits. Only `src/configuration.h` and its assembly twin `src/asm/configuration.asm` are changed:

| Setting | Upstream | 0101 |
| --- | --- | --- |
| `RANDOMX_ARGON_SALT` | `RandomX\x03` | `zero1-RandomX-v1` |
| `RANDOMX_FREQ_IROR_R` / `IROL_R` | 8 / 2 | 6 / 4 |
| `RANDOMX_FREQ_FADD_R` / `FSUB_R` | 16 / 16 | 15 / 17 |
| `RANDOMX_FREQ_FADD_M` / `FSUB_M` | 5 / 5 | 6 / 4 |

These are the changes RandomX's own configuration guide calls safe. A unique salt gives every coin different data, and each pair of instructions is functionally equivalent, so speed and security are unaffected. The result is that software and rented hashrate set up for other RandomX coins cannot mine 0101 unmodified.

`src/signed_hash.cpp` is our own. It follows RandomX's steps and also mixes the miner's signature into the start of the scratchpad, so that a worker needs the whole signature for every hash. That is what makes mining pools impractical. With an empty signature it gives plain RandomX hashes.

Changing any setting changes every hash, which is a hard fork. The fixed hashes in `tests/hashes.rs` guard against doing that by accident.

RandomX is under the BSD 3-clause license in `vendor/RandomX/LICENSE`.
