#!/usr/bin/env python3
"""End-to-end test against a real scruple devnet node.

Runs a scruple node and dark-scruple nodes, with merge-mining.

Usage: devnet.py [chain|pool]

chain (default): deposit, private payment, fees paid to a private coinbase,
withdrawal, bundle proposal, votes and payout, sync from scratch, restoring a
wallet from its seed, and reorgs of both chains.

pool: a scruple mining pool mines for a node that does not mine, which gets the
fees, and votes for a withdrawal until it is paid.

The two are independent, and can run at the same time.

Environment variables:
  SCRUPLE              scruple binary (default: `scruple` in PATH)
  DARK_SCRUPLE_APP  default: target/release/dark_scruple_app
  DARK_SCRUPLE_CLI  default: target/release/dark_scruple_app_cli
  SCRUPLE_POOL         scruple-pool binary, only for `pool`
  KEEP_DIR             keep the data and logs in this directory
"""

import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SCRUPLE = os.environ.get("SCRUPLE", "scruple")
APP = os.environ.get(
    "DARK_SCRUPLE_APP", ROOT / "target/release/dark_scruple_app"
)
CLI = os.environ.get(
    "DARK_SCRUPLE_CLI", ROOT / "target/release/dark_scruple_app_cli"
)
SCRUPLE_POOL = os.environ.get("SCRUPLE_POOL")
SLOT = 1
COIN = 100_000_000
FEE = 20_000
START = time.monotonic()

processes = []


def log(message):
    print(f"[{time.monotonic() - START:6.1f}s] {message}", flush=True)


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def spawn(name, args, log_dir):
    with open(log_dir / f"{name}.log", "ab") as out:
        process = subprocess.Popen(
            [str(arg) for arg in args], stdout=out, stderr=subprocess.STDOUT
        )
    processes.append(process)
    return process


def stop(process):
    process.terminate()
    try:
        process.wait(10)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait()
    processes.remove(process)


def wait_for(what, f, timeout=120):
    """Wait until f() returns something truthy, and return that"""
    deadline = time.monotonic() + timeout
    last_err = None
    while time.monotonic() < deadline:
        for process in processes:
            if process.poll() is not None:
                raise RuntimeError(f"{process.args[0]} exited unexpectedly")
        try:
            if res := f():
                log(f"ok: {what}")
                return res
        except subprocess.CalledProcessError as err:
            last_err = err.stderr
        time.sleep(0.5)
    raise TimeoutError(f"timed out: {what} (last error: {last_err})")


def run(args):
    return subprocess.run(
        [str(arg) for arg in args],
        check=True,
        capture_output=True,
        text=True,
        timeout=120,
    ).stdout.strip()


class Scruple:
    def __init__(self, name, dir):
        self.name = name
        self.dir = dir / name
        self.rpc = f"127.0.0.1:{free_port()}"
        self.p2p = f"127.0.0.1:{free_port()}"
        self.start()

    def start(self, *args):
        self.process = spawn(
            self.name,
            [
                SCRUPLE, "node", "--network", "devnet", "--data-dir", self.dir,
                "--rpc", self.rpc, "--p2p", self.p2p, "--no-dns-seeds", *args,
            ],
            self.dir.parent,
        )  # fmt: skip
        wait_for(f"{self.name} is running", self.info)

    def height(self):
        return int(re.search(r"height\D*(\d+)", self.cli("info"))[1])

    def fork(self, name):
        """Another node that starts with the same blocks"""
        stop(self.process)
        shutil.copytree(self.dir, self.dir.parent / name)
        self.start()
        return Scruple(name, self.dir.parent)

    def cli(self, *args):
        args = [SCRUPLE, *args, "--rpc", self.rpc, "--data-dir", self.dir]
        return run(args)

    def info(self):
        return self.cli("drivechain", "info")

    def slot_balance(self):
        """What scruple holds for the sidechain, in grains"""
        match = re.search(rf"slot {SLOT}: balance (\d+) grains", self.info())
        return int(match[1])

    def bootstrap_address(self):
        """The address to pay in order to create the treasury, if needed"""
        match = re.search(r"not bootstrapped; pay (\S+)", self.info())
        return match and match[1]

    def new_wallet(self, name):
        wallet = self.dir.parent / f"{name}.json"
        run([SCRUPLE, "wallet", "new", "--wallet", wallet])
        listing = run([SCRUPLE, "wallet", "list", "--wallet", wallet])
        address = next(
            word.strip(",\"'")
            for word in listing.split()
            if word.strip(",\"'").startswith("xsl1")
        )
        return wallet, address

    def send(self, wallet, address, grains):
        coins = f"{grains // COIN}.{grains % COIN:08}"
        return self.cli(
            "send", "--wallet", wallet, "--to", address, "--amount", coins
        )


