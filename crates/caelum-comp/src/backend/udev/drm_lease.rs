//! DRM leases (`wp_drm_lease_device_v1` v1, Smithay's `DrmLeaseState`), as
//! KWin's DRM backend offers them: a connector whose `non-desktop`
//! property is set (a VR headset) is not lit as an output but offered for
//! lease; a lease takes the connector, a free CRTC that can drive it and
//! that CRTC's primary plane. Xwayland binds it for X11 clients' RandR
//! leases (SteamVR). While the session is paused the offers are withdrawn
//! and the leases revoked (Smithay's `suspend`), and made again on resume.

use std::collections::HashSet;

use smithay::backend::drm::DrmNode;
use smithay::delegate_drm_lease;
use smithay::reexports::drm::control::{Device as ControlDevice, connector, crtc};
use smithay::wayland::drm_lease::{
    DrmLease, DrmLeaseBuilder, DrmLeaseHandler, DrmLeaseRequest, DrmLeaseState, LeaseRejected,
};

use super::Udev;
use crate::backend::{Imp, kms};
use crate::state::State;

/// The lease state in the udev backend.
#[derive(Default)]
pub struct Leases {
    state: Option<DrmLeaseState>,
    active: Vec<DrmLease>,
    /// The connectors offered.
    offered: Vec<connector::Handle>,
}

impl Leases {
    /// Creates the global for the card at `node`.
    pub fn init(&mut self, dh: &smithay::reexports::wayland_server::DisplayHandle, node: &DrmNode) {
        match DrmLeaseState::new::<State>(dh, node) {
            Ok(s) => self.state = Some(s),
            Err(e) => tracing::warn!("no DRM leases: {e}"),
        }
    }

    /// The CRTCs leased out, which the desktop must not take.
    pub fn crtcs(&self) -> impl Iterator<Item = crtc::Handle> + '_ {
        self.active.iter().flat_map(|l| l.crtcs().copied())
    }

    /// Offers the connected non-desktop connectors (`name` gives a
    /// connector's name and description) and withdraws those gone.
    pub fn offer(
        &mut self,
        connected: &[connector::Info],
        name: impl Fn(&connector::Info) -> (String, String),
    ) {
        let Some(state) = &mut self.state else {
            return;
        };
        self.offered.retain(|h| {
            let here = connected.iter().any(|c| c.handle() == *h);
            if !here {
                state.withdraw_connector(*h);
            }
            here
        });
        for info in connected {
            if !self.offered.contains(&info.handle()) {
                let (n, d) = name(info);
                tracing::info!(connector = n, "offering a non-desktop output for lease");
                state.add_connector::<State>(info.handle(), n, d);
                self.offered.push(info.handle());
            }
        }
    }

    pub fn suspend(&mut self) {
        if let Some(s) = &mut self.state {
            s.suspend();
        }
    }

    pub fn resume(&mut self) {
        if let Some(s) = &mut self.state {
            s.resume::<State>();
        }
    }

    /// The card went: its leases end (dropping one revokes it), its offers
    /// are withdrawn and its global hidden from clients. Withdrawing each
    /// offer also drops Smithay's records of the leases on it, which hold
    /// copies of the card's fd: with them gone the card can go back to
    /// logind (`udev::release`). The state is returned to be kept
    /// (`Udev::retired_leases`): Smithay asks for it whenever a client
    /// object of the card is used, and dropping it would not remove the
    /// global.
    pub fn retire(&mut self) -> Option<DrmLeaseState> {
        self.active.clear();
        let offered = std::mem::take(&mut self.offered);
        let mut state = self.state.take()?;
        for connector in offered {
            state.withdraw_connector(connector);
        }
        state.suspend();
        state.disable_global::<State>();
        Some(state)
    }
}

/// Whether the connector is for something other than the desktop (its
/// `non-desktop` property).
pub fn non_desktop(dev: &impl ControlDevice, conn: connector::Handle) -> bool {
    let Ok(props) = dev.get_properties(conn) else {
        return false;
    };
    let (ids, values) = props.as_props_and_values();
    ids.iter().zip(values).any(|(id, v)| {
        *v != 0
            && dev
                .get_property(*id)
                .is_ok_and(|p| p.name().to_bytes() == b"non-desktop")
    })
}

fn udev(state: &mut State) -> &mut Udev {
    match &mut state.backend.imp {
        Imp::Udev(u) => u,
        _ => unreachable!("the lease global exists only on the udev backend"),
    }
}

/// Where the lease state of `node` lives.
#[derive(Debug, PartialEq, Eq)]
enum Home {
    /// The card at this index (`cards`) is driven and has it.
    Card(usize),
    /// Kept when the card went (`retired`).
    Retired(usize),
}

