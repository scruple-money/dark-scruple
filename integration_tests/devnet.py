#!/usr/bin/env python3
"""End-to-end test against a real scruple devnet node.

Runs a scruple node and thunder-orchard nodes, with merge-mining, and checks:
deposit, private payment, fees paid to a private coinbase, withdrawal, bundle
proposal, votes and payout, sync from scratch, and restoring a wallet from its
seed.

Environment variables:
  SCRUPLE              scruple binary (default: `scruple` in PATH)
  THUNDER_ORCHARD_APP  default: target/release/thunder_orchard_app
  THUNDER_ORCHARD_CLI  default: target/release/thunder_orchard_app_cli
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
    "THUNDER_ORCHARD_APP", ROOT / "target/release/thunder_orchard_app"
)
CLI = os.environ.get(
    "THUNDER_ORCHARD_CLI", ROOT / "target/release/thunder_orchard_app_cli"
)
SLOT = 1
COIN = 100_000_000
FEE = 1_000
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


def announce(node, scruple, output):
    """Announce an output once it is confirmed, unless miners swept it already,
    as a scruple node may do on its own if it created the output"""
    before = scruple.slot_balance()
    wait_for(
        "output is announced or swept",
        lambda: scruple.slot_balance() != before
        or node.cli("announce-scruple-output", *output["fake_keys"]),
    )


def test(dir):
    scruple = Scruple("scruple", dir)
    miner_wallet, miner_address = scruple.new_wallet("miner")
    _, payout_address = scruple.new_wallet("payout")

    # BIP39 test vectors
    mnemonics = [
        "abandon " * 11 + "about",
        "legal winner thank year wave sausage worth useful legal winner thank "
        "yellow",
    ]
    alice = Node(
        "alice", dir, scruple, mnemonics[0],
        ["--mine", "--mine-scruple-payout", miner_address],
    )  # fmt: skip
    bob = Node(
        "bob", dir, scruple, mnemonics[1], ["--add-peer", alice.net_addr]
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

    def deposit(value):
        address = alice.cli("get-new-deposit-address")
        output = alice.json("create-deposit-output", address)
        wait_for(
            "deposit is sent",
            lambda: scruple.send(miner_wallet, output["address"], value),
        )
        announce(alice, scruple, output)
        return address

    # Deposit
    value = 2 * COIN
    deposit_address = deposit(value)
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
    bob.cli(
        "create-withdrawal", payout_address, "--amount-grains", withdrawn,
        "--fee-grains", FEE,
    )  # fmt: skip
    wait_for(
        "withdrawal is pending on both nodes",
        lambda: len(alice.json("pending-withdrawals")) == 1
        and len(bob.json("pending-withdrawals")) == 1,
    )
    assert bob.balance() == paid - withdrawn - FEE
    assert int(bob.cli("sidechain-wealth")) == value - withdrawn
    bundle = bob.json("next-withdrawal-bundle")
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
        timeout=400,
    )
    balance = scruple.cli("balance", "--wallet", dir / "payout.json")
    log(f"scruple balance of the receiver: {balance}")
    assert "0.25" in balance

    # Another node syncs from scratch, with bob's seed and no other knowledge
    bob_balance = bob.balance()
    assert bob_balance == paid - withdrawn - FEE
    stop(bob.process)
    carol = Node(
        "carol", dir, scruple, mnemonics[1], ["--add-peer", alice.net_addr]
    )
    wait_for(
        "a new node syncs, and restores the wallet",
        lambda: carol.balance() == bob_balance and carol.tip() == alice.tip(),
    )

    # A node that was offline catches up
    bob = Node("bob", dir, scruple, mnemonics[1], [])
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
    deposit(COIN)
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


def main():
    keep = os.environ.get("KEEP_DIR")
    dir = Path(keep or tempfile.mkdtemp(prefix="thunder-orchard-devnet-"))
    dir.mkdir(parents=True, exist_ok=True)
    try:
        test(dir)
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
