//! Network-scoped provider discovery and publication of locally committed headers.
use anyhow::Result;
use libp2p::{StreamProtocol, gossipsub, identify, identity, kad, swarm::NetworkBehaviour};
use prost::Message;

use super::HeaderWire;

#[expect(
    unreachable_code,
    reason = "the libp2p NetworkBehaviour derive maps events from uninhabited handler variants"
)]
mod composed {
    use super::{NetworkBehaviour, gossipsub, identify, kad};
    #[derive(NetworkBehaviour)]
    pub(crate) struct Behaviour {
        // Reject blocked connections before stateful behaviours observe establishment.
        pub(crate) gate:
            libp2p::allow_block_list::Behaviour<libp2p::allow_block_list::BlockedPeers>,
        pub(crate) limits: libp2p::connection_limits::Behaviour,
        pub(crate) port_mapping:
            libp2p::swarm::behaviour::toggle::Toggle<libp2p::upnp::tokio::Behaviour>,
        pub(crate) autonat: libp2p_autonat::Behaviour,
        pub(crate) protected: super::super::protected::Protected,
        pub(crate) streams:
            libp2p::swarm::behaviour::toggle::Toggle<super::super::inbound::Inbound>,
        pub(crate) negotiated: libp2p_stream::Behaviour,
        pub(crate) identify: identify::Behaviour,
        pub(crate) dht: kad::Behaviour<kad::store::MemoryStore>,
        pub(crate) gossip: gossipsub::Behaviour,
    }
}

pub(super) use composed::{Behaviour, BehaviourEvent};

pub(super) fn header_topic(network: &str) -> gossipsub::IdentTopic {
    gossipsub::IdentTopic::new(format!("/{network}/header-sub/v0.0.1"))
}

/// The libp2p identify agent: `celestia-rs/<network>/<bridge|light>/<version>`.
///
/// Follows Go celestia-node's `celestia-node/<network>/<type>/<version>/<commit>`
/// so DA-network crawlers can tell this node from Go and other rust-libp2p peers.
/// No Go peer behaviour reads the agent; go-libp2p identify only records it.
pub(super) fn agent_version(network: &str, mode: kad::Mode) -> String {
    let role = match mode {
        kad::Mode::Server => "bridge",
        kad::Mode::Client => "light",
    };
    format!(
        "celestia-rs/{network}/{role}/{}",
        crate::version::SOFTWARE_VERSION
    )
}

// Go RoutingDiscovery uses the SHA2-256 multihash of the topic as the provider key.
pub(super) fn provider_key() -> kad::RecordKey {
    let mut key = vec![0x12, 32];
    key.extend_from_slice(&hash::sha256(b"/full/v0.1.0"));
    kad::RecordKey::new(&key)
}

// celestia-node's bridge connection manager trims above 1000 connections
// (`nodebuilder/p2p/misc.go` `defaultConnManagerConfig`: low 800, high
// 1000). The hard caps sit above that watermark, so they bound a flood
// without refusing peers a Go bridge serves.
const PENDING_INCOMING_MAX: u32 = 256;
const PENDING_OUTGOING_MAX: u32 = 128;
const ESTABLISHED_INCOMING_MAX: u32 = 1200;
const ESTABLISHED_OUTGOING_MAX: u32 = 400;
const ESTABLISHED_MAX: u32 = 1400;
/// libp2p's default resource manager allows 8 connections per peer.
const ESTABLISHED_PER_PEER_MAX: u32 = 8;

/// Hard connection caps, enforced before DA protocol handlers allocate
/// stream state.
fn connection_limits() -> libp2p::connection_limits::ConnectionLimits {
    libp2p::connection_limits::ConnectionLimits::default()
        .with_max_pending_incoming(Some(PENDING_INCOMING_MAX))
        .with_max_pending_outgoing(Some(PENDING_OUTGOING_MAX))
        .with_max_established_incoming(Some(ESTABLISHED_INCOMING_MAX))
        .with_max_established_outgoing(Some(ESTABLISHED_OUTGOING_MAX))
        .with_max_established(Some(ESTABLISHED_MAX))
        .with_max_established_per_peer(Some(ESTABLISHED_PER_PEER_MAX))
}

