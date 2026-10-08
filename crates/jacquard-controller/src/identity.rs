//! Who is calling (DESIGN.md §15): agents have no tokens; the controller
//! maps the connection's source address to a fleet machine.
//!
//! - [`Tailscale`]: asks tailscaled (`WhoIs`), the production provider.
//! - [`Allowlist`]: a static source-IP → machine map, for networks without
//!   a tailnet (the NixOS VM test).

use std::fmt;
use std::net::{IpAddr, SocketAddr};

use indexmap::IndexMap;
use jacquard_tailscale::LocalApi;

/// Maps a peer to the fleet machine it is.
pub trait Identify: Send + Sync + fmt::Debug {
    /// The machine at `peer`; `Ok(None)` if it isn't one.
    fn machine(&self, peer: SocketAddr) -> Result<Option<String>, String>;

    /// The tailnet login that owns the node at `peer` (people reaching the
    /// API directly; through `tailscale serve` the login comes in a
    /// header instead).
    fn user(&self, _peer: SocketAddr) -> Result<Option<String>, String> {
        Ok(None)
    }
}

/// A fixed source-IP → machine map.
#[derive(Debug, Clone, Default)]
pub struct Allowlist(IndexMap<IpAddr, String>);

impl Allowlist {
    /// Parse `machine=ip` entries.
    pub fn parse<S: AsRef<str>>(entries: &[S]) -> Result<Self, String> {
        let mut map = IndexMap::new();
        for e in entries {
            let e = e.as_ref();
            let (machine, ip) = e
                .split_once('=')
                .ok_or_else(|| format!("expected machine=ip, got {e:?}"))?;
            let ip: IpAddr = ip
                .parse()
                .map_err(|err| format!("{e:?}: bad address: {err}"))?;
            if machine.is_empty() {
                return Err(format!("{e:?}: empty machine name"));
            }
            map.insert(ip.to_canonical(), machine.to_owned());
        }
        Ok(Self(map))
    }
}

impl Identify for Allowlist {
    fn machine(&self, peer: SocketAddr) -> Result<Option<String>, String> {
        Ok(self.0.get(&peer.ip().to_canonical()).cloned())
    }
}

/// Identifies peers with tailscaled's LocalAPI `WhoIs`.
#[derive(Debug, Clone, Default)]
pub struct Tailscale(pub LocalApi);

impl Identify for Tailscale {
    fn machine(&self, peer: SocketAddr) -> Result<Option<String>, String> {
        match self.0.whois(peer) {
            Ok(p) => Ok(Some(p.machine)),
            // tailscaled doesn't know the address: not a tailnet peer.
            Err(jacquard_tailscale::Error::Status { status: 404, .. }) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    fn user(&self, peer: SocketAddr) -> Result<Option<String>, String> {
        match self.0.whois(peer) {
            // Tagged nodes are servers, not people.
            Ok(p) if p.tags.is_empty() => Ok(p.user),
            Ok(_) | Err(jacquard_tailscale::Error::Status { status: 404, .. }) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_maps_source_ips() {
        let a = Allowlist::parse(&["box=192.168.1.2", "mac=fd00::2"]).unwrap();
        let at = |s: &str| a.machine(s.parse().unwrap()).unwrap();
        assert_eq!(at("192.168.1.2:4000").as_deref(), Some("box"));
        // IPv4-mapped IPv6 (a dual-stack listener) is the same peer.
        assert_eq!(at("[::ffff:192.168.1.2]:4000").as_deref(), Some("box"));
        assert_eq!(at("[fd00::2]:1").as_deref(), Some("mac"));
        assert_eq!(at("192.168.1.3:4000"), None);
        assert!(Allowlist::parse(&["box"]).is_err());
        assert!(Allowlist::parse(&["box=nope"]).is_err());
        assert!(Allowlist::parse(&["=1.2.3.4"]).is_err());
    }
}
