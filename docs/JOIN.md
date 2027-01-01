# Run a node

Running a 0101 node works as with other coins: start the program, and it finds the others, fetches the chain and helps to keep it going. There is no company and no server behind 0101. The network is the people who run nodes.

So far there are only networks for testing. Their coins have no value, and a network may be started anew if something has to change.

## What you need

- An ordinary computer with a 64-bit version of Windows, macOS or Linux.
- About 0.6 GB of free memory for the node, and 2.1 GB more to mine. With less, it still mines, but more than ten times slower.
- An internet connection without a limit on traffic. If all blocks were full all the time, a node would receive about 2.6 TB a month. While few people pay, it is a small part of that.
- Up to 170 GB of free disk space if all blocks are full, and far less at first.

## Get the program

Download the file for your computer from [the newest version](https://github.com/Kshot3000/0101/releases) and unpack it:

| Computer | The file's name ends in |
| --- | --- |
| Windows | `windows-x64.zip` |
| Mac with an Apple chip (M1 or later) | `macos-apple-silicon.tar.gz` |
| Mac with an Intel processor | `macos-intel.tar.gz` |
| Linux on an ordinary PC | `linux-x64.tar.gz` |
| Linux on ARM | `linux-arm64.tar.gz` |

Windows and macOS warn that they don't know the maker, because the programs are not signed yet. On Windows, choose "More info", then "Run anyway". On macOS, try to open it once, then allow it in System Settings under "Privacy & Security". Do this only for files from the address above.

## Join a network

You need an invitation from someone who is in it. It looks like `0101-1798750000000@203.0.113.5:10102`.

1. Open the program 0101, paste the invitation and press "Join".
2. Write down the 24 words that it shows, on paper. Whoever has them has your coins, and nobody can bring them back for you.
3. Wait until it has caught up with the others. It shows how far it is.
4. Press "Start mining" if you want to earn coins. Mining gives way to your other programs.

In a terminal, the node alone takes one command:

```sh
zero1-node join <invitation>
```

From the second time on, `zero1-node` is enough. `zero1-node status` shows what it is doing.

## Start a network

Press "Start a network" in the program, or run:

```sh
zero1-node start-network
```

Your computer is now the first node, and shows the invitation for others. The first block takes a while, because the network expects many computers. One alone needs about three hours until it finds a block every second.

Wait a moment before you copy the invitation, until your router has answered. Then it also says where your computer is.

Keep this computer on until others have joined. After that, the network goes on without you, and everyone in it can invite more people. When you come back, your node first looks for the others for a minute.

## If others cannot call your node

Your node asks the router at home to let others in. If `zero1-node status`, or "More" in the program, says that they cannot call it, or that nobody has yet although others tried:

- Windows or macOS may ask whether the program can accept connections. Allow it. Your node can't see that a firewall is in the way: it only says that nobody has called yet.
- Open TCP port 10102 in the settings of your router, and let it lead to this computer.
- If your internet provider shares one address among many customers, neither helps.

For everyone but the first node, this is no problem. The node works anyway, and connects directly to a few other homes. But a network needs some nodes that can be called, or nobody new gets in.

## What you earn

- **Mining.** Every block pays 84 coins to whoever finds it.
- **Running a node.** Miners share 1% of their mining with the nodes that keep them up to date, unless they turn that off. The program with a window sets this up by itself. In a terminal, add `--reward <address>` with a new address of your wallet. How much you get depends on how many nodes there are, and only nodes that others can call get something.

## What others can see

As with Bitcoin, amounts and addresses are public for everyone, forever, and the internet addresses of nodes are no secret. Nodes that can be called are also listed in the public address book of BitTorrent programs, which is how others find them.

## How your computer is protected

This needs no settings.

- The node runs apart from your wallet. It can use only its own folder and the network, so someone who finds a hole in it can't reach your files or your keys. On Windows, this doesn't cover disks that know no rights, such as most USB sticks (exFAT or FAT32). Don't keep your 24 words on one.
- The miner has the same limits. It also checks that every block it works on pays you, apart from the 1% for nodes. So someone who got into the node could at most take that 1%, and nothing if you don't share.
- Give your wallet a password, so that a stolen file is of no use.
- All code is open, and every change is tested. But nobody outside the project has examined it yet. Don't run it on a computer on which your livelihood depends.

## Move to another network

Your computer is part of one network at a time. To leave it, close the program and delete the folder `test` in the folder `.0101` in your home folder. Then join or start another one. Your wallet lies next to that folder and stays, but the coins of the old network don't exist in the new one.

## Stop

Close the program, or press Ctrl+C in the terminal. To remove everything, delete it and the folder `.0101` in your home folder. **This deletes your wallet too.** Only the 24 words bring it back.
