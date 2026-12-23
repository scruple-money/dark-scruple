//! Withdrawal bundles.
//!
//! Scruple pays withdrawals in bundles of up to [`MAX_BUNDLE`] receivers.
//! Scruple miners vote on bundles, and only one bundle per slot can win a
//! voting period. The bundle to propose next is the longest prefix of the
//! pending withdrawals that fits into one, so it is fully determined by this
//! chain. Anyone can propose it by paying scruple's proposal bond, which is
//! returned alongside the bundle if the proposal has a refund key.
//!
//! Which bundle to vote for is a policy, not a consensus rule: a candidate is
//! ours if its receivers are exactly the first pending withdrawals. New
//! withdrawals only join the end of the queue, so a candidate that was
//! proposed from the queue keeps matching for its whole voting window.
//!
//! Scruple miners only sweep a proposal, which makes it a candidate, while
//! they vote for that very bundle. So we have to vote for our bundles before
//! they are candidates.

use scruple::{
    drivechain::{Bundle, MAX_BUNDLE, MAX_CANDIDATES},
    types::Output,
};
use serde_json::{Value, json};

use crate::types::{PendingWithdrawal, Withdrawal};

/// The scruple output that pays a withdrawal
fn output(pending: &PendingWithdrawal) -> Output {
    let Withdrawal { receiver, payout } = pending.withdrawal;
    Output::new(receiver.version, receiver.hash, payout.to_grains())
}

/// The receivers of the longest prefix of `pending`, up to `max_len`, that can
/// share a bundle. The receivers of a bundle are distinct, so the prefix ends
/// before a withdrawal that is identical to an earlier one.
fn prefix(pending: &[PendingWithdrawal], max_len: usize) -> Vec<Output> {
    let mut outputs = Vec::new();
    for output in pending.iter().take(max_len).map(output) {
        if outputs.contains(&output) {
            break;
        }
        outputs.push(output);
    }
    outputs
}

/// Outputs of a bundle, as reported by scruple
fn parse_receivers(bundle: &Value) -> Option<Vec<Output>> {
    bundle["receivers"]
        .as_array()?
        .iter()
        .map(|receiver| {
            let (version, hash) =
                scruple::crypto::parse_address(receiver["receiver"].as_str()?)
                    .ok()?;
            Some(Output::new(version, hash, receiver["amount"].as_u64()?))
        })
        .collect()
}

/// The withdrawals that are still to be bundled: `pending`, without those in
/// bundles that scruple approved already, but has not paid yet.
/// `info` is scruple's `drivechain_info`.
pub fn unbundled(
    pending: Vec<PendingWithdrawal>,
    info: &Value,
    slot: u8,
) -> Vec<PendingWithdrawal> {
    let mut owed: Vec<Output> = info["owed"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|bundle| bundle["slot"].as_u64() == Some(slot.into()))
        .filter_map(parse_receivers)
        .flatten()
        .collect();
    pending
        .into_iter()
        .filter(|pending| {
            let output = output(pending);
            match owed.iter().position(|owed| *owed == output) {
                Some(idx) => {
                    owed.swap_remove(idx);
                    false
                }
                None => true,
            }
        })
        .collect()
}

/// The bundle to propose next. `None` if there is nothing to withdraw.
pub fn next_bundle(unbundled: &[PendingWithdrawal]) -> Option<Bundle> {
    Bundle::new(prefix(unbundled, MAX_BUNDLE))
}

/// Whether a candidate is a bundle that we would propose
fn is_ours(receivers: &[Output], unbundled: &[PendingWithdrawal]) -> bool {
    let mut ours = prefix(unbundled, receivers.len());
    let mut theirs = receivers.to_vec();
    ours.sort();
    theirs.sort();
    !receivers.is_empty() && ours == theirs
}

/// The bundle whose proposal should be swept by the scruple block at `height`.
///
/// Usually, a proposal is for the longest prefix of the queue. But if the
/// queue grew since, then it is for a shorter one, and we do not know which.
/// So take turns, starting with the longest.
fn bundle_to_sweep(
    height: u64,
    unbundled: &[PendingWithdrawal],
) -> Option<Bundle> {
    let mut receivers = prefix(unbundled, MAX_BUNDLE);
    let count = receivers.len() as u64;
    let turn = height.checked_rem(count)?;
    receivers.truncate((count - turn) as usize);
    Bundle::new(receivers)
}

