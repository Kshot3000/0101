# Join the test network

**The test network has not started yet.** This guide is ready for the day it does. Its coins will have no value, and it may be started anew if something has to change.

Everyone who takes part runs a node of their own at home. There is no company and no server behind 0101, so the network is only as strong as the people in it.

## What you need

- An ordinary computer with a 64-bit version of Windows, macOS or Linux.
- About 3 GB of free memory: 2.1 GB for mining and 0.6 GB for the node. With less, it still mines, but more than ten times slower.
- An internet connection without a limit on traffic. If all blocks were full all the time, a node would receive about 2.6 TB a month. While few people pay, it is a small part of that.
- Up to 170 GB of free disk space if all blocks are full, and far less at first.

## Start

1. Get the newest version from the address in the announcement. Never take it from anywhere else.
2. Open the program 0101 and write down the 24 words that it shows, on paper. Whoever has them has your coins, and nobody can bring them back for you.
3. Wait until it has caught up with the others. It shows how far it is.
4. Press "Start mining". Mining gives way to your other programs.

The same works in a terminal with `zero1-node`, `zero1-wallet` and `zero1-miner`, each with `--network test`.

## What others can see

- **Your internet address.** The nodes that yours connects to see it, as with every website that you visit. It tells roughly where you live. Usually these are eight volunteers and up to four other homes, to which the volunteers introduce you. Your node takes no other calls and is on no list. If you run the node in a terminal, `--direct no` leaves the other homes out.
- **Your payments.** Amounts and addresses are public for everyone, forever. Use a new address for each person who pays you. Which computer a payment came from is hidden as well as possible, but not perfectly.
- **That you mine.** The nodes that yours connects to can guess it from the blocks that you find.

If nobody may know that you take part, wait. 0101 can't promise that.

## Become a volunteer

New nodes have to find the first ones somewhere. For that, some people have to let strangers call their nodes. The network needs at least three of them at all times, and better many more.

To help, open "More" in the program and press "Become a volunteer", or start the node with `--public yes`. Then your node

- takes calls from strangers,
- asks your router to open one port for it, and closes that when it stops,
- lists your internet address in the public address book of BitTorrent programs, where anyone can see it, together with the fact that you run 0101.

Only do this if you don't mind that. Someone could send so much traffic to your address that your internet connection becomes slow. You can stop at any time. The entry disappears after about half an hour, but others may have written it down.

If your router says no, you can open TCP port 10102 there yourself. If your provider shares one address among many customers, others can't call you, and you can't be a volunteer. Your node still works.

### What a volunteer earns

Miners share 1% of their mining with volunteers, unless they turn that off. No coins are added for this, and nobody pays a fee: about one in a hundred of a miner's attempts simply pays a volunteer instead. The miner's node picks from the volunteers that it chose to call, that have been connected for an hour, and that were lately the first to bring it a new block. How much you get depends on how many volunteers there are, so nobody can promise you an amount.

In the program, leave "Earn coins for it" on when you become a volunteer. In a terminal, add `--reward <address>` with a new address of your wallet that you use for nothing else. Everyone who calls your node learns this address. So they can see what it earned and where those coins go, and that they belong to the home with your internet address. If you spend them together with other coins, those can be connected to you too. If you don't want that, volunteer without a reward.

To mine without sharing, turn off "Share 1% with the volunteers who keep the network open" before you start mining, or start the miner with `--share no`.

## How your computer is protected

- The node runs apart from your wallet. It can use only its own folder and the network, so someone who finds a hole in it can't reach your files or your keys. On Windows, this doesn't cover disks that know no rights, such as most USB sticks (exFAT or FAT32). Don't keep your 24 words on one.
- The miner has the same limits. It also checks that every block it works on pays you, apart from the 1% for volunteers. So someone who got into the node could at most take that 1%, and nothing if you don't share.
- Give your wallet a password, so that a stolen file is of no use.
- All code is open, and every change is tested. But nobody outside the project has examined it yet. Don't run it on a computer on which your livelihood depends.

## Stop

Close the program. To remove everything, delete it and the folder `.0101` in your home folder. **This deletes your wallet too.** Only the 24 words bring it back.