impl Behaviour {
    pub(super) fn new(
        key: &identity::Keypair,
        network: &str,
        mode: kad::Mode,
        listeners: &[libp2p::Multiaddr],
    ) -> Result<Self> {
        let id = key.public().to_peer_id();
        let protocol = StreamProtocol::try_from_owned(format!("/celestia/{network}/kad/1.0.0"))?;
        let mut dht = kad::Behaviour::with_config(
            id,
            kad::store::MemoryStore::new(id),
            kad::Config::new(protocol),
        );
        dht.set_mode(Some(mode));
        let streams = if mode == kad::Mode::Server {
            dht.start_providing(provider_key())?;
            Some(super::inbound::Inbound::new(network)?)
        } else {
            None
        };
        let mut cfg = gossipsub::ConfigBuilder::default();
        // This bridge publishes its own verified commits. Hold received gossip for validation.
        cfg.validate_messages().message_id_fn(|message| {
            let id = HeaderWire::decode(message.data.as_slice())
                .ok()
                .and_then(|h| h.commit?.block_id)
                .and_then(|id| ctypes::BlockId::from_proto(&id).ok())
                .map_or_else(
                    || hash::sha256(&message.data).to_vec(),
                    |id| id.to_string().into_bytes(),
                );
            gossipsub::MessageId::from(id)
        });
        let mut gossip = gossipsub::Behaviour::new(
            gossipsub::MessageAuthenticity::Signed(key.clone()),
            cfg.build()?,
        )
        .map_err(anyhow::Error::msg)?;
        gossip.subscribe(&header_topic(network))?;
        // The gateway can only map IPv4 listeners. Avoid IGD discovery for
        // loopback fixtures and for nodes with no inbound listeners.
        let map_ports = listeners.iter().any(|addr| {
            matches!(addr.iter().next(),
            Some(libp2p::multiaddr::Protocol::Ip4(ip)) if ip.is_private() || ip.is_unspecified())
        });
        Ok(Self {
            port_mapping: map_ports
                .then(libp2p::upnp::tokio::Behaviour::default)
                .into(),
            autonat: libp2p_autonat::Behaviour::new(id, libp2p_autonat::Config::default()),
            protected: super::protected::Protected::default(),
            gate: libp2p::allow_block_list::Behaviour::default(),
            limits: libp2p::connection_limits::Behaviour::new(connection_limits()),
            streams: streams.into(),
            negotiated: libp2p_stream::Behaviour::new(),
            identify: identify::Behaviour::new(
                identify::Config::new("ipfs/0.1.0".to_owned(), key.public())
                    .with_agent_version(agent_version(network, mode))
                    .with_hide_listen_addrs(true),
            ),
            dht,
            gossip,
        })
    }
}

