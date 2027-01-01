# Roadmap

Items are built in order. Each one is finished when its tests pass in CI and it is merged to `main`.

## 1. Core rules

- [x] Keys, addresses, payments, supply schedule and single-block checks
- [x] RandomX v2 mining hash with 0101's own settings, including how the key changes over time
- [x] Block ordering (GHOSTDAG) for a graph of parallel blocks
- [x] Difficulty adjustment after every block, and timestamp rules
- [x] Chain state: apply and undo blocks in order, coinbase amounts from the reward index, unique coinbase ids
- [x] Finality: how old a block can be before it can no longer be merged or reordered
- [x] Freeze the header format: a quick check of the mining work before the slow one, and a hash of the unspent coins for new nodes
- [x] Genesis blocks for the local and test networks. The test network's own is made by whoever starts it

## 2. Local network

- [x] Block and state storage on disk that survives a crash, updating the hash of the unspent coins without rereading them all
- [x] Limit how many new coins a block can create, so that a flood of tiny payments cannot overwhelm home computers
- [x] Pool of waiting payments, with fee rules
- [x] Encrypted connections between nodes using ML-KEM-1024
- [x] Sharing blocks and payments, and catching up after being offline
- [x] Node program with a local control interface
- [x] Keep only recent block headers in memory, so that memory use does not grow with the chain
- [x] Simulated attacks: withheld blocks, network splits, floods of junk, false difficulty

## 3. Wallet and miner

- [x] Wallet: backup phrase, sending, receiving, balance
- [x] Miner program
- [x] Windows, macOS and Linux builds, tried out on every change
- [x] One program with a window that runs the node, the wallet and the miner, for people who do not use a terminal
- [x] Discarding old signatures to save disk space
- [x] Groundwork for a faster first sync: every node can offer the unspent coins as they were at a recent block, and a new one can check them and all headers without replaying payments
- [x] Faster first sync between nodes: compare the chains of several nodes, then download headers and coins
- [x] Discard old signatures by default. New nodes no longer need old blocks, so they are not sent without signatures either

## 4. Getting ready for a public test network

None of this starts one. Its coins will have no value.

- [x] A test network setting for the node, the wallet and the miner, with files of its own
- [x] Finding the first nodes without typing an address: a built-in list, tried only when no other node can be reached. It is empty until there are first nodes
- [x] Taking connections at home: ask the router to let them in, and make room for new nodes when all places are taken
- [x] The test network in the program with a window: join others, share blocks, and show how far the first sync is
- [x] Dress rehearsal on one computer: many real nodes with the delays and bandwidth of home connections, and full blocks for hours
- [x] Finding the first nodes without any servers: those that can be called are listed in the public address book of BitTorrent programs
- [x] Protecting the computer on Linux and macOS: the node runs apart from the wallet, with access only to its own folder and the network, so that a hole in it cannot reach anything else
- [x] The same protection on Windows
- [x] The same protection for people who mine: the miner is limited like the node, and works only on blocks that pay its owner
- [x] Protecting privacy: payments first travel quietly from node to node, so that it is hard to tell which one they came from
- [x] Writing less to the disk: new blocks are saved every ten seconds, not one by one
- [x] Enough places while few nodes can be called: each takes 96 connections, not 32
- [x] Connections between homes that nobody can call, because the others alone cannot pass on full blocks to everyone
- [x] Screen readers on Linux again, now that there is a fixed version of the library that they need
- [x] Coins for running a node: miners share 1% with those that keep theirs up to date, unless they turn that off
- [x] Nodes as simple as those of other coins: one command or button starts a network, an invitation lets others join, and every node takes calls. No privacy settings
- [x] Guide for people who want to run a node

## 5. Needs Kshot

- [x] Downloads of the test version for Windows, macOS and Linux
- [ ] Public testnet: start it with your own node, and invite a few people who mine from the start
- [ ] Independent security audit
- [ ] Legal advice, then launch
