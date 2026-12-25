# 0101 blockchain design

December 25, 2026

## The design in brief

0101 is a payment coin that anyone can mine on an ordinary computer, protected by NIST’s strongest post-quantum signatures from the first block. It would carry up to about 415 payments per second at launch, with a path toward thousands. Testnet results can still change the numbers.

| Goal | Recommended design | Main cost |
| --- | --- | --- |
| Mining for ordinary people | RandomX v2, a CPU algorithm, with settings unique to 0101 | Botnets and rented cloud CPUs can mine too |
| Quantum resistance | Hash-based one-time signatures first, then ML-DSA-87, plus a hash-based backup key in every address | A payment takes about 2,400 bytes, 10 times a Bitcoin-style one |
| Speed | A blockDAG: one block per second, up to 1 MB each | More complex to build than a single chain |
| 21 billion supply | 84 coins per block, halving about every 4 years, no premine | No built-in funding for development |

The first version covers payments only. Smart contracts would widen the attack surface and are left for a later upgrade.

## How the three goals balance

The balance starts from one rule: a home computer on a home connection must be able to run the whole network. Quantum resistance is then set to maximum, and speed is whatever fits in the remaining bandwidth.

The limit is data, not computing power. The table shows payments per second for different signatures and bandwidth budgets, calculated for one input and two outputs.

| Signature | Bytes per payment | At 1 MB/s (home connection) | At 4 MB/s (fast fiber) |
| --- | --- | --- | --- |
| WOTS, for an address’s first payment (recommended) | 2,393 | 417 | 1,671 |
| ML-DSA-87, NIST level 5, for later payments (recommended) | 7,420 | 134 | 539 |
| ML-DSA-65, level 3 | 5,403 | 185 | 740 |
| ML-DSA-44, level 2 | 3,874 | 258 | 1,033 |
| Signatures combined into a proof (future) | about 142, plus the proof | up to about 7,000 | up to about 28,000 |

- **WOTS makes the everyday case small.** Wallets use a new address for each payment, so nearly every payment can be a first one. A network where no payment is a first one would carry 134 per second.
- **Weaker ML-DSA buys little.** Dropping to ML-DSA-44 does not even double the speed of later payments. Combining signatures could raise the total further, to about 17 times the WOTS speed, so that is where the effort belongs.
- **Bigger blocks push people out.** At 4 MB/s, a node needs at least 32 Mbps of steady download and several times that in upload. That favors data centers.
- **1 MB/s is the starting cap.** It needs 8 Mbps of steady download. The aim is for 25 Mbps of upload to be enough, which the testnet must confirm.

Chains that advertise thousands of payments per second generally rely on data-center nodes, smaller signatures or both. 0101 can aim to be the fastest chain that ordinary people can run at this security level. It cannot honestly claim to be the fastest of all.

## CPU mining

0101 should use RandomX, the algorithm that secures Monero. It runs random programs that exercise most of a CPU, so a specialized chip has to become something close to a CPU itself.

