//! Where wallets can start: the note commitment trees of old blocks, of which
//! the node keeps some

use anyhow::Context as _;
use sneed::RoTxn;

use crate::{chain::Chain, state::FRONTIER_INTERVAL, types::light::TreeState};

/// The node keeps the trees after blocks at multiples of this height
const INTERVAL: u32 = FRONTIER_INTERVAL;

/// Blocks with fewer confirmations are left out, as a wallet that started with
/// a block that is disconnected would have to start again
const CONFIRMATIONS: u32 = 100;

/// Where a wallet asks to start
#[derive(Clone, Copy)]
pub enum Start {
    Height(u32),
    /// Unix time
    Time(u64),
}

/// The last height to start after that is not after `start`. `None` stands for
/// the first block. `time_of` returns the time of a block.
fn find(
    tip: u32,
    start: Start,
    time_of: impl Fn(u32) -> anyhow::Result<u64>,
) -> anyhow::Result<Option<u32>> {
    // Counted in intervals
    let mut last = tip.saturating_sub(CONFIRMATIONS) / INTERVAL;
    match start {
        Start::Height(height) => last = last.min(height / INTERVAL),
        Start::Time(time) => {
            // Times of blocks are not strictly in order, but those that are
            // this far apart are
            let mut first = 0;
            while first < last {
                let middle = last - (last - first) / 2;
                if time_of(middle * INTERVAL)? <= time {
                    first = middle;
                } else {
                    last = middle - 1;
                }
            }
        }
    }
    Ok((last > 0).then_some(last * INTERVAL))
}

pub fn get(
    chain: &Chain,
    rotxn: &RoTxn,
    start: Start,
) -> anyhow::Result<Option<TreeState>> {
    let Some(tip) = chain.try_get_tip(rotxn)? else {
        return Ok(None);
    };
    let header = |height| {
        let hash = chain
            .state()
            .try_get_block_hash(rotxn, height)?
            .context("the chain has a gap")?;
        anyhow::Ok((hash, chain.archive().get_header(rotxn, hash)?))
    };
    let height = find(tip.height, start, |height| {
        Ok(header(height)?.1.time.into())
    })?;
    let Some(height) = height else {
        return Ok(None);
    };
    let (hash, header) = header(height)?;
    let frontier = chain
        .state()
        .try_get_frontier_at(rotxn, height)?
        .context("the node did not keep the tree")?;
    Ok(Some(TreeState {
        height,
        hash,
        time: header.time.into(),
        frontier,
    }))
}

#[cfg(test)]
mod tests {
    use super::{CONFIRMATIONS, INTERVAL, Start, find, get};
    use crate::{
        test_util::{MainEvents, TestChain},
        types::{
            Amount, Coinbase, Deposit,
            light::{self, TreeState},
        },
    };

    #[test]
    fn starts_are_early_enough() {
        let at = |tip, start| {
            find(tip, start, |height| Ok(1_000 + 60 * u64::from(height)))
                .unwrap()
        };
        let time = |height: u64| Start::Time(1_000 + 60 * height);
        for (tip, start, expected) in [
            (0, Start::Height(0), None),
            (50_000, Start::Height(0), None),
            (50_000, Start::Height(999), None),
            (50_000, Start::Height(1_000), Some(1_000)),
            (50_000, Start::Height(12_345), Some(12_000)),
            (50_000, Start::Height(u32::MAX), Some(49_000)),
            (1_099, Start::Height(1_000), None),
            (1_100, Start::Height(1_000), Some(1_000)),
            (0, time(0), None),
            (50_000, Start::Time(0), None),
            (50_000, time(999), None),
            (50_000, time(1_000), Some(1_000)),
            (50_000, time(12_345), Some(12_000)),
            (50_000, time(1_000_000), Some(49_000)),
        ] {
            assert_eq!(at(tip, start), expected);
        }
    }

    /// A wallet can go on from the tree that it gets
    #[test]
    fn trees_are_those_of_the_chain() {
        let test = TestChain::new();
        let wallet = test.new_wallet("wallet", 1);
        let address = wallet.get_new_deposit_address().unwrap();
        let events = MainEvents {
            deposits: vec![Deposit {
                address,
                value: Amount::from_grains(1_000),
            }],
            ..MainEvents::default()
        };
        test.try_mine(events, Coinbase::default(), Vec::new())
            .unwrap();
        let start = || {
            let rotxn = test.chain.env().read_txn().unwrap();
            let state =
                get(&test.chain, &rotxn, Start::Height(u32::MAX)).unwrap();
            // As it arrives at the wallet
            light::decode::<Option<TreeState>>(&light::encode(&state)).unwrap()
        };
        test.mine_empty((INTERVAL + CONFIRMATIONS - 1) as usize);
        assert!(start().is_none());
        test.mine_empty(1);
        let state = start().unwrap();
        assert_eq!(state.height, INTERVAL);
        let rotxn = test.chain.env().read_txn().unwrap();
        let hash = test.chain.state().try_get_block_hash(&rotxn, INTERVAL);
        assert_eq!(hash.unwrap(), Some(state.hash));
        let header = test.chain.archive().get_header(&rotxn, state.hash);
        let header = header.unwrap();
        assert_eq!(header.orchard_root, state.frontier.root().into());
        assert_eq!(u64::from(header.time), state.time);
    }
}
