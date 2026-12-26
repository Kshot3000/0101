0101 @VERSION@

Open the program 0101 in this folder. It makes a wallet for you, earns coins
with the processor of your computer, and pays with them.

There is no public network yet. For now, everything happens on a private test
network that exists only on your computer, and the coins have no value.

Windows and macOS may warn that they do not know these programs, because the
programs are not signed yet. If you got them from the address at the end of this
file, you can allow them. On macOS, do so in System Settings, "Privacy &
Security", after the first try.

For people who like terminals
-----------------------------

The same is there as three programs without windows:

  zero1-node     keeps the blocks and talks to other nodes
  zero1-wallet   keeps your keys, receives and pays
  zero1-miner    earns coins with the processor of your computer

Open a terminal in this folder:

  Windows   Right-click an empty spot in the folder, "Open in Terminal"
  macOS     Right-click the folder, "New Terminal at Folder"
  Linux     Right-click the folder, "Open in Terminal"

How fast is this computer?

  @RUN@zero1-miner test

Try out everything. Each program needs a terminal of its own:

  1. @RUN@zero1-node
  2. @RUN@zero1-wallet create
     Write down the 24 words. It also shows your first address.
  3. @RUN@zero1-miner --alone --address <your address>
  4. @RUN@zero1-wallet balance

They use the same wallet as the program 0101, unless you tell them otherwise.
Add --help to any of them to see more.

0101 is open source: https://github.com/Kshot3000/0101
It comes without any warranty. The file LICENSES.txt has the licenses of 0101
and of everything it is made from.