/// Finds the lease state of `node`, given each card's node when it has a
/// lease state and the nodes of the retired states: the card's while it is
/// driven, else the one kept when it went. A node with neither cannot be
/// named by a client object; any state serves then, so nothing panics.
fn lease_home<N: PartialEq>(cards: &[Option<N>], retired: &[N], node: &N) -> Option<Home> {
    cards
        .iter()
        .position(|c| c.as_ref() == Some(node))
        .map(Home::Card)
        .or_else(|| retired.iter().position(|r| r == node).map(Home::Retired))
        .or_else(|| cards.iter().position(Option::is_some).map(Home::Card))
        .or_else(|| (!retired.is_empty()).then_some(Home::Retired(0)))
}

impl DrmLeaseHandler for State {
    fn drm_lease_state(&mut self, node: DrmNode) -> &mut DrmLeaseState {
        let u = udev(self);
        let cards: Vec<Option<DrmNode>> = u
            .cards
            .iter()
            .map(|c| c.leases.state.as_ref().map(|_| c.node))
            .collect();
        let retired: Vec<DrmNode> = u.retired_leases.iter().map(DrmLeaseState::node).collect();
        match lease_home(&cards, &retired, &node) {
            Some(Home::Card(i)) => u.cards[i]
                .leases
                .state
                .as_mut()
                .expect("lease_home picks cards with a state"),
            Some(Home::Retired(i)) => &mut u.retired_leases[i],
            // Every lease global is made with its state, and a state is
            // only ever dropped for a newer one of the same node.
            None => unreachable!("a lease object exists only while a lease state does"),
        }
    }

    fn lease_request(
        &mut self,
        node: DrmNode,
        request: DrmLeaseRequest,
    ) -> Result<DrmLeaseBuilder, LeaseRejected> {
        let u = udev(self);
        let mut used: HashSet<crtc::Handle> = u
            .surfaces
            .iter()
            .filter(|s| s.card == node)
            .map(|s| s.crtc)
            .collect();
        let card = u.card(node).ok_or_else(LeaseRejected::default)?;
        let dev = card.manager.device();
        let res = dev.resource_handles().map_err(LeaseRejected::with_cause)?;
        used.extend(card.leases.crtcs());
        let mut builder = DrmLeaseBuilder::new(dev);
        for conn in request.connectors {
            if !card.leases.offered.contains(&conn) {
                return Err(LeaseRejected::default());
            }
            let info = dev
                .get_connector(conn, false)
                .map_err(LeaseRejected::with_cause)?;
            let crtc =
                kms::pick_crtc(dev, &res, &info, &used).ok_or_else(LeaseRejected::default)?;
            let planes = dev.planes(&crtc).map_err(LeaseRejected::with_cause)?;
            let (plane, claim) = planes
                .primary
                .iter()
                .find_map(|p| dev.claim_plane(p.handle, crtc).map(|c| (p.handle, c)))
                .ok_or_else(LeaseRejected::default)?;
            used.insert(crtc);
            builder.add_connector(conn);
            builder.add_crtc(crtc);
            builder.add_plane(plane, claim);
        }
        Ok(builder)
    }

    fn new_active_lease(&mut self, node: DrmNode, lease: DrmLease) {
        match udev(self).card_mut(node) {
            Some(card) => {
                tracing::info!(id = lease.id(), "DRM lease granted");
                card.leases.active.push(lease);
            }
            // Dropping the lease revokes it.
            None => tracing::info!(id = lease.id(), "DRM lease for a card that went: revoked"),
        }
    }

    fn lease_destroyed(&mut self, node: DrmNode, lease_id: u32) {
        tracing::info!(id = lease_id, "DRM lease ended");
        // The card may have gone with its leases.
        if let Some(card) = udev(self).card_mut(node) {
            card.leases.active.retain(|l| l.id() != lease_id);
        }
    }
}

delegate_drm_lease!(State);

#[cfg(test)]
mod tests {
    use super::*;

    /// A client object of a card that went (a connector or lease being
    /// destroyed, a bind racing the global's removal) still finds a lease
    /// state, the card's own while it is driven again, and no lookup
    /// panics.
    #[test]
    fn lease_states_outlive_their_cards() {
        // card1 driven with leases, card2 driven without (init failed).
        assert_eq!(lease_home(&[Some(1), None], &[], &1), Some(Home::Card(0)));
        // card1 went: its retired state answers.
        assert_eq!(lease_home(&[None], &[1], &1), Some(Home::Retired(0)));
        // card1 is driven again: its new state wins over the retired one.
        assert_eq!(lease_home(&[Some(1)], &[1], &1), Some(Home::Card(0)));
        // A node never seen: any state serves.
        assert_eq!(lease_home(&[None, Some(3)], &[], &9), Some(Home::Card(1)));
        assert_eq!(lease_home(&[None], &[4], &9), Some(Home::Retired(0)));
        assert_eq!(lease_home::<u32>(&[None], &[], &9), None);
    }
}