class Node:
    def __init__(self, name, dir, scruple, mnemonic, args=()):
        self.dir = dir / name
        rpc = free_port()
        self.url = f"http://127.0.0.1:{rpc}"
        self.net_addr = f"127.0.0.1:{free_port()}"
        self.dir.mkdir(exist_ok=True)
        seed = self.dir / "mnemonic"
        seed.write_text(mnemonic)
        self.process = spawn(
            name,
            [
                APP, "--headless", "--network", "devnet", "--datadir", self.dir,
                "--mnemonic-seed-phrase-path", seed, "--slot", SLOT,
                "--rpc-addr", f"127.0.0.1:{rpc}",
                "--private-rpc-addr", f"127.0.0.1:{rpc}",
                "--net-addr", self.net_addr, "--scruple-rpc-addr", scruple.rpc,
                "--scruple-datadir", scruple.dir, *args,
            ],
            dir,
        )  # fmt: skip
        wait_for(f"{name} is running", lambda: self.cli("list-peers"))

    def cli(self, *args):
        return run([CLI, "--rpc-url", self.url, *args])

    def json(self, *args):
        return json.loads(self.cli(*args))

    def tip(self):
        return self.json("get-best-sidechain-block-hash")

    def balance(self):
        return self.json("balance")["total_grains"]

    def available(self):
        return self.json("balance")["available_grains"]


class Pool:
    """A scruple mining pool, and a miner that uses it"""

    def __init__(self, dir, scruple, wallet):
        self.dir = dir
        self.data_dir = dir / "pool"
        listen = f"127.0.0.1:{free_port()}"
        self.url = f"http://{listen}"
        self.ws_url = f"ws://{listen}/ws"
        spawn(
            "pool",
            [
                SCRUPLE_POOL, "--network", "devnet", "--data-dir",
                self.data_dir, "--listen", listen, "--rpc", scruple.rpc,
                "--scruple-dir", scruple.dir, "--wallet", wallet,
            ],
            dir,
        )  # fmt: skip
        wait_for("pool is running", self.token)

    def hook(self):
        config = self.data_dir / "config.json"
        if not config.exists():
            return None
        return json.loads(config.read_text())["hooks"][SLOT]

    def token(self):
        hook = self.hook()
        return hook and hook["token"]

    def start_miner(self, address):
        spawn(
            "pool-miner",
            [
                SCRUPLE, "mine", "--network", "devnet", "--pool", self.ws_url,
                "--to", address, "--threads", "1",
            ],
            self.dir,
        )  # fmt: skip


def announce(node, scruple, output):
    """Announce an output once it is confirmed, unless miners swept it already,
    as a scruple node may do on its own if it created the output"""
    before = scruple.slot_balance()
    wait_for(
        "output is announced or swept",
        lambda: scruple.slot_balance() != before
        or node.cli("announce-scruple-output", *output["fake_keys"]),
    )


# BIP39 test vectors
MNEMONICS = [
    "abandon " * 11 + "about",
    "legal winner thank year wave sausage worth useful legal winner thank "
    "yellow",
]


def start(dir):
    """Alice merge-mines, bob follows, and the scruple treasury exists"""
    scruple = Scruple("scruple", dir)
    miner_wallet, miner_address = scruple.new_wallet("miner")
    alice = Node(
        "alice", dir, scruple, MNEMONICS[0],
        ["--mine", "--mine-scruple-payout", miner_address],
    )  # fmt: skip
    bob = Node(
        "bob", dir, scruple, MNEMONICS[1], ["--add-peer", alice.net_addr]
    )

    wait_for(
        "alice merge-mines, and bob follows",
        lambda: int(alice.cli("get-blockcount")) >= 5
        and alice.tip() == bob.tip(),
    )

    # Nobody created the treasury of this network yet
    wait_for(
        "treasury is paid",
        lambda: scruple.send(
            miner_wallet, scruple.bootstrap_address(), COIN // 10
        ),
    )
    wait_for("treasury exists", lambda: not scruple.bootstrap_address())

    return scruple, miner_wallet, miner_address, alice, bob


def deposit(node, scruple, wallet, value):
    address = node.cli("get-new-deposit-address")
    output = node.json("create-deposit-output", address)
    wait_for(
        "deposit is sent",
        lambda: scruple.send(wallet, output["address"], value),
    )
    announce(node, scruple, output)
    return address


