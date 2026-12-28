# 0101 blockchain design

December 25, 2026

## The design in brief

0101 is a payment coin that anyone can mine on an ordinary computer, protected by NIST’s strongest post-quantum signatures from the first block. It would carry about 135 payments per second at launch, with a path toward thousands. Testnet results can still change the numbers.

| Goal | Recommended design | Main cost |
| --- | --- | --- |
| Mining for ordinary people | RandomX v2, a CPU algorithm, with settings unique to 0101 | Botnets and rented cloud CPUs can mine too |
| Quantum resistance | ML-DSA-87 signatures, plus a hash-based backup key in every address | A payment takes about 7,400 bytes, 30 times a Bitcoin-style one |
| Speed | A blockDAG: one block per second, up to 1 MB each | More complex to build than a single chain |
| 21 billion supply | 84 coins per block, halving about every 4 years, no premine | No built-in funding for development |

The first version covers payments only. Smart contracts would widen the attack surface and are left for a later upgrade.

## How the three goals balance

The balance starts from one rule: a home computer on a home connection must be able to run the whole network. Quantum resistance is then set to maximum, and speed is whatever fits in the remaining bandwidth.

The limit is data, not computing power. The table shows payments per second for different signatures and bandwidth budgets, calculated for one input and two outputs.

| Signature | Bytes per payment | At 1 MB/s (home connection) | At 4 MB/s (fast fiber) |
| --- | --- | --- | --- |
| ML-DSA-87, NIST level 5 (recommended) | 7,384 | 135 | 541 |
| ML-DSA-65, level 3 | 5,426 | 184 | 737 |
| ML-DSA-44, level 2 | 3,897 | 256 | 1,026 |
| Signatures combined into a proof (future) | about 132, plus the proof | up to about 7,000 | up to about 28,000 |

- **Weaker signatures buy little.** Dropping to ML-DSA-44 does not even double the speed. Combining signatures could raise it about fiftyfold, so that is where the effort belongs.
- **Bigger blocks push people out.** At 4 MB/s, a node needs at least 32 Mbps of steady download and several times that in upload. That favors data centers.
- **1 MB/s is the starting cap.** It needs 8 Mbps of steady download. The aim is for 25 Mbps of upload to be enough, which the testnet must confirm.

Chains that advertise thousands of payments per second generally rely on data-center nodes, smaller signatures or both. 0101 can aim to be the fastest chain that ordinary people can run at this security level. It cannot honestly claim to be the fastest of all.

## CPU mining

0101 should use RandomX, the algorithm that secures Monero. It runs random programs that exercise most of a CPU, so a specialized chip has to become something close to a CPU itself.