// celestia-node v0.36.0 and v0.36.0-mocha, nodebuilder/p2p/bootstrap.go.
fn release_peers(chain: &str) -> &'static [&'static str] {
    match chain {
        "celestia" => &[
            "/dnsaddr/da-bootstrapper-1.celestia-bootstrap.net/p2p/12D3KooWSqZaLcn5Guypo2mrHr297YPJnV8KMEMXNjs3qAS8msw8",
            "/dnsaddr/da-bootstrapper-2.celestia-bootstrap.net/p2p/12D3KooWQpuTFELgsUypqp9N4a1rKBccmrmQVY8Em9yhqppTJcXf",
            "/dnsaddr/boot.celestia.pops.one/p2p/12D3KooWBBzzGy5hAHUQVh2vBvL25CKwJ7wbmooPcz4amQhzJHJq",
            "/dnsaddr/celestia.qubelabs.io/p2p/12D3KooWAzucnC7yawvLbmVxv53ihhjbHFSVZCsPuuSzTg6A7wgx",
            "/dnsaddr/celestia-mainnet-boot.01node.com/p2p/12D3KooWJ77n9mC9xpKHeoEc49UkP4M5EixcPoKf5Xb1tsHo99P7",
        ],
        "mocha-5" => &[
            "/dns4/da-bootstrapper-1.celestia-mocha.com/tcp/2121/p2p/12D3KooWPHgLgPTtPjuKtZjXbZRiUSVMvFpqek8T1we93auG3uoK",
            "/dns4/da-bootstrapper-2.celestia-mocha.com/tcp/2121/p2p/12D3KooWRmUch5JsfLgkDrhEGu8rSCeTP2nJvGPygkqRUWfqiAJ4",
            "/dnsaddr/mocha-boot.pops.one/p2p/12D3KooWAj2P9akCYyzKUwmicvi1g6jxVE9Ld3tdmLqTque5NuZP",
            "/dnsaddr/celestia-mocha.qubelabs.io/p2p/12D3KooWQVmHy7JpfxpKZfLjvn12GjvMgKrWdsHkFbV2kKqQFBCG",
            "/dns4/celestia-mocha-boot.01node.com/tcp/2121/p2p/12D3KooWMCHtyp3Ld7tGJQavrbwmzbbevBxNqLxY28dYjHAwiwGV",
        ],
        _ => &[],
    }
}

pub(super) struct Peering {
    pub(super) bootstrap: std::collections::BTreeMap<libp2p::PeerId, Vec<libp2p::Multiaddr>>,
    pub(super) announce: Vec<libp2p::Multiaddr>,
    no_announce: Vec<libp2p::Multiaddr>,
}

impl Peering {
    pub(super) fn advertised(&self, address: &libp2p::Multiaddr) -> bool {
        self.announce.contains(address) || !self.no_announce.contains(address)
    }

    pub(super) fn listen_address(
        &self,
        swarm: &mut libp2p::Swarm<Behaviour>,
        address: &libp2p::Multiaddr,
    ) {
        if self.advertised(address) {
            swarm.add_external_address(address.clone());
        }
    }

    pub(super) fn expire_address(
        &self,
        swarm: &mut libp2p::Swarm<Behaviour>,
        address: &libp2p::Multiaddr,
    ) {
        if !self.announce.contains(address) && !swarm.listeners().any(|addr| addr == address) {
            swarm.remove_external_address(address);
        }
    }