- **What a miner needs.** Any modern 64-bit computer with about 2.1 GB of free memory. In a test on a 4-core cloud server, version 2 managed about 1,800 hashes per second.
- **Checking is cheap.** The same server verified one version 2 proof in 23 milliseconds on one core, using 256 MB. At one block per second, that is about 2% of a core.
- **Why version 2.** It does about 1.3 to 1.7 times more work per unit of energy on recent AMD chips, by [its authors’ tests](https://github.com/tevador/RandomX). It is newer, and as of October 2026 it was [on Monero’s test network but not its main one](https://cryptoticker.io/en/monero-fcmp-stressnet-fork-october-2026/).
- **Own settings.** RandomX’s authors recommend this so that rented Monero hashrate cannot be pointed at a new coin unmodified.
- **Frequent rewards.** One block per second means about 86,400 rewards a day. If 10,000 equal miners took part, each would find about nine blocks a day without joining a pool.

**“Forever” needs upkeep.** Bitmain announced a RandomX machine, the Antminer X9, at 1 MH/s and 2,472 watts. That is about 405 hashes per joule, against about 260 for an efficient laptop-class Ryzen chip, so its edge was only about 1.6 times. [It was reportedly discontinued before shipping](https://oneminers.com/blogs/news/whatever-happened-to-the-antminer-x9-bitmain-monero-miner). No algorithm can promise permanent resistance, so 0101 should plan a review of the mining settings every two years.

**The real threat is concentration.** In 2025 the Qubic pool averaged 23–34% of Monero’s hashrate during its attack periods and [briefly approached 50%](https://arxiv.org/html/2512.01437v2). A new coin starts far smaller than Monero, so it is easier to overpower. Early exchanges should wait for many confirmations.

## Quantum resistance

Every signature, address and network connection avoids the elliptic-curve math that quantum computers are expected to break. Google estimated in March 2026 that [fewer than 500,000 physical qubits](https://www.theblock.co/news/regulation/2026-03-31-google-quantum-computing-earlier-395814) could break Bitcoin’s type of signature in minutes. No such machine exists yet.

| Part | Choice | Why |
| --- | --- | --- |
| First payment from an address | WOTS (LM-OTS with SHAKE256, from NIST SP 800-208) | Small, and relies only on hash functions |
| Later payments from it | ML-DSA-87 | Finished NIST standard at its highest security level, and safe to use many times |
| Backup key | SLH-DSA-SHAKE-256s | Relies only on hash functions, a different kind of math |
| Addresses and block links | 256-bit SHA-3 family hashes | Quantum computers only weaken these, rather than break them |
| Connections between nodes | ML-KEM-1024 | NIST’s post-quantum key exchange at its highest level |

**WOTS signatures work once.** Each one reveals part of its secret key. One is safe, but signing two different payments with the same key can let a thief forge a third. That is why 0101 does not rely on WOTS alone:

- A wallet must record a one-time key as used before it signs. If the key was used, or the wallet can’t be sure, it signs with ML-DSA instead. Raising a fee and restoring a backup both count as such cases.
- Nodes refuse a one-time signature on a payment that sends coins back to the same address, since those coins would tempt a wallet to use the key again.
- Each network derives its own keys, so a test payment cannot use up a real key.

Nodes cannot catch every reuse, because that would mean remembering every used address forever. A faulty wallet, or two copies of one wallet, could still lose coins this way. The wallet’s record of used keys therefore needs the most careful review.

**The backup key is the insurance.** ML-DSA rests on lattice math, which is younger than hash functions. Each address therefore commits to three keys, and the unused ones add only a 32-byte hash each to a payment. If ML-DSA were ever broken, the network could switch it off. Unused one-time keys would keep working, and owners of other addresses would move coins with the backup key. That signature is [29,792 bytes](https://openquantumsafe.org/liboqs/algorithms/sig/slh-dsa), acceptable for an emergency but too large for daily use.

The backup has a limit: coins could be stolen between a break and the switch-off. Addresses hide the public key until first use, and wallets will use a new address each time to reduce that exposure.

**Why not smaller signatures?** FN-DSA signatures are about 666 bytes, but as of April 2026 [NIST had not published the draft standard](https://groups.google.com/a/list.nist.gov/g/pqc-forum/c/1HXzjlMUU6Y/m/HUXz-ml0AQAJ), and signing is [hard to implement safely](https://blog.cloudflare.com/ml-dsa-will-have-to-do/). Addresses carry a version number so new schemes can be added.

**Quantum mining is a distant concern.** One [2026 estimate](https://arxiv.org/abs/2603.25519) puts quantum mining at Bitcoin’s January 2025 difficulty at about 10^23 qubits, which its authors call infeasible.

## Speed

Payments should first appear in a block in about one second. Safe settlement takes longer, and the testnet will set the recommended wait.

- **Why a blockDAG.** On a single chain with one-second blocks and a one-second network delay, about 63% of blocks would collide and be wasted. A blockDAG keeps parallel blocks and orders them. Kaspa has run [10 blocks per second since May 2025](https://2miners.com/blog/?p=5024) with this approach.
- **Why one block per second, not ten.** More blocks do not carry more data when bandwidth is the limit. They would also multiply the mining proofs every node must check.
- **Checking signatures is not the limit.** Go’s standard library verified about 3,700 ML-DSA-87 signatures per second on one 2.1 GHz core, and at most 134 fit in a second. One WOTS signature takes about 0.4 milliseconds to check on the 4-core test server, or about 17% of a core at full speed.
- **Storage.** Permanently full blocks would produce about 32 TB a year. Signatures are at least 94% of that, so ordinary nodes can drop old ones after checking and keep about 1.8 TB. Archive nodes keep everything for anyone who wants to verify the full history.

Two later steps raise capacity. Payment channels settle small payments off-chain, with only the opening and closing on-chain. Combining signatures into one compact proof is the larger gain, but it is still research, and creating the proofs must not require data-center hardware.

## Supply

The reward starts at 84 coins per block and halves every 125 million rewarded blocks, about 3.96 years. That is the Bitcoin pattern on a faster clock.

| Period | Ends after (years) | Reward per block | Total mined (billions) | Share of cap |
| --- | --- | --- | --- | --- |
| 1 | 4.0 | 84 | 10.50 | 50% |
| 2 | 7.9 | 42 | 15.75 | 75% |
| 3 | 11.9 | 21 | 18.38 | 87.5% |
| 4 | 15.8 | 10.5 | 19.69 | 93.8% |
| 5 | 19.8 | 5.25 | 20.34 | 96.9% |

- **The cap holds.** With 8 decimal places, rounding leaves the final total at 20,999,999,981.25 coins, just under 21 billion.
- **No premine.** Every coin is mined, which fits the goal that anyone can take part. The alternative is to send about 5% of rewards to a public development fund. That would pay for audits, but it adds a trusted party.
- **Fees matter later.** As rewards shrink, miners depend on fees, as on Bitcoin.

## Risks

- **Overpowered at launch.** This is the largest risk for any small proof-of-work coin. A long public testnet and an announced launch date help miners arrive early.
- **Untested combination.** RandomX, a blockDAG and large post-quantum signatures each work alone. No chain running all three turned up in this research, so the testnet must prove the mix.
- **Slow first sync.** A year of blocks holds about 31.6 million mining proofs. Checking them all could take roughly six hours on the 4-core test server in its fast mode, so new nodes need a safe shortcut.
- **Close competition.** [Quantus](https://finbold.com/quantus-launches-mainnet-with-post-quantum-cryptography-from-block-one-as-quantum-threat-grows/) launched in September 2026 with ML-DSA signatures, proof-of-work, 12-second blocks and a 21 million cap. CPU mining, the backup key and faster blocks are what set 0101 apart.
- **Bugs and law.** An outside security audit should come before real money is involved. Rules on issuing coins vary by country, so legal advice belongs before launch.

## Build plan

The node would be written in Rust, using established libraries for RandomX and the NIST algorithms instead of new cryptography. The one exception is WOTS, about 100 lines written for 0101 and checked against another implementation, because no suitable library was found.

1. **Core rules.** Keys, addresses, payments, supply and block checks. Done when they pass NIST’s published test vectors and the supply never exceeds the cap.
2. **Local network.** Several nodes mining, sharing blocks and agreeing on one history. Done when they recover from disconnections and simulated attacks.
3. **Wallet and miner.** Simple programs for Windows, macOS and Linux. Done when a non-technical person can mine and send a payment.
4. **Public testnet.** Coins with no value, run by volunteers at home. Done when measured speed, bandwidth and settlement time support the numbers above.
5. **Audit, then launch.** Outside review, fixes and an announced start with no early mining.