- **What a miner needs.** Any modern 64-bit computer with about 2.1 GB of free memory. In a test on a 4-core cloud server, the miner managed 1,700 to 2,100 hashes per second, depending on how busy the shared machine was. With less memory free, it falls back to a mode that needs 0.3 GB but is more than ten times slower.
- **Checking is cheap.** The same server verified one version 2 proof in 23 milliseconds on one core, using 256 MB. At one block per second, that is about 2% of a core.
- **Junk is rejected before that.** Each block states its RandomX result, and an ordinary hash over it must meet the difficulty target. That first check takes about a microsecond, so an attacker cannot keep nodes busy with free junk.
- **Why version 2.** It does about 1.3 to 1.7 times more work per unit of energy on recent AMD chips, by [its authors’ tests](https://github.com/tevador/RandomX). It is newer, and as of October 2026 it was [on Monero’s test network but not its main one](https://cryptoticker.io/en/monero-fcmp-stressnet-fork-october-2026/).
- **Own settings.** RandomX’s authors recommend this so that rented Monero hashrate cannot be pointed at a new coin unmodified.
- **Made for a computer in use.** The miner gives way to all other programs. When the mining key changes, about every three days, it prepares the new one minutes ahead if there is memory for both, so that blocks keep coming.
- **Frequent rewards.** One block per second means about 86,400 rewards a day. If 10,000 equal miners took part, each would find about nine blocks a day without joining a pool.

**“Forever” needs upkeep.** Bitmain announced a RandomX machine, the Antminer X9, at 1 MH/s and 2,472 watts. That is about 405 hashes per joule, against about 260 for an efficient laptop-class Ryzen chip, so its edge was only about 1.6 times. [It was reportedly discontinued before shipping](https://oneminers.com/blogs/news/whatever-happened-to-the-antminer-x9-bitmain-monero-miner). No algorithm can promise permanent resistance, so 0101 should plan a review of the mining settings every two years.

**The real threat is concentration.** In 2025 the Qubic pool averaged 23–34% of Monero’s hashrate during its attack periods and [briefly approached 50%](https://arxiv.org/html/2512.01437v2). A new coin starts far smaller than Monero, so it is easier to overpower. Early exchanges should wait for many confirmations.

## Quantum resistance

Every signature, address and network connection avoids the elliptic-curve math that quantum computers are expected to break. Google estimated in March 2026 that [fewer than 500,000 physical qubits](https://www.theblock.co/news/regulation/2026-03-31-google-quantum-computing-earlier-395814) could break Bitcoin’s type of signature in minutes. No such machine exists yet.

| Part | Choice | Why |
| --- | --- | --- |
| Everyday signatures | ML-DSA-87 | Finished NIST standard at its highest security level |
| Backup key | SLH-DSA-SHAKE-256s | Relies only on hash functions, a different kind of math |
| Addresses and block links | 256-bit SHA-3 family hashes | Quantum computers only weaken these, rather than break them |
| Connections between nodes | ML-KEM-1024 | NIST’s post-quantum key exchange at its highest level |

**The backup key is the insurance.** ML-DSA rests on lattice math, which is younger than hash functions. Each address therefore commits to two keys, and the backup adds nothing to a normal payment. If ML-DSA were ever broken, the network could switch it off and owners would move coins with the backup key. That signature is [29,792 bytes](https://openquantumsafe.org/liboqs/algorithms/sig/slh-dsa), acceptable for an emergency but too large for daily use.

The backup has a limit: coins could be stolen between a break and the switch-off. Addresses hide the public key until first use, and the wallet uses a new address each time to reduce that exposure.

**Why not smaller signatures?** FN-DSA signatures are about 666 bytes, but as of April 2026 [NIST had not published the draft standard](https://groups.google.com/a/list.nist.gov/g/pqc-forum/c/1HXzjlMUU6Y/m/HUXz-ml0AQAJ), and signing is [hard to implement safely](https://blog.cloudflare.com/ml-dsa-will-have-to-do/). Addresses carry a version number so new schemes can be added.

**Quantum mining is a distant concern.** One [2026 estimate](https://arxiv.org/abs/2603.25519) puts quantum mining at Bitcoin’s January 2025 difficulty at about 10^23 qubits, which its authors call infeasible.

## Speed

Payments should first appear in a block in about two seconds. One of them goes into hiding where the payment comes from, as described under Risks. Safe settlement takes longer, and the testnet will set the recommended wait.

- **Why a blockDAG.** On a single chain with one-second blocks and a one-second network delay, about 63% of blocks would collide and be wasted. A blockDAG keeps parallel blocks and orders them. Kaspa has run [10 blocks per second since May 2025](https://2miners.com/blog/?p=5024) with this approach.
- **Why one block per second, not ten.** More blocks do not carry more data when bandwidth is the limit. They would also multiply the mining proofs every node must check.
- **Nothing large is sent twice.** Payments travel once, before they are mined. A new block then goes out with 32-byte ids in their place, so a full block takes about 5 KB instead of 1 MB and arrives sooner. A node asks only for payments it has not seen.
- **What parallel blocks do with payments.** Two blocks mined at the same moment may hold the same payment, or two that spend the same coins. Both blocks stay valid. Every node tries the payments in the agreed order and skips those that no longer work.
- **Who earns what.** A block doesn’t state its own reward. Every node works it out from the order, so a miner cannot claim too much. Blocks that arrive far too late or were mined in secret earn nothing, and their fees go to the block that includes them.
- **When history is final.** A block that forked off more than an hour ago can no longer be added. A node never gives up history more than twelve hours old, even for a chain with more work, so a miner with most of the power can rewrite hours but not weeks. For comparison, Monero’s [deepest reorganization](https://www.theblock.co/news/ecosystems/2025-09-15-monero-shaken-by-block-reorg-reviving-tensions-with-qubic-370628) in 2025 went back [36 minutes](https://decrypt.co/339424/moneros-largest-reorg-erases-36-minutes-transaction-history). The cost is that if the network were cut in two for more than twelve hours, people would have to choose which half continues.
- **How long to wait for a payment.** In simulations, an attacker mined in secret to undo a payment while honest blocks took one second to spread. With 10% of the mining power, that worked in 0.4% of attempts after a 10-second wait. With 30%, it worked in 0.2% after a minute, and with 40%, in 0.6% after three minutes. With 45%, it still worked in about 1% after ten minutes. Nothing but final history protects against someone with more than half.
- **Withholding blocks.** A miner can keep blocks secret for a while so that others work in vain. In simulations of several such plans, none paid off with a third of the power. The best one turned 40% of the power into 41% of the rewards, and 45% into 52%. On Bitcoin, the [known version of this attack](https://arxiv.org/abs/1311.0243) gives at least 48% and 65%.
- **No cheap blocks on old branches.** Difficulty falls when a chain is behind schedule, so blocks on top of one from hours ago would be almost free to mine and could flood every node. Nodes now refuse such blocks if they take less than a sixteenth of the usual work. After a network split of hours, a much weaker half may see its blocks refused, but both halves agree again on the stronger chain.
- **Attacks on nodes.** A simulated network kept mining and agreeing while attackers at every node sent made up blocks, payments and lists. A miner with 40% of the power who released secret blocks again and again replaced recent history, but never divided the others.
- **Checking signatures is not the limit.** Go’s standard library verified about 3,700 ML-DSA-87 signatures per second on one 2.1 GHz core, and 135 are needed.
- **Storage.** Permanently full blocks would produce about 32 TB a year. Signatures are 98% of that, so a node discards those older than two days and keeps about 0.6 TB for each such year, plus up to 170 GB for the last two days. A new node starts without old payments, so it needs even less. Whoever wants to verify the full history can run a node that keeps everything, but it has to find another one that does the same. If nobody does, the old signatures are gone for good.
- **Memory.** Once it is up to date, a node keeps the headers of only about the last 17 hours in memory, which is enough to check any new block. In a test with 200,000 blocks this took less than 160 MB. A year of headers would take about 16 GB. Older ones stay on disk for nodes that are catching up. During a first sync it may keep those of two chains in memory, to compare them.
- **Ten nodes at home, on one computer.** In a rehearsal, ten real nodes had the delays and bandwidth of home connections on three continents, and full blocks. For 26 minutes, half of the time a new block reached a node within 0.35 seconds, and 99% of the time within 2.1 seconds. Payments took effect after 8 seconds in the middle case, and nine out of ten within 13 seconds. Each node used about 670 MB of memory, 15% of a processor core and 2 to 14 Mbit/s. A node that was stopped for two minutes caught up in 55 seconds.
- **Two hours of full blocks.** Five such homes, two of them volunteers, carried 110 payments per second for two hours, and all agreed at the end. Payments took effect after 7 seconds in the middle case, and nine out of ten within 16 seconds. Each node used at most about 710 MB of memory and wrote 8 GB to its disk. A node that was stopped for two minutes caught up in 68 seconds. All of this ran on one computer, so real connections, other systems and more nodes are still untested.
- **Slow disks are a weak point.** After that, the one disk that all ten nodes shared could not keep up, and the middle case rose to almost 8 seconds. Some nodes were still behind when mining stopped. They were not divided: started again without miners, all ten had the same history within 15 seconds. Nodes save new blocks every ten seconds and pass them on without waiting for the disk. One node per computer has much less to do, but an old hard disk may still be too slow for full blocks.
- **How many volunteers it takes.** Only volunteers take calls. If they had to pass on everything, about one node in three would have to volunteer once blocks are full, because each node receives about 8 Mbit/s and a home sends about 25. So a volunteer also introduces other homes to each other. Both then call at the same moment, which most routers take for the answer to a call of their own. In two rehearsals of seven minutes with full blocks, two of eight homes were volunteers. Without these connections, their upload was full, and a payment took 15 seconds to take effect in the middle case. With them, the volunteers sent about 17 Mbit/s, and it took 8 seconds. They still send the most, because they hear of most blocks first. Behind routers that use another port for each call, this does not work, and such homes keep to the volunteers.
- **Surviving a power failure.** A node adds each block, and everything it changes, in one step, and saves these steps to the disk every ten seconds. After a crash it continues from the last time without repairs, and fetches the few blocks since then from others. With a million unspent coins, saving the changes of a full block took about 0.06 seconds in a test on a 4-core cloud server.
- **A limit on tiny payments.** The payments of one block can spend and create at most 1,000 coin entries together, and one payment at most 500. Otherwise a block could hold 24,000 tiny ones, which took a full second to save in the same test. Now the worst case takes about 0.13 seconds, including a list of whose coins they are. A block full of ordinary payments needs about 400.
- **Starting a new node.** Each block states a hash of all unspent coins as they were 68 to 137 minutes earlier. A new node can download the coins from anyone and compare them with that hash instead of replaying years of payments. A miner who states it wrongly is not paid. The new node starts with a block that is about 12 hours old, and fetches and checks everything after it in full. To make this possible, every node remembers how the coins changed over the last day. That takes roughly 5 GB of disk if all blocks are full. On a 4-core cloud server, that made saving the worst possible block about 10% slower. In the same tests, a new node checked and saved a million coins in 25 seconds and 25,000 headers per second, so a year of headers takes about 20 minutes plus the download. A node does this by itself when it is new or was away for 20 hours or more. It compares the chains of the nodes that it knows and goes on with the one that took the most work. In a simulated network it also got there when the first node it asked lied or stopped answering, in eleven different ways. If the chain is still short, or nobody has the coins, it fetches all blocks instead.

Two later steps raise capacity. Payment channels settle small payments off-chain, with only the opening and closing on-chain. Combining signatures into one compact proof is the larger gain, but it is still research, and creating the proofs must not require data-center hardware.

## Wallet

There are two ways to use the wallet: one program with a window that also runs the node and the miner, and a program for the command line. Both use the same file. The wallet asks a node on the same computer about its coins and never shows it a key.

- **24 words bring everything back.** The backup phrase uses the common BIP 39 word list and holds the full 256-bit secret. Every address is derived from it.
- **A password protects the file.** Each guess takes about 256 MB of memory (Argon2id), which makes trying many passwords at once expensive. The secret is encrypted with XChaCha20-Poly1305. A password is optional.
- **Finding coins after a loss.** A phrase does not say how many addresses were used, and an emptied address looks like an unused one. A restored wallet therefore stops looking after 100 addresses in a row without coins. When a payment would leave a longer gap, the wallet also pays 0.00000001 coins to one of its own addresses in between, about once every hundred payments. Those markers are never spent.
- **Paying once.** A signed payment is saved before it is sent. If the node stops, forgets it, or the block with it is replaced, the wallet sends the same payment again and never makes a second one. If its coins disappear for more than about three minutes, the payment counts as failed and is not sent again.
- **Limits.** One payment can spend from about 13 addresses, because each needs a signature of about 7 KB with its key. Someone who is paid at hundreds of addresses first has to join the coins, for which there is a command.
- **How long to wait.** The wallet marks coins that arrived less than about a minute ago, since very new payments can still be undone.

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
- **A small minimum fee.** Nodes pass on an ordinary payment only if it pays at least about 0.0015 coins. Filling every block for a day would cost about 17,000 coins, or 0.24% of what is mined in a day at first. This is a default of the node software, not a rule of the chain, so it can change with the value of a coin.
- **Miners choose at random.** Payments with higher fees are more likely to be picked first, but not certain to be. Otherwise blocks mined at the same moment would contain the same payments and waste their room.

## Risks

- **Overpowered at launch.** This is the largest risk for any small proof-of-work coin. A long public testnet and an announced launch date help miners arrive early.
- **Surrounding a node.** Someone could try to fill all connections of a node with their own computers and hide the real chain from it. So a node starts eight connections itself, each to a different part of the internet, and limits how many others can come from one part. When all its places for callers are taken, a new caller replaces one from the part that has the most, but not one that gave it new blocks or has been there the longest. Nodes pass on only addresses that they have reached themselves. A new node has to trust that at least one of the first nodes it hears of is honest. If someone listed only their own computers in the public address book described below, a new node could end up among them, so anyone can also type in the address of a node they trust.
- **Paying volunteers.** Miners share 1% of their mining with the volunteers that their node called and that keep it up to date. This is a default of the miner, not a rule of the chain, and anyone can turn it off. At first it is about 72,600 coins a day if everyone takes part. The miner itself keeps the count, so someone who got into the node can choose who gets the 1%, but cannot make it more. The weak point is that nobody can tell a real volunteer from one person with many addresses, and coins make it worth pretending. So a node first picks a part of the internet at random and then an address in it. In a simulation with 100 honest volunteers and 300 fake ones in ten networks, the fakes got 9% of the rewards instead of 69%, and none of 20,000 new nodes was surrounded by them, instead of 3%. If the 300 fakes are spread over 300 networks, this does not help: they get 75%, and one new node in ten connects only to them. A volunteer who wants a reward also shows everyone who calls which coins belong to that home.
- **Showing where people live.** An internet address tells roughly where someone lives, and it can be attacked. So a node only calls others and takes no calls, unless its owner volunteers. The nodes it calls, usually eight, still see its address, as does anyone who watches the internet connection. So do up to four other homes at a time, to which volunteers introduce it. A node asks for these less and less often if they do not stay, so that a stranger cannot collect many addresses this way, and its owner can turn them off. Volunteers are how new nodes get in without any rented servers. Their nodes ask the router at home to let others in, and list themselves in the [public address book](https://www.bittorrent.org/beps/bep_0005.html) that millions of BitTorrent programs keep together, where everyone can see them. They renew this every 15 minutes, so it works for homes whose address changes. Other nodes look there only when they can reach nobody. At the start, at least three volunteers have to be online.
- **Showing who paid.** If a node offered its owner’s payments to everyone at once, someone connected to many nodes could see which home a payment came from. So a payment first travels quietly from one node to only one other, about four times, before one of them offers it to everyone. If a node on the way keeps it for itself, another one offers it after about 15 seconds. This follows [Dandelion++](https://arxiv.org/abs/1805.11060). It does not hide amounts and addresses, which are public on the chain, and someone who runs many nodes can still make good guesses.
- **A hole in the node.** A node talks to strangers, so a mistake in it could let one of them in. It is written in a language that rules out most mistakes with memory, and it gives up everything it does not need before it talks to anyone. It can write only in its own folder, cannot read its owner’s other files, and cannot start other programs or talk to those that run. The wallet is a separate program, also behind the window. The miner hears only from the node, but someone in the node could try to get further through it, so it is a program of its own with the same limits. These limits come from the system: Landlock and a filter for system calls on Linux, the sandbox on macOS, and a restricted token with a hidden desktop on Windows. Older or unusual systems may know only some of them, and the node says so when it starts. Someone in the node could still lie. So the miner checks that every block pays its owner before it works on it, and the wallet refuses fees far above the usual one. The window itself has no limits, because it has to use the wallet and the screen. It hears from strangers only through the node.
- **Untested combination.** RandomX, a blockDAG and large post-quantum signatures each work alone. No chain running all three turned up in this research, so the testnet must prove the mix.
- **Slow first sync.** A year of blocks holds about 31.6 million mining proofs. Checking them all could take roughly six hours on the 4-core test server in its fast mode. The block format allows a shortcut: every header gets the quick check, and a random sample gets the full one, about 1,400 for a year of blocks. The sample is denser near the end of the chain, because a false history has to end there. If half of the work in it were made up, the sample would miss that once in 10^30 times. This is built and tested in simulations, but not yet over a real network or with a year of blocks. It relies on most mining power being honest, and on a new node reaching at least one honest node.
- **Close competition.** [Quantus](https://finbold.com/quantus-launches-mainnet-with-post-quantum-cryptography-from-block-one-as-quantum-threat-grows/) launched in September 2026 with ML-DSA signatures, proof-of-work, 12-second blocks and a 21 million cap. CPU mining, the backup key and faster blocks are what set 0101 apart.
- **Bugs and law.** An outside security audit should come before real money is involved. Rules on issuing coins vary by country, so legal advice belongs before launch.

## Build plan

The node would be written in Rust, using established libraries for RandomX and the NIST algorithms instead of new cryptography.

1. **Core rules.** Keys, addresses, payments, supply and block checks. Done when they pass NIST’s published test vectors and the supply never exceeds the cap.
2. **Local network.** Several nodes mining, sharing blocks and agreeing on one history. Done when they recover from disconnections and simulated attacks.
3. **Wallet and miner.** Simple programs for Windows, macOS and Linux. Done when a non-technical person can mine and send a payment.
4. **Public testnet.** Coins with no value, run by volunteers at home. Its first block will hold the id of a Bitcoin block found just before the start, which proves that nobody mined early. Done when measured speed, bandwidth and settlement time support the numbers above.
5. **Audit, then launch.** Outside review, fixes and an announced start with no early mining.