def test_chain(dir):
    scruple, miner_wallet, miner_address, alice, bob = start(dir)
    _, payout_address = scruple.new_wallet("payout")

    # Deposit
    value = 2 * COIN
    deposit_address = deposit(alice, scruple, miner_wallet, value)
    wait_for("deposit is credited", lambda: alice.balance() == value)
    wait_for("deposit is spendable", lambda: alice.available() == value)
    assert int(bob.cli("sidechain-wealth")) == value
    [note] = alice.json("get-wallet-notes")
    assert note["origin"] == "deposit", note

    # Private payment. The fee is paid to the miner, which is alice.
    paid = COIN // 2
    txid = alice.cli(
        "create-transfer", bob.cli("get-new-address"), "--value-grains", paid,
        "--fee-grains", FEE, "--memo", "hello bob",
    )  # fmt: skip
    wait_for("payment is confirmed", lambda: bob.balance() == paid)
    [note] = bob.json("get-wallet-notes")
    assert note["memo"] == "hello bob" and note["txid"] == txid, note
    wait_for("fee is collected", lambda: alice.balance() == value - paid)
    origins = {note["origin"] for note in alice.json("get-wallet-notes")}
    assert "coinbase" in origins, origins
    # The block explorer sees neither the payer, the recipient, nor the amount
    tx = bob.json("get-transaction", txid)
    assert tx["block_hash"] and tx["tx"]["withdrawal"] is None, tx
    assert deposit_address not in json.dumps(tx)

    # Withdrawal
    withdrawn = COIN // 4
    wait_for("payment is spendable", lambda: bob.available() == paid)
    alice.cli("set-mining", "false")
    txid = bob.cli(
        "create-withdrawal", payout_address, "--amount-grains", withdrawn,
        "--fee-grains", FEE // 2,
    )  # fmt: skip
    wait_for(
        "alice knows the withdrawal",
        lambda: alice.json("get-transaction", txid),
    )
    bumped = bob.cli("bump-fee", txid, "--fee-grains", FEE)
    wait_for(
        "alice replaces the withdrawal",
        lambda: alice.json("get-transaction", bumped)
        and not alice.json("get-transaction", txid),
    )
    alice.cli("set-mining", "true")
    wait_for(
        "withdrawal is pending on both nodes",
        lambda: len(alice.json("pending-withdrawals")) == 1
        and len(bob.json("pending-withdrawals")) == 1,
    )
    wait_for(
        "withdrawal is deducted once, with the higher fee",
        lambda: bob.balance() == paid - withdrawn - FEE,
    )
    assert int(bob.cli("sidechain-wealth")) == value - withdrawn
    # Other withdrawals can join the bundle during the next blocks
    bundle = wait_for(
        "bundle is complete",
        lambda: bob.json("next-withdrawal-bundle"),
    )
    assert bundle["total_grains"] == withdrawn, bundle
    proposal = bob.json("create-proposal-output")
    wait_for(
        "bundle is proposed",
        lambda: scruple.send(miner_wallet, proposal["address"], 100_000),
    )
    announce(bob, scruple, proposal)
    wait_for(
        "withdrawal is paid",
        lambda: not bob.json("pending-withdrawals")
        and not alice.json("pending-withdrawals"),
        timeout=90,
    )
    balance = scruple.cli("balance", "--wallet", dir / "payout.json")
    log(f"scruple balance of the receiver: {balance}")
    assert "0.25" in balance

    # Another node syncs from scratch, with bob's seed and no other knowledge
    bob_balance = bob.balance()
    assert bob_balance == paid - withdrawn - FEE
    stop(bob.process)
    carol = Node(
        "carol", dir, scruple, MNEMONICS[1], ["--add-peer", alice.net_addr]
    )
    wait_for(
        "a new node syncs, and restores the wallet",
        lambda: carol.balance() == bob_balance and carol.tip() == alice.tip(),
    )

    # A node that was offline catches up
    bob = Node("bob", dir, scruple, MNEMONICS[1], [])
    wait_for(
        "bob catches up using known peers",
        lambda: bob.tip() == alice.tip() and bob.balance() == bob_balance,
    )

    # Reorg: alice abandons the last block, and mines a better branch
    alice.cli("set-mining", "false")
    height = int(alice.cli("get-blockcount")) - 1
    block_hash = alice.json("get-block-hash", height - 1)
    alice.cli("invalidate-block", block_hash)
    wait_for(
        "alice disconnects an invalidated block",
        lambda: int(alice.cli("get-blockcount")) == height - 1,
    )
    alice.cli("set-mining", "true")
    wait_for(
        "all nodes agree after a reorg",
        lambda: alice.tip() == bob.tip() == carol.tip()
        and alice.json("get-block-hash", height - 1) != block_hash
        and int(bob.cli("get-blockcount")) > height,
    )
    wealth = int(alice.cli("sidechain-wealth"))
    assert wealth == int(bob.cli("sidechain-wealth")) == value - withdrawn

    # Scruple reorg: a deposit is credited, but its block is orphaned
    alice.cli("set-mining", "false")
    fork = scruple.fork("fork")
    alice.cli("set-mining", "true")
    deposit(alice, scruple, miner_wallet, COIN)
    wait_for(
        "deposit is credited on all nodes",
        lambda: all(
            int(node.cli("sidechain-wealth")) == wealth + COIN
            for node in (alice, bob, carol)
        ),
    )
    alice.cli("set-mining", "false")
    # Allow the miner to finish what it is doing
    time.sleep(4)
    orphaned = alice.tip()
    blocks = scruple.height() - fork.height() + 5
    fork.cli("mine", "--to", miner_address, "--blocks", str(blocks))
    stop(scruple.process)
    scruple.start("--peer", fork.p2p)
    wait_for(
        "scruple switches to the fork",
        lambda: scruple.height() == fork.height(),
    )
    wait_for(
        "all nodes disconnect the orphaned deposit",
        lambda: all(
            int(node.cli("sidechain-wealth")) == wealth
            for node in (alice, bob, carol)
        ),
    )
    alice.cli("set-mining", "true")
    height = int(alice.cli("get-blockcount"))
    wait_for(
        "all nodes agree after scruple's reorg",
        lambda: alice.tip() == bob.tip() == carol.tip() != orphaned
        and int(bob.cli("get-blockcount")) > height + 3,
    )


