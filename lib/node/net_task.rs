//! Task to manage peers

use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    time::{Duration, Instant},
};

use error_fatality::Split;
use futures::{StreamExt as _, stream};
use tokio::task::JoinSet;

use crate::{
    net::{self, Net, PeerConnectionError, PeerConnectionInfo, PeerInfoRx},
    node::Error,
    types::net::{PeerAddress, ResolvedPeerAddress},
    util::ErrorChain,
};

/// Reconnect delays for one peer address, so that a connection that keeps
/// failing is retried less and less often instead of every 10s forever.
#[derive(Debug, Default)]
struct ReconnectBackoff {
    /// Reconnects in a row that did not stay up for [`Self::STABLE`]
    failures: u32,
    /// When the last reconnect was scheduled to happen
    last_dial: Option<Instant>,
}

impl ReconnectBackoff {
    const BASE: Duration = Duration::from_secs(10);
    const MAX: Duration = Duration::from_secs(10 * 60);
    /// A connection that stayed up at least this long resets the backoff
    const STABLE: Duration = Duration::from_secs(5 * 60);

    /// Delay before the next reconnect: [`Self::BASE`], doubled for each
    /// failure in a row, capped at [`Self::MAX`], plus up to 25% jitter so
    /// that two peers do not keep retrying in step.
    fn next_delay<R>(&mut self, now: Instant, mut rng: R) -> Duration
    where
        R: rand::RngExt,
    {
        if self.last_dial.is_none_or(|last_dial| {
            now.saturating_duration_since(last_dial) >= Self::STABLE
        }) {
            self.failures = 0;
        }
        let factor = 1u32.checked_shl(self.failures).unwrap_or(u32::MAX);
        let delay = Self::BASE.saturating_mul(factor).min(Self::MAX);
        let jitter = rng.random_range(0f64..=0.25);
        let delay = delay.mul_f64(1.0 + jitter);
        self.failures = self.failures.saturating_add(1);
        self.last_dial = Some(now + delay);
        delay
    }
}

struct NetTask {
    net: Net,
    /// Backoff state for peers that this node dialed
    reconnect_backoff: HashMap<PeerAddress, ReconnectBackoff>,
    /// Peers to reconnect to, once each task completes
    reconnects: JoinSet<ResolvedPeerAddress>,
}

impl NetTask {
    fn handle_connection_error(
        &mut self,
        addr: SocketAddr,
        err: PeerConnectionError,
        resolved_peer_addr: ResolvedPeerAddress,
    ) -> Result<(), Error> {
        const RECONNECT_DELAY: Duration = Duration::from_secs(10);
        tracing::error!(
            %addr,
            "Peer connection error: {:#}",
            ErrorChain::new(&err),
        );
        let conn_info =
            self.net.try_with_active_peer_connection(addr, |handle| {
                (handle.received_msg_successfully(), handle.is_outbound())
            });
        let () = self.net.remove_active_peer(addr);
        let may_reconnect = err.may_reconnect();
        // An invalid block or a disconnected peer must not stop this node,
        // but a broken database must
        if let Ok(fatal) = err.into_fatal() {
            return Err(fatal.into());
        }
        let Some((received_msg_successfully, outbound)) = conn_info else {
            return Ok(());
        };
        // Leave reconnecting to the side that dialed. The address of an
        // inbound peer is its source address; dialing it back collides with
        // the peer's own reconnect, and would save the address to known peers.
        if !outbound {
            tracing::debug!(
                %addr,
                "inbound peer disconnected, not reconnecting"
            );
            return Ok(());
        }
        let (delay, resolved_peer_addr) =
            if received_msg_successfully && may_reconnect {
                let delay = self
                    .reconnect_backoff
                    .entry(resolved_peer_addr.as_peer_address().to_owned())
                    .or_default()
                    .next_delay(Instant::now(), rand::rng());
                (delay, resolved_peer_addr)
            } else if let (_, Some(resolved_peer_addr)) =
                resolved_peer_addr.pop_first_ip_addr()
            {
                // Try the next address of the same domain
                (RECONNECT_DELAY, resolved_peer_addr)
            } else {
                return Ok(());
            };
        tracing::info!(%addr, ?delay, "reconnecting to peer after delay");
        self.reconnects.spawn(async move {
            tokio::time::sleep(delay).await;
            resolved_peer_addr
        });
        Ok(())
    }

    fn handle_peer_info(
        &mut self,
        addr: SocketAddr,
        info: Option<PeerConnectionInfo>,
    ) -> Result<(), Error> {
        match info {
            None => {
                tracing::warn!(%addr, "Connection to peer closed");
                let () = self.net.remove_active_peer(addr);
                Ok(())
            }
            Some(PeerConnectionInfo::Error {
                err,
                resolved_peer_addr,
            }) => self.handle_connection_error(addr, err, resolved_peer_addr),
            Some(PeerConnectionInfo::NewTransaction(transaction)) => {
                let () =
                    self.net.push_tx(HashSet::from_iter([addr]), &transaction);
                Ok(())
            }
        }
    }

    fn reconnect(&self, resolved_peer_addr: ResolvedPeerAddress) {
        let peer_address = resolved_peer_addr.as_peer_address().to_owned();
        if let Err(err) = self.net.connect_peer(resolved_peer_addr) {
            tracing::error!(
                %peer_address,
                "Failed to connect to peer: {:#}",
                ErrorChain::new(&err)
            )
        }
    }
}

pub(in crate::node) async fn run(
    net: Net,
    mut peer_info_rx: PeerInfoRx,
) -> Result<(), Error> {
    // Accepting a connection can be interrupted at any await point, so it must
    // not be started anew each time that something else happens
    let mut accepted = Box::pin(stream::unfold(net.clone(), |net| async {
        let res = net.accept_incoming().await;
        Some((res, net))
    }));
    let mut task = NetTask {
        net,
        reconnect_backoff: HashMap::new(),
        reconnects: JoinSet::new(),
    };
    loop {
        tokio::select! {
            Some(res) = accepted.next() => {
                // Another connection can be accepted after a non-fatal error
                match res.map_err(Split::split) {
                    Ok(Some(addr)) => {
                        tracing::trace!(%addr, "accepted new connection");
                    }
                    Ok(None) => (),
                    Err(Ok(err)) => tracing::warn!(
                        "failed to accept connection: {:#}",
                        ErrorChain::new(&err)
                    ),
                    Err(Err(err)) => {
                        return Err(net::Error::from(err).into());
                    }
                }
            }
            info = peer_info_rx.next() => {
                let Some((addr, info)) = info else {
                    return Err(Error::PeerInfoRxClosed);
                };
                let () = task.handle_peer_info(addr, info)?;
            }
            Some(resolved_peer_addr) = task.reconnects.join_next() => {
                task.reconnect(resolved_peer_addr?);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_backoff_grows_and_resets() {
        let mut backoff = ReconnectBackoff::default();
        let mut now = Instant::now();
        let first = backoff.next_delay(now, rand::rng());
        assert!(first >= ReconnectBackoff::BASE);
        for _ in 0..40 {
            let delay = backoff.next_delay(now, rand::rng());
            assert!(delay <= ReconnectBackoff::MAX.mul_f64(1.25));
            now += delay;
        }
        let capped = backoff.next_delay(now, rand::rng());
        assert!(capped >= ReconnectBackoff::MAX);
        now += capped + ReconnectBackoff::STABLE;
        let reset = backoff.next_delay(now, rand::rng());
        assert!(reset <= ReconnectBackoff::BASE.mul_f64(1.25));
    }
}
