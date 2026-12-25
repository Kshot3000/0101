# Roadmap

Items are built in order. Each one is finished when its tests pass in CI and it is merged to `main`.

## 1. Core rules

- [x] Keys, addresses, payments, supply schedule and single-block checks
- [x] RandomX v2 mining hash with 0101's own settings, including how the key changes over time
- [x] Block ordering (GHOSTDAG) for a graph of parallel blocks
- [x] Difficulty adjustment after every block, and timestamp rules
- [x] Small one-time signatures (WOTS) for an address's first payment, with ML-DSA after that
- [ ] Chain state: apply and undo blocks in order, coinbase amounts from the reward index, unique coinbase ids
- [ ] Finality: how old a block can be before it can no longer be merged or reordered
- [ ] Freeze the header format, after deciding on RandomX commitments for cheap junk rejection and faster first sync
- [ ] Genesis blocks for the local and test networks

## 2. Local network

- [ ] Block and state storage on disk that survives a crash
- [ ] Pool of waiting payments, with fee rules
- [ ] Encrypted connections between nodes using ML-KEM-1024
- [ ] Sharing blocks and payments, and catching up after being offline
- [ ] Node program with a local control interface
- [ ] Simulated attacks: withheld blocks, network splits, floods of junk, false difficulty

## 3. Wallet and miner

- [ ] Wallet: backup phrase, sending, receiving, balance
- [ ] Wallet record of used one-time keys that survives crashes, restored backups and copied wallets
- [ ] Miner program
- [ ] Windows, macOS and Linux builds
- [ ] Discarding old signatures to save disk space
- [ ] Faster first sync

## 4. Needs Kshot

- [ ] Public testnet: hosting and announcement
- [ ] Independent security audit
- [ ] Legal advice, then launch