def test_pool(dir):
    """Bob does not mine, but has a pool mine for him. Alice only pays."""
    assert SCRUPLE_POOL, "SCRUPLE_POOL is not set"
    scruple, wallet, address, alice, bob = start(dir)
    deposit(alice, scruple, wallet, 2 * COIN)
    wait_for("deposit is spendable", lambda: alice.available() == 2 * COIN)
    # Withdraw before using the pool, since scruple's blocks become too slow for
    # the votes later on. Other withdrawals can join during the next blocks.
    withdrawn = COIN // 8
    _, payout_address = scruple.new_wallet("pool-payout")
    alice.cli(
        "create-withdrawal", payout_address, "--amount-grains", withdrawn,
        "--fee-grains", FEE,
    )  # fmt: skip
    wait_for(
        "withdrawal is pending",
        lambda: len(alice.json("pending-withdrawals")) == 1,
    )
    alice.cli("set-mining", "false")
    # Allow the miner to finish what it is doing
    time.sleep(4)
    pool = Pool(dir, scruple, wallet)
    stop(bob.process)
    bob = Node(
        "bob", dir, scruple, MNEMONICS[1],
        [
            "--add-peer", alice.net_addr, "--pool", pool.url, "--pool-token",
            pool.token(),
        ],
    )  # fmt: skip
    height = int(alice.cli("get-blockcount"))
    pool.start_miner(address)
    wait_for(
        "the pool mines for bob, and alice follows",
        lambda: int(alice.cli("get-blockcount")) >= height + 5
        and alice.tip() == bob.tip(),
    )
    assert pool.token() not in (dir / "bob.log").read_text(), "token is logged"

    # Bob gets the fee of a transaction, and the pool votes for the withdrawal
    bob_balance = bob.balance()
    wait_for("alice can spend", lambda: alice.available() > COIN)
    alice.cli(
        "create-transfer", alice.cli("get-new-address"), "--value-grains",
        COIN, "--fee-grains", FEE,
    )  # fmt: skip
    wait_for(
        "bob gets the fee of a block from the pool",
        lambda: bob.balance() == bob_balance + FEE,
    )
    proposal = wait_for(
        "bundle is complete",
        lambda: alice.json("create-proposal-output"),
    )
    wait_for(
        "bundle is proposed",
        lambda: scruple.send(wallet, proposal["address"], 100_000),
    )
    announce(alice, scruple, proposal)
    wait_for(
        "withdrawal is paid after the votes of the pool",
        lambda: not alice.json("pending-withdrawals")
        and not bob.json("pending-withdrawals"),
        timeout=300,
    )
    balance = scruple.cli("balance", "--wallet", dir / "pool-payout.json")
    assert "0.125" in balance, balance


def main():
    tests = {"chain": test_chain, "pool": test_pool}
    name = sys.argv[1] if len(sys.argv) > 1 else "chain"
    if name not in tests or len(sys.argv) > 2:
        sys.exit("usage: devnet.py [chain|pool]")
    keep = os.environ.get("KEEP_DIR")
    dir = Path(keep or tempfile.mkdtemp(prefix="dark-scruple-devnet-"))
    dir.mkdir(parents=True, exist_ok=True)
    try:
        tests[name](dir)
        log("all tests passed")
    except BaseException as err:
        if isinstance(err, subprocess.CalledProcessError):
            log(f"{err.cmd} failed: {err.stderr}")
        log(f"FAILED, logs are in {dir}")
        keep = True
        raise
    finally:
        for process in list(processes):
            stop(process)
        if not keep:
            shutil.rmtree(dir)


if __name__ == "__main__":
    sys.exit(main())