/// Our vote for a template of the scruple block at `height`: up on the first
/// candidate that is ours. If there is none, up on a bundle of ours, so that
/// its proposal is swept.
///
/// The latter abstains on the candidates of others, so if there are any, then
/// mostly vote down instead. Abstain if there is nothing to vote on.
/// `info` is scruple's `drivechain_info`.
pub fn vote(
    info: &Value,
    slot: u8,
    height: u64,
    unbundled: &[PendingWithdrawal],
) -> Value {
    /// With other candidates, one in this many blocks may sweep a proposal
    const SWEEP_INTERVAL: u64 = 4;
    let candidates = info["slots"][usize::from(slot)]["candidates"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let ours = candidates.iter().find(|candidate| {
        parse_receivers(candidate)
            .is_some_and(|receivers| is_ours(&receivers, unbundled))
    });
    if let Some(candidate) = ours {
        return json!({
            "slot": slot,
            "vote": "up",
            "bundle": candidate["bundle"],
        });
    }
    let to_sweep = if candidates.is_empty() {
        bundle_to_sweep(height, unbundled)
    } else if candidates.len() < MAX_CANDIDATES
        && height.is_multiple_of(SWEEP_INTERVAL)
    {
        bundle_to_sweep(height / SWEEP_INTERVAL, unbundled)
    } else {
        None
    };
    match to_sweep {
        Some(bundle) => json!({
            "slot": slot,
            "vote": "up",
            "bundle": const_hex::encode(bundle.id()),
        }),
        None if candidates.is_empty() => {
            json!({ "slot": slot, "vote": "abstain" })
        }
        None => json!({ "slot": slot, "vote": "down" }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Amount, ScrupleAddress, Txid};

    fn pending(receiver: u8, payout: u64) -> PendingWithdrawal {
        PendingWithdrawal {
            txid: Txid([receiver; 32]),
            height: 0,
            withdrawal: Withdrawal {
                receiver: ScrupleAddress {
                    version: 1,
                    hash: [receiver; 32],
                },
                payout: Amount::from_grains(payout),
            },
        }
    }

    fn receivers(pending: &[PendingWithdrawal]) -> Value {
        pending
            .iter()
            .map(|pending| {
                json!({
                    "receiver": pending.withdrawal.receiver.to_string(),
                    "amount": pending.withdrawal.payout.to_grains(),
                })
            })
            .collect()
    }

    #[test]
    fn bundle_is_the_longest_distinct_prefix() {
        assert!(next_bundle(&[]).is_none());
        let mut queue: Vec<_> = (0..MAX_BUNDLE as u8 + 3)
            .map(|idx| pending(idx, 9000))
            .collect();
        let bundle = next_bundle(&queue).unwrap();
        assert_eq!(bundle.receivers().len(), MAX_BUNDLE);
        queue[2] = queue[0];
        assert_eq!(next_bundle(&queue).unwrap().receivers().len(), 2);
    }

    #[test]
    fn votes_only_for_a_prefix_of_the_queue() {
        let queue = [pending(1, 9000), pending(2, 8000), pending(3, 7000)];
        let info = |candidate: &[PendingWithdrawal]| {
            json!({ "slots": [{}, { "candidates": [
                { "bundle": "aa", "receivers": receivers(candidate) },
            ]}]})
        };
        // Not a multiple of the sweep interval
        let is_up = |candidate: &[PendingWithdrawal]| {
            let vote = vote(&info(candidate), 1, 5, &queue);
            assert!(vote["vote"] == "down" || vote["bundle"] == "aa");
            vote["vote"] == "up"
        };
        assert!(is_up(&queue));
        assert!(is_up(&queue[..2]));
        assert!(is_up(&[queue[1], queue[0]]));
        assert!(!is_up(&queue[1..]));
        assert!(!is_up(&[pending(1, 9001)]));
    }

    #[test]
    fn votes_for_proposals_that_are_not_candidates_yet() {
        let queue = [pending(1, 9000), pending(2, 8000), pending(3, 7000)];
        let id = |queue: &[PendingWithdrawal]| {
            const_hex::encode(next_bundle(queue).unwrap().id())
        };
        let info = |rivals: usize| {
            let rival = json!({
                "bundle": "aa",
                "receivers": receivers(&[pending(9, 1)]),
            });
            json!({ "slots": [{}, { "candidates": vec![rival; rivals] }] })
        };
        // Includes proposals from when the queue was shorter
        for (height, len) in [(3, 3), (4, 2), (5, 1), (6, 3)] {
            let vote = vote(&info(0), 1, height, &queue);
            assert_eq!(vote["vote"], "up");
            assert_eq!(vote["bundle"], id(&queue[..len]));
        }
        assert_eq!(vote(&info(0), 1, 3, &[])["vote"], "abstain");
        // Mostly vote against the candidates of others
        let votes = |rivals, queue: &[PendingWithdrawal]| {
            (0..12)
                .map(|height| vote(&info(rivals), 1, height, queue))
                .filter(|vote| vote["vote"] == "up")
                .map(|vote| vote["bundle"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            votes(1, &queue),
            [id(&queue), id(&queue[..2]), id(&queue[..1])]
        );
        assert!(votes(MAX_CANDIDATES, &queue).is_empty());
        assert!(votes(1, &[]).is_empty());
    }

    #[test]
    fn owed_withdrawals_are_not_bundled_again() {
        let twin = pending(1, 9000);
        let queue = vec![twin, twin, pending(2, 8000)];
        let info = json!({ "owed": [
            { "slot": 1, "receivers": receivers(&[twin]) },
            { "slot": 2, "receivers": receivers(&[pending(2, 8000)]) },
        ]});
        assert_eq!(unbundled(queue, &info, 1), vec![twin, pending(2, 8000)]);
    }
}
