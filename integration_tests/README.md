# Integration test

`devnet.py` runs a real scruple devnet node and several thunder-orchard nodes.
It needs Python 3 and a [scruple](https://github.com/scruple-money/scruple)
binary, and takes a minute or two.

```sh
cargo build --release
SCRUPLE=../scruple/target/release/scruple integration_tests/devnet.py
```

`devnet.py pool` tests mining through a scruple mining pool instead. It also
needs a `scruple-pool` binary:

```sh
SCRUPLE_POOL=../scruple_pool/target/release/scruple-pool \
SCRUPLE=../scruple/target/release/scruple integration_tests/devnet.py pool
```

Both can run at the same time.

Set `KEEP_DIR` to a directory in order to keep the data and logs. They are
always kept if the test fails.
