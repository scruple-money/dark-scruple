//! Withdrawal bundles.
//!
//! Scruple pays withdrawals in bundles of up to [`MAX_BUNDLE`] receivers, and
//! scruple miners vote on them. This chain has a single bundle at any time,
//! which is part of its state. The first withdrawal opens it, and each of the
//! blocks in the following window can add at most one more. Once the window is
//! over, or the bundle is full, it remains the same until scruple pays it.
//! Blocks cannot include withdrawals in the meantime, so they wait in the
//! mempool, where they compete for the next bundle with their fees.
//!
//! Anyone can propose the bundle by paying scruple's proposal bond, which is
//! returned alongside the bundle if the proposal has a refund key.
//!
//! Scruple miners only sweep a proposal, which makes it a candidate, while
//! they vote for that very bundle. So vote for ours whether it is a candidate
//! or not. That is a vote against all others.

use scruple::{
    drivechain::{Bundle, MAX_BUNDLE},
    types::Output,
};
use serde_json::{Value, json};

use crate::types::{PendingWithdrawal, Withdrawal};

/// The scruple output that pays a withdrawal
fn output(pending: &PendingWithdrawal) -> Output {
    let Withdrawal { receiver, payout } = pending.withdrawal;
    Output::new(receiver.version, receiver.hash, payout.to_grains())
}

/// How many of the pending withdrawals the next bundle should pay: as many as
/// possible, oldest first. The receivers of a bundle are distinct, so it ends
/// before a withdrawal that is identical to an earlier one.
pub fn pick(pending: &[PendingWithdrawal]) -> usize {
    let outputs: Vec<_> = pending.iter().take(MAX_BUNDLE).map(output).collect();
    (0..outputs.len())
        .find(|idx| outputs[..*idx].contains(&outputs[*idx]))
        .unwrap_or(outputs.len())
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

/// The bundle that scruple should approve, if any. `withdrawals` is the
/// current bundle of this chain, and `info` is scruple's `drivechain_info`.
///
/// `None` if scruple approved it already, but has not paid it yet. Approving
/// it again would pay it twice.
pub fn to_approve(
    withdrawals: &[PendingWithdrawal],
    info: &Value,
    slot: u8,
) -> Option<Bundle> {
    let bundle = Bundle::new(withdrawals.iter().map(output).collect())?;
    let is_owed = info["owed"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|owed| owed["slot"].as_u64() == Some(slot.into()))
        .filter_map(parse_receivers)
        .flatten()
        .any(|owed| bundle.receivers().contains(&owed));
    (!is_owed).then_some(bundle)
}

/// Our vote for a scruple block: up on our bundle. If there is none, then down
/// if there are any candidates, otherwise abstain.
/// `info` is scruple's `drivechain_info`.
pub fn vote(info: &Value, slot: u8, to_approve: Option<&Bundle>) -> Value {
    let has_candidates = info["slots"][usize::from(slot)]["candidates"]
        .as_array()
        .is_some_and(|candidates| !candidates.is_empty());
    match to_approve {
        Some(bundle) => json!({
            "slot": slot,
            "vote": "up",
            "bundle": const_hex::encode(bundle.id()),
        }),
        None if has_candidates => json!({ "slot": slot, "vote": "down" }),
        None => json!({ "slot": slot, "vote": "abstain" }),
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
    fn picks_the_longest_distinct_prefix() {
        assert_eq!(pick(&[]), 0);
        let mut queue: Vec<_> = (0..MAX_BUNDLE as u8 + 3)
            .map(|idx| pending(idx, 9000))
            .collect();
        assert_eq!(pick(&queue), MAX_BUNDLE);
        queue[2] = queue[0];
        assert_eq!(pick(&queue), 2);
    }

    #[test]
    fn votes_for_our_bundle_only() {
        let ours = [pending(1, 9000), pending(2, 8000)];
        let info = |candidates: Value| json!({ "slots": [{}, { "candidates": candidates }] });
        let none = info(json!([]));
        let rival = info(json!([{ "bundle": "aa" }]));
        let bundle = to_approve(&ours, &none, 1).unwrap();
        for info in [&none, &rival] {
            let vote = vote(info, 1, Some(&bundle));
            assert_eq!(vote["vote"], "up");
            assert_eq!(vote["bundle"], const_hex::encode(bundle.id()));
        }
        assert_eq!(vote(&none, 1, None)["vote"], "abstain");
        assert_eq!(vote(&rival, 1, None)["vote"], "down");
    }

    #[test]
    fn approved_bundle_is_not_approved_again() {
        let ours = [pending(1, 9000), pending(2, 8000)];
        let owed = |slot: u8, withdrawals| {
            json!({ "owed": [
                { "slot": slot, "receivers": receivers(withdrawals) },
            ]})
        };
        assert!(to_approve(&ours, &owed(1, &ours), 1).is_none());
        assert!(to_approve(&ours, &owed(1, &ours[1..]), 1).is_none());
        assert!(to_approve(&ours, &owed(2, &ours), 1).is_some());
        assert!(to_approve(&ours, &owed(1, &[pending(1, 1)]), 1).is_some());
        assert!(to_approve(&[], &json!({}), 1).is_none());
    }
}
