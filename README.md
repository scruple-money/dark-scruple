# Thunder-Orchard

A fully shielded sidechain of [scruple](https://github.com/scruple-money/scruple).
It is merge-mined with scruple, and pegged to it through one of scruple's
drivechain slots.

* All coins are [Orchard](https://zcash.github.io/orchard/) notes. There are no
  transparent outputs or addresses.
* Fees are paid to a shielded coinbase output. The amount of fees in a block is
  public, their recipient is not. There is no block subsidy.
* Deposits from scruple create a shielded note. The amount and the one-time
  deposit address of a deposit are public, as they are part of scruple's
  blockchain, but nobody except the recipient can tell when the note is spent.
* Withdrawals are the only transactions that are not completely private. They
  spend shielded notes, and burn an amount for a scruple address. The amount
  and the address are public.

## Building

The scruple sources are expected next to this repo.

```bash
$ git clone https://github.com/scruple-money/scruple.git ../scruple
$ cargo build --release
```

Creating transactions is very slow without `--release`.

## Running

A scruple node of the same network has to be running. Its data directory and
RPC address can be set by `--scruple-datadir` and `--scruple-rpc-addr`.

```bash
# Runs the user interface. Includes an embedded
# version of the JSON-RPC server.
$ cargo run --release --bin thunder_orchard_app

# Starts only the RPC-API server
$ cargo run --release --bin thunder_orchard_app -- --headless

# Runs the CLI, for interacting with the JSON-RPC server
$ cargo run --release --bin thunder_orchard_app_cli
```

`--slot` selects the drivechain slot, and `--network` the network. All nodes of
a chain have to use the same slot.

### Mining

Start the app with `--mine`, or use `set-mining true`. The hashes count for
both chains. Scruple block rewards are paid to `--mine-scruple-payout`, and the
fees of this chain to the wallet. Miners vote for bundles that pay the oldest
pending withdrawals, unless started with `--mine-without-voting`.

### Mining through a pool

A scruple mining pool that supports hooks (`scruple-pool`) can mine this chain
too. All of its miners contribute, and each scruple block that it mines votes
for our withdrawals. The operator of the pool provides the token of our
drivechain slot.

```bash
$ export THUNDER_ORCHARD_POOL_TOKEN=<TOKEN>
$ cargo run --release --bin thunder_orchard_app -- --pool http://pool.example:8334
```

The node sends only the hash of the next block and its vote to the pool, using
`scruple-mm-hook-v1`. The fees are paid to the wallet of the node. Neither
`--mine` nor `set-mining` is needed, they are for mining without a pool.

### Deposits

1. `get-new-deposit-address`
2. `create-deposit-output <DEPOSIT_ADDRESS>` returns a scruple address, and its
   `fake_keys`
3. Pay any amount to that address, for example using `scruple send`
4. Once that is confirmed, `announce-scruple-output <FAKE_KEYS>...` asks
   scruple miners to sweep the deposit. The note is created afterwards.

Specify `--refund-key` in steps 2 and 4 in order to be able to take back a
deposit that was not swept, using `scruple drivechain refund`.

### Withdrawals

1. `create-withdrawal <SCRUPLE_ADDRESS> --amount-grains <N> --fee-grains <N>`
2. Scruple pays withdrawals in bundles. This chain picks one bundle at a time,
   and keeps it until scruple pays it. Later withdrawals wait for the next one.
   `create-proposal-output` returns the scruple address that proposes it. Anyone can do that, by paying
   the proposal bond of 100000 grains to it. The bond is returned if the bundle
   is approved, and `--refund-key` was specified.
3. Announce the output, as for deposits.
4. Scruple miners vote for the bundle, and pay it once it has enough votes. It
   has to be proposed again if it does not get them within its voting window.

`pending-withdrawals` lists the withdrawals that were not paid yet.

## Testing

`cargo test` runs the unit tests. See [integration_tests](/integration_tests)
for a test against a real scruple node.