    pub(super) fn new(
        chain: &str,
        override_peers: &[libp2p::Multiaddr],
        announce: Vec<libp2p::Multiaddr>,
        mut no_announce: Vec<libp2p::Multiaddr>,
    ) -> Result<Self> {
        let seeds = if override_peers.is_empty() {
            release_peers(chain)
                .iter()
                .map(|s| s.parse())
                .collect::<Result<Vec<_>, _>>()?
        } else {
            override_peers.to_vec()
        };
        let mut bootstrap = std::collections::BTreeMap::<_, Vec<_>>::new();
        for mut addr in seeds {
            let Some(libp2p::multiaddr::Protocol::P2p(id)) = addr.pop() else {
                anyhow::bail!("bootstrap address must end in /p2p/PEER_ID");
            };
            anyhow::ensure!(!addr.is_empty(), "bootstrap address needs a transport");
            bootstrap.entry(id).or_default().push(addr);
        }
        for addr in &announce {
            use libp2p::multiaddr::Protocol;
            let mut endpoint = addr.clone();
            let valid = match endpoint.pop() {
                Some(Protocol::Tcp(port)) => port != 0,
                Some(Protocol::Ws(_) | Protocol::Wss(_)) => {
                    let suffix = endpoint.pop();
                    let port = if suffix == Some(Protocol::Tls) {
                        endpoint.pop()
                    } else {
                        suffix
                    };
                    matches!(port, Some(Protocol::Tcp(port)) if port != 0)
                }
                #[cfg(any(feature = "da-webrtc", feature = "da-webtransport"))]
                Some(Protocol::Certhash(_)) => {
                    let kind = endpoint.pop();
                    #[cfg(feature = "da-webtransport")]
                    let kind = {
                        let mut next = kind;
                        while matches!(next, Some(Protocol::Certhash(_))) {
                            next = endpoint.pop();
                        }
                        next
                    };
                    match kind {
                        #[cfg(feature = "da-webrtc")]
                        Some(Protocol::WebRTCDirect) => {
                            matches!(endpoint.pop(), Some(Protocol::Udp(port)) if port != 0)
                        }
                        #[cfg(feature = "da-webtransport")]
                        Some(Protocol::WebTransport) => {
                            endpoint.pop() == Some(Protocol::QuicV1)
                                && matches!(endpoint.pop(), Some(Protocol::Udp(port)) if port != 0)
                        }
                        _ => false,
                    }
                }
                Some(Protocol::QuicV1) => {
                    matches!(endpoint.pop(), Some(Protocol::Udp(port)) if port != 0)
                }
                _ => false,
            };
            anyhow::ensure!(
                valid,
                "announced DA address needs a supported transport and a nonzero port"
            );
        }
        if no_announce.is_empty() {
            // Exact exclusions from nodebuilder/p2p.DefaultConfig on both release pins.
            for host in ["/ip4/0.0.0.0", "/ip4/127.0.0.1", "/ip6/::"] {
                for endpoint in [
                    "/udp/2121/quic-v1/webtransport",
                    "/udp/2121/quic-v1",
                    "/udp/2121/webrtc-direct",
                    "/tcp/2121",
                ] {
                    no_announce.push(format!("{host}{endpoint}").parse()?);
                }
            }
        }
        Ok(Self {
            bootstrap,
            announce,
            no_announce,
        })
    }

    pub(super) fn connect(&self, swarm: &mut libp2p::Swarm<Behaviour>) {
        for (peer, addrs) in &self.bootstrap {
            if !swarm.is_connected(peer) {
                for addr in addrs {
                    swarm.behaviour_mut().dht.add_address(peer, addr.clone());
                }
                let opts = libp2p::swarm::dial_opts::DialOpts::peer_id(*peer)
                    .addresses(addrs.clone())
                    .build();
                if let Err(error) = swarm.dial(opts) {
                    tracing::debug!(%peer, %error, "DA bootstrap dial deferred");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::agent_version;
    use crate::version::SOFTWARE_VERSION;

    #[test]
    fn connection_caps_admit_what_a_go_bridge_serves() {
        use super::{ESTABLISHED_INCOMING_MAX, ESTABLISHED_MAX, ESTABLISHED_OUTGOING_MAX};
        // celestia-node `defaultConnManagerConfig(node.Bridge).High`.
        const GO_BRIDGE_HIGH_WATER: u32 = 1000;
        const { assert!(ESTABLISHED_INCOMING_MAX > GO_BRIDGE_HIGH_WATER) };
        const { assert!(ESTABLISHED_MAX >= ESTABLISHED_INCOMING_MAX) };
        const { assert!(ESTABLISHED_MAX >= ESTABLISHED_OUTGOING_MAX) };
        let _ = super::connection_limits();
    }

    #[test]
    fn identify_agent_names_rust_implementation_network_and_role() {
        assert_eq!(
            agent_version("celestia", libp2p::kad::Mode::Server),
            format!("celestia-rs/celestia/bridge/{SOFTWARE_VERSION}")
        );
        assert_eq!(
            agent_version("mocha-4", libp2p::kad::Mode::Client),
            format!("celestia-rs/mocha-4/light/{SOFTWARE_VERSION}")
        );
    }
}
