//! Inbound go-header exchange and SHREX over negotiated libp2p streams.
mod admin;
mod admission;
mod bandwidth;
mod connections;
mod negotiation;
mod resources;
mod security;
#[cfg(feature = "da-webrtc")]
mod webrtc;
mod websocket;
#[cfg(feature = "da-webtransport")]
mod webtransport;
pub(crate) use admin::Control;
mod flood;
mod inbound;
mod nat_pmp;
mod network;
mod pace;
mod ping;
mod protected;

use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use futures::{AsyncReadExt, AsyncWriteExt, StreamExt as _};
use libp2p::Transport as _;
use libp2p::{Multiaddr, Stream, SwarmBuilder, identity, swarm::SwarmEvent, tcp};
use prost::Message;
use tokio::sync::{Semaphore, oneshot};

use self::admission::{Admission, Admissions};
use super::{Bridge, Committed, HeaderWire, Server, index};

struct PeerIdentity {
    key: identity::Keypair,
    #[cfg(feature = "da-webtransport")]
    directory: std::path::PathBuf,
    #[cfg(feature = "da-webrtc")]
    certificate: Option<libp2p_webrtc::tokio::Certificate>,
}

impl PeerIdentity {
    fn load(path: &Path, listeners: &[Multiaddr]) -> Result<Self> {
        #[cfg(not(feature = "da-webrtc"))]
        let _ = listeners;
        let key = identity(path)?;
        #[cfg(feature = "da-webrtc")]
        let certificate = webrtc::for_listeners(path, listeners)?;
        Ok(Self {
            key,
            #[cfg(feature = "da-webtransport")]
            directory: path
                .parent()
                .context("missing DA identity directory")?
                .to_owned(),
            #[cfg(feature = "da-webrtc")]
            certificate,
        })
    }
}

fn identity(path: &Path) -> Result<identity::Keypair> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(identity::Keypair::from_protobuf_encoding(&bytes)?),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let key = identity::Keypair::generate_ed25519();
            match keyring::private_file::create(path, &key.to_protobuf_encoding()?) {
                Ok(()) => Ok(key),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    let bytes = std::fs::read(path)?;
                    Ok(identity::Keypair::from_protobuf_encoding(&bytes)?)
                }
                Err(e) => Err(e.into()),
            }
        }
        Err(e) => Err(e.into()),
    }
}

// Reopening keeps the peer ID. An unreadable identity must never trigger rotation.
#[test]
fn peer_identity_survives_restart_and_rejects_corruption() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("da_peer.key");
    let first = identity(&path)?.public();
    assert_eq!(identity(&path)?.public(), first);
    std::fs::write(&path, b"invalid")?;
    assert!(identity(&path).is_err());
    assert_eq!(std::fs::read(&path)?, b"invalid");
    Ok(())
}

pub(crate) struct Serving {
    bridge: Arc<Bridge>,
    large_responses: Semaphore,
    metrics: Option<Arc<crate::metrics::Metrics>>,
}

impl Serving {
    pub(crate) fn new(
        index: Arc<index::Store>,
        metrics: Option<Arc<crate::metrics::Metrics>>,
    ) -> Self {
        Self {
            bridge: Arc::new(Bridge {
                #[cfg(feature = "da-fibre")]
                fibre: None,
                app: None,
                peer_control: None,
                wallet: None,
                waiters: Arc::new(Semaphore::new(32)),
                index,
                worker: Arc::new(Semaphore::new(MAX_WORKERS)),
            }),
            // Preserve the previous bound on resident square responses
            // without keeping a reconstruction worker during network I/O.
            large_responses: Semaphore::new(MAX_WORKERS),
            metrics,
        }
    }

    fn accept(
        self: &Arc<Self>,
        admissions: &mut Admissions,
        peer: libp2p::PeerId,
        inbound::Accepted { kind, mut stream }: inbound::Accepted,
    ) {
        let Some(admission) = admissions.try_acquire(peer) else {
            self.record(kind, "busy");
            return;
        };
        let serving = self.clone();
        tokio::spawn(async move {
            let outcome = match serving.serve(&admission, kind, &mut stream).await {
                Ok(outcome) => outcome,
                Err(error) => {
                    tracing::debug!(%peer, %error, "DA stream ended");
                    "error"
                }
            };
            serving.record(kind, outcome);
        });
    }

    async fn serve(
        &self,
        admission: &Admission,
        kind: Kind,
        stream: &mut Stream,
    ) -> Result<&'static str> {
        let request = tokio::time::timeout(TIMEOUT, Query::read(kind, stream)).await??;
        let _responses = if matches!(kind, Kind::Eds | Kind::Range | Kind::Namespace) {
            let permits = async {
                let peer = admission.large_response().acquire().await?;
                Ok::<_, tokio::sync::AcquireError>((peer, self.large_responses.acquire().await?))
            };
            let Ok(Ok(permits)) = tokio::time::timeout(TIMEOUT, permits).await else {
                return Ok("busy");
            };
            Some(permits)
        } else {
            None
        };
        let bridge = self.bridge.clone();
        let Ok(Ok(worker)) =
            tokio::time::timeout(TIMEOUT, bridge.worker.clone().acquire_owned()).await
        else {
            return Ok("busy");
        };
        let reply = tokio::task::spawn_blocking(move || {
            let _worker = worker;
            request.prepare(&bridge)
        })
        .await??;
        let found = reply.send(stream).await?;
        Ok(if found { "served" } else { "not_found" })
    }

    fn record(&self, kind: Kind, outcome: &str) {
        if let Some(metrics) = &self.metrics {
            let protocol = match kind {
                Kind::Header => "header",
                Kind::Namespace => "namespace",
                Kind::Eds => "eds",
                Kind::Row => "row",
                Kind::Sample => "sample",
                Kind::Range => "range",
            };
            metrics.add(
                "da_stream_requests_total",
                &format!("protocol=\"{protocol}\",outcome=\"{outcome}\""),
                1.0,
            );
        }
    }
}

pub(crate) fn start(
    listen: Vec<Multiaddr>,
    home: &Path,
    network: &str,
    serving: Serving,
    bootstrap: &[Multiaddr],
    announce: Vec<Multiaddr>,
    no_announce: Vec<Multiaddr>,
) -> Result<(Server, Control)> {
    let peers = network::Peering::new(network, bootstrap, announce, no_announce)?;
    let key = PeerIdentity::load(&home.join("config/da_peer.key"), &listen)?;
    let net = network.to_owned();
    let (stop, stopped) = oneshot::channel();
    let (ready, started) = mpsc::sync_channel(1);
    let (control, requests) = admin::Control::channel();
    let blocklist = admin::Blocklist::open(home)?;
    let thread = std::thread::Builder::new()
        .name("da-peer".into())
        .spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(anyhow::Error::from)
                .and_then(|rt| {
                    rt.block_on(run(
                        key,
                        listen,
                        &net,
                        serving,
                        stopped,
                        &ready,
                        (peers, requests, blocklist),
                    ))
                });
            if let Err(e) = result {
                let _ = ready.try_send(Err(e.to_string()));
                tracing::error!(error=%e,"DA peer stopped");
            }
        })?;
    let server = Server {
        stop: Some(stop),
        thread: Some(thread),
    };
    started
        .recv_timeout(Duration::from_secs(10))?
        .map_err(anyhow::Error::msg)?;
    Ok((server, control))
}

fn observed_swarm(
    identity: PeerIdentity,
    behaviour: network::Behaviour,
    connections: &connections::Connections,
) -> Result<libp2p::Swarm<network::Behaviour>> {
    use libp2p::core::muxing::StreamMuxerBox;

    let key = identity.key;
    let security = security::Config::new(&key)?;
    let tcp_security = security.clone();
    let tcp_observed = connections.clone();
    let tcp = tcp::tokio::Transport::new(tcp::Config::default().nodelay(true)).and_then(
        move |socket, point| {
            tcp_security.connect(socket, point, tcp_observed, connections::PeerTransport::Tcp)
        },
    );
    let quic_observed = connections.clone();
    let quic = libp2p::quic::tokio::Transport::new(libp2p::quic::Config::new(&key)).map(
        move |(peer, mux), point| {
            (
                peer,
                StreamMuxerBox::new(quic_observed.observe(
                    peer,
                    &point,
                    mux,
                    connections::PeerTransport::Quic,
                )),
            )
        },
    );
    let native = tcp.or_transport(quic).map(|either, _| either.into_inner());
    #[cfg(feature = "da-webrtc")]
    let native = {
        use libp2p::core::transport::OptionalTransport;
        let rtc = match identity.certificate {
            Some(cert) => {
                OptionalTransport::some(libp2p_webrtc::tokio::Transport::new(key.clone(), cert))
            }
            None => OptionalTransport::none(),
        };
        let observed = connections.clone();
        let rtc = rtc.map(move |(peer, mux), point| {
            (
                peer,
                StreamMuxerBox::new(observed.observe(
                    peer,
                    &point,
                    mux,
                    connections::PeerTransport::WebRtc,
                )),
            )
        });
        native
            .or_transport(rtc)
            .map(|either, _| either.into_inner())
    };
    #[cfg(feature = "da-webtransport")]
    let native = {
        let observed = connections.clone();
        let wt = webtransport::Native::new(key.clone(), identity.directory).map(
            move |(peer, mux), point| {
                (
                    peer,
                    StreamMuxerBox::new(observed.observe(
                        peer,
                        &point,
                        mux,
                        connections::PeerTransport::WebTransport,
                    )),
                )
            },
        );
        native.or_transport(wt).map(|either, _| either.into_inner())
    };
    let native = libp2p::dns::tokio::Transport::system(native)?;

    // WebSocket must see the hostname before DNS resolution so TLS can verify it.
    let tcp = libp2p::dns::tokio::Transport::system(tcp::tokio::Transport::new(
        tcp::Config::default().nodelay(true),
    ))?;
    let mut ws = libp2p::websocket::Config::new(tcp);
    if let Some(tls) = websocket::server_tls()? {
        ws.set_tls_config(tls);
    }
    let ws_observed = connections.clone();
    let ws = ws.and_then(move |socket, point| {
        security.connect(
            socket,
            point,
            ws_observed,
            connections::PeerTransport::WebSocket,
        )
    });
    let swarm = SwarmBuilder::with_existing_identity(key)
        .with_tokio()
        .with_other_transport(move |_| ws)?
        .with_other_transport(move |_| native)?
        .with_behaviour(move |_| behaviour)?
        .with_swarm_config(|cfg| cfg.with_idle_connection_timeout(Duration::from_secs(120)))
        .build();
    Ok(swarm)
}

async fn run(
    identity: PeerIdentity,
    listen: Vec<Multiaddr>,
    network: &str,
    serving: Serving,
    mut stopped: oneshot::Receiver<()>,
    ready: &mpsc::SyncSender<Result<(), String>>,
    (peers, mut requests, blocklist): (
        network::Peering,
        tokio::sync::mpsc::Receiver<admin::Request>,
        admin::Blocklist,
    ),
) -> Result<()> {
    let mut behaviour =
        network::Behaviour::new(&identity.key, network, libp2p::kad::Mode::Server, &listen)?;
    blocklist.restore(&mut behaviour)?;
    for peer in peers.bootstrap.keys() {
        behaviour.protected.protect(*peer, "protected-bootstrap");
    }
    let serving = Arc::new(serving);
    let bridge = &serving.bridge;
    let ping = ping::Ping::start(behaviour.negotiated.new_control())?;
    flood::start(
        behaviour.negotiated.new_control(),
        identity.key.clone(),
        network,
        bridge.clone(),
    )?;
    let connections = connections::Connections::default();
    let mut swarm = observed_swarm(identity, behaviour, &connections)?;
    let mut starting: HashSet<_> = listen
        .into_iter()
        .map(|addr| swarm.listen_on(addr))
        .collect::<Result<_, _>>()?;
    for address in &peers.announce {
        swarm.add_external_address(address.clone());
    }
    let mut reconnect = tokio::time::interval(Duration::from_secs(30));
    reconnect.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let topic = network::header_topic(network);
    let topic_hash = topic.hash();
    let mut timer = tokio::time::interval(Duration::from_millis(500));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut pmp = nat_pmp::Mapper::default();
    let mut operations = admin::Operations::new(ping, connections);
    let mut announced = 0;
    let mut pending = tokio::task::JoinSet::new();
    let mut admissions = Admissions::new();
    loop {
        tokio::select! {
            addresses = pmp.changed() => pmp.apply(addresses, &peers, &mut swarm),
            Some(request) = requests.recv() => operations.handle(request, &mut swarm, network, &blocklist),
            _ = &mut stopped => return Ok(()),
            _ = reconnect.tick(), if !peers.bootstrap.is_empty() => peers.connect(&mut swarm),
            _ = timer.tick(), if pending.is_empty() && swarm.behaviour().gossip.mesh_peers(&topic_hash).next().is_some() => {
                let height = bridge.index.head()?;
                if height > announced {
                    let bridge = bridge.clone();
                    pending.spawn_blocking(move || (height, bridge.index.header_wire(height)));
                }
            }
            Some(result) = pending.join_next(), if !pending.is_empty() => {
                match result? {
                    (height, Ok(data)) => {
                        if swarm.behaviour_mut().gossip.publish(topic.clone(), data).is_ok() {
                            announced = height;
                        }
                    }
                    (height, Err(error)) => tracing::debug!(height, %error, "header publication deferred"),
                }
            }
            event = swarm.select_next_some() => match event {
                SwarmEvent::ConnectionEstablished {connection_id, ..} => operations.dial_result(connection_id, Ok(())),
                SwarmEvent::IncomingConnectionError { local_addr, error, .. } => tracing::debug!(%local_addr, %error, "DA inbound connection failed"),
                SwarmEvent::OutgoingConnectionError {connection_id, error, ..} => operations.dial_result(connection_id, Err(error.into())),
                SwarmEvent::ConnectionClosed {peer_id, num_established: 0, ..} => operations.closed(peer_id),
                SwarmEvent::NewListenAddr { listener_id, address } => {
                    pmp.refresh(&swarm);
                    peers.listen_address(&mut swarm, &address);
                    tracing::info!(%address, peer=%swarm.local_peer_id(), "DA peer listening");
                    if starting.remove(&listener_id) && starting.is_empty() { let _ = ready.try_send(Ok(())); }
                }
                SwarmEvent::Behaviour(network::BehaviourEvent::Autonat(event)) => tracing::debug!(?event, "DA AutoNAT probe"),
                SwarmEvent::Behaviour(network::BehaviourEvent::Identify(libp2p::identify::Event::Received { peer_id, info, .. })) => {
                    for addr in info.listen_addrs {
                        swarm.behaviour_mut().dht.add_address(&peer_id, addr);
                    }
                }
                SwarmEvent::ExpiredListenAddr { address, .. } => {pmp.refresh(&swarm);peers.expire_address(&mut swarm, &address);}
                SwarmEvent::Behaviour(network::BehaviourEvent::PortMapping(libp2p::upnp::Event::GatewayNotFound)) => pmp.fallback(&swarm),
                SwarmEvent::ExternalAddrConfirmed { address } if !peers.advertised(&address) => swarm.remove_external_address(&address),
                SwarmEvent::ExternalAddrExpired { address } if peers.announce.contains(&address) => swarm.add_external_address(address),
                SwarmEvent::ListenerClosed { reason, .. } => {
                    reason?;
                    bail!("DA peer listener closed");
                }
                SwarmEvent::Behaviour(network::BehaviourEvent::Streams((peer, request))) => {
                    serving.accept(&mut admissions, peer, request);
                }
                _ => {}
            },
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Kind {
    Header,
    Namespace,
    Eds,
    Row,
    Sample,
    Range,
}

#[derive(Clone, PartialEq, Message)]
struct Request {
    #[prost(oneof = "Origin", tags = "1,2")]
    data: Option<Origin>,
    #[prost(uint64, tag = "3")]
    amount: u64,
}
#[derive(Clone, PartialEq, prost::Oneof)]
enum Origin {
    #[prost(uint64, tag = "1")]
    Height(u64),
    #[prost(bytes, tag = "2")]
    Hash(Vec<u8>),
}

#[derive(Clone, PartialEq, Message)]
struct HeaderResponse {
    #[prost(bytes, tag = "1")]
    body: Vec<u8>,
    #[prost(int32, tag = "2")]
    status: i32,
}

const MAX_WORKERS: usize = 2;
const TIMEOUT: Duration = Duration::from_secs(15);

async fn read_frame(stream: &mut Stream) -> Result<Vec<u8>> {
    // Requests contain only a height/hash and amount. Limit the frame before allocating.
    let mut len = 0usize;
    for shift in [0, 7] {
        let mut b = [0];
        stream.read_exact(&mut b).await?;
        len |= usize::from(b[0] & 0x7f) << shift;
        if b[0] < 128 {
            ensure!(len <= 1024, "header request too large");
            let mut data = vec![0; len];
            stream.read_exact(&mut data).await?;
            return Ok(data);
        }
    }
    bail!("invalid request length")
}

enum Query {
    Header(Request),
    Shrex(Kind, i64, Vec<u8>),
}

impl Query {
    async fn read(kind: Kind, stream: &mut Stream) -> Result<Self> {
        let extra = match kind {
            Kind::Header => {
                let data = read_frame(stream).await?;
                return Ok(Self::Header(Request::decode(data.as_slice())?));
            }
            Kind::Namespace => shares::NAMESPACE_SIZE,
            Kind::Range => 8,
            Kind::Row => 2,
            Kind::Sample => 4,
            Kind::Eds => 0,
        };
        let mut id = vec![0; 8 + extra];
        stream.read_exact(&mut id).await?;
        let height = i64::try_from(u64::from_be_bytes(id[..8].try_into()?))?;
        ensure!(height > 0, "invalid block height");
        Ok(Self::Shrex(kind, height, id))
    }

    fn prepare(self, bridge: &Bridge) -> Result<Reply> {
        Ok(match self {
            Self::Header(request) => Reply::Header(bridge.header_responses(request)?),
            Self::Shrex(kind, height, id) => Reply::Shrex(bridge.shrex_response(kind, height, &id)),
        })
    }
}

enum Reply {
    Header(Vec<HeaderResponse>),
    Shrex(Result<Option<Payload>>),
}

impl Reply {
    async fn send(self, stream: &mut (impl futures::AsyncWrite + Unpin)) -> Result<bool> {
        let mut stream = pace::Paced::new(stream);
        let found = match self {
            Self::Header(responses) => {
                let found = responses.iter().any(|r| r.status == 1);
                for response in responses {
                    stream
                        .write_all(&response.encode_length_delimited_to_vec())
                        .await?;
                }
                found
            }
            Self::Shrex(data) => {
                let status = match &data {
                    Ok(Some(_)) => 1,
                    Ok(None) => 2,
                    Err(_) => 3,
                };
                stream.write_all(&[2, 8, status]).await?;
                match data? {
                    Some(Payload::Frame(frame)) => stream.write_all(&frame).await?,
                    Some(Payload::Rows(rows)) => {
                        for row in rows {
                            stream.write_all(&row).await?;
                        }
                    }
                    Some(Payload::Square(eds)) => {
                        for row in 0..eds.original_width() {
                            for col in 0..eds.original_width() {
                                stream.write_all(eds.share(row, col)?).await?;
                            }
                        }
                    }
                    None => {}
                }
                status == 1
            }
        };
        stream.close().await?;
        Ok(found)
    }
}

enum Payload {
    Frame(Vec<u8>),
    Rows(Vec<Vec<u8>>),
    Square(square::ExtendedDataSquare),
}

// Compute each proof on a worker and release the reconstructed square
// before waiting for the remote peer to receive the requested range.
fn range_rows(block: &Committed, from: usize, end: usize) -> Result<Vec<Vec<u8>>> {
    let width = block.eds.original_width();
    let mut rows = Vec::new();
    for row in from / width..=(end - 1) / width {
        let start = from.saturating_sub(row * width);
        let stop = (end - row * width).min(width);
        let shares = (start..stop)
            .map(|col| {
                Ok(WireShare {
                    data: block.eds.share(row, col)?.to_vec(),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let proof = if start == 0 && stop == width {
            None
        } else {
            Some(
                app::inclusion_proof::row_range_proof(&block.eds, &block.dah, row, start, stop)
                    .map_err(|e| anyhow::anyhow!("{}", e.log))?
                    .into(),
            )
        };
        rows.push(Row { shares, proof }.encode_length_delimited_to_vec());
    }
    Ok(rows)
}

impl Bridge {
    fn shrex_response(&self, kind: Kind, height: i64, id: &[u8]) -> Result<Option<Payload>> {
        let head = self.index.head()?;
        if height > head || height < self.index.tail()? {
            return Ok(None);
        }
        let block = self.committed(height)?;
        Ok(Some(match kind {
            Kind::Namespace => {
                let ns = shares::Namespace::from_slice(&id[8..])?;
                let rows = app::inclusion_proof::namespace_rows(&block.eds, &block.dah, ns)
                    .map_err(|e| anyhow::anyhow!("{}", e.log))?;
                Payload::Rows(rows.into_iter().map(row_wire).collect())
            }
            Kind::Range => {
                let from = usize::try_from(u32::from_be_bytes(id[8..12].try_into()?))?;
                let end = usize::try_from(u32::from_be_bytes(id[12..16].try_into()?))?;
                let width = block.eds.original_width();
                ensure!(from < end && end <= width * width, "invalid ODS range");
                let first = block.eds.share(from / width, from % width)?;
                let last = block.eds.share((end - 1) / width, (end - 1) % width)?;
                // Q0 namespaces are sorted in row-major order.
                ensure!(
                    first[..shares::NAMESPACE_SIZE] == last[..shares::NAMESPACE_SIZE],
                    "range spans namespaces"
                );
                Payload::Rows(range_rows(&block, from, end)?)
            }
            Kind::Row => {
                let row = usize::from(u16::from_be_bytes(id[8..10].try_into()?));
                let half = block.eds.row(row)?[..block.eds.original_width()]
                    .iter()
                    .map(|data| WireShare { data: data.clone() })
                    .collect();
                Payload::Frame(
                    HalfRow {
                        shares: half,
                        side: 0,
                    }
                    .encode_length_delimited_to_vec(),
                )
            }
            Kind::Sample => {
                let row = usize::from(u16::from_be_bytes(id[8..10].try_into()?));
                let col = usize::from(u16::from_be_bytes(id[10..12].try_into()?));
                let proof = app::inclusion_proof::row_range_proof(
                    &block.eds,
                    &block.dah,
                    row,
                    col,
                    col + 1,
                )
                .map_err(|e| anyhow::anyhow!("{}", e.log))?;
                let share = WireShare {
                    data: block.eds.share(row, col)?.to_vec(),
                };
                Payload::Frame(
                    Sample {
                        share: Some(share),
                        axis: 0,
                        proof: Some(proof.into()),
                    }
                    .encode_length_delimited_to_vec(),
                )
            }
            _ => Payload::Square(block.eds),
        }))
    }

    fn header_responses(&self, request: Request) -> Result<Vec<HeaderResponse>> {
        let head = self.index.head()?;
        let (from, count) = match request.data.context("missing origin")? {
            Origin::Hash(h) => (self.index.by_hash(&h)?.unwrap_or(0), 1),
            Origin::Height(0) if request.amount > 0 => (head, 1),
            Origin::Height(h) => {
                ensure!((1..=64).contains(&request.amount), "invalid range size");
                (i64::try_from(h)?, i64::try_from(request.amount)?)
            }
        };
        if from <= 0 || from < self.index.tail()? || from > head {
            return Ok(vec![HeaderResponse {
                status: 2,
                body: vec![],
            }]);
        }
        (from..=head.min(from.saturating_add(count - 1)))
            .map(|height| {
                Ok(HeaderResponse {
                    status: 1,
                    body: self.index.header_wire(height)?,
                })
            })
            .collect()
    }
}

#[derive(Clone, PartialEq, Message)]
struct WireShare {
    #[prost(bytes, tag = "1")]
    data: Vec<u8>,
}
#[derive(Clone, PartialEq, Message)]
struct Proof {
    #[prost(int64, tag = "1")]
    start: i64,
    #[prost(int64, tag = "2")]
    end: i64,
    #[prost(bytes, repeated, tag = "3")]
    nodes: Vec<Vec<u8>>,
    #[prost(bytes, tag = "4")]
    leaf_hash: Vec<u8>,
    #[prost(bool, tag = "5")]
    ignore_max: bool,
}
#[derive(Clone, PartialEq, Message)]
struct Row {
    #[prost(message, repeated, tag = "1")]
    shares: Vec<WireShare>,
    #[prost(message, optional, tag = "2")]
    proof: Option<Proof>,
}
fn row_wire(row: app::inclusion_proof::NamespaceRow) -> Vec<u8> {
    let p = row.proof;
    Row {
        shares: row
            .shares
            .into_iter()
            .map(|data| WireShare { data })
            .collect(),
        proof: Some(p.into()),
    }
    .encode_length_delimited_to_vec()
}

// SHWAP Row with an original or parity half.
#[derive(Clone, PartialEq, Message)]
struct HalfRow {
    #[prost(int32, tag = "2")]
    side: i32,
    #[prost(message, repeated, tag = "1")]
    shares: Vec<WireShare>,
}

// SHWAP Sample with proof_type ROW (the protobuf default).
#[derive(Clone, PartialEq, Message)]
struct Sample {
    #[prost(message, optional, tag = "1")]
    share: Option<WireShare>,
    #[prost(message, optional, tag = "2")]
    proof: Option<Proof>,
    #[prost(int32, tag = "3")]
    axis: i32,
}

impl From<celestia_proto::celestia::core::v1::proof::NmtProof> for Proof {
    fn from(p: celestia_proto::celestia::core::v1::proof::NmtProof) -> Self {
        Self {
            start: i64::from(p.start),
            end: i64::from(p.end),
            nodes: p.nodes,
            leaf_hash: p.leaf_hash,
            ignore_max: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future as _;

    use super::*;

    // The write stage preserves the SHREX status and ordered row frames.
    #[tokio::test]
    async fn shrex_replies_keep_wire_order() -> Result<()> {
        let mut stream = futures::io::Cursor::new(Vec::new());
        let rows = Payload::Rows(vec![vec![1, 2], vec![3, 4]]);
        assert!(Reply::Shrex(Ok(Some(rows))).send(&mut stream).await?);
        assert_eq!(stream.into_inner(), [2, 8, 1, 1, 2, 3, 4]);
        let mut stream = futures::io::Cursor::new(Vec::new());
        assert!(!Reply::Shrex(Ok(None)).send(&mut stream).await?);
        assert_eq!(stream.into_inner(), [2, 8, 2]);
        Ok(())
    }

    /// Takes a second for every `rate` bytes.
    struct SlowPeer {
        rate: usize,
        ready: std::pin::Pin<Box<tokio::time::Sleep>>,
    }

    impl SlowPeer {
        fn new(rate: usize) -> Self {
            Self {
                rate,
                ready: Box::pin(tokio::time::sleep(Duration::ZERO)),
            }
        }
    }

    impl futures::AsyncWrite for SlowPeer {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::ready!(self.ready.as_mut().poll(cx));
            // At most a second's worth, so that a write makes progress.
            let written = buf.len().min(self.rate);
            let busy = Duration::from_nanos((written * 1_000_000_000 / self.rate) as u64);
            self.ready
                .as_mut()
                .reset(tokio::time::Instant::now() + busy);
            std::task::Poll::Ready(Ok(written))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    // A square of 64 MiB at 2 MiB/s takes 32 s. A peer that is slower than
    // the minimum rate or stops reading must not keep its permits.
    #[tokio::test(start_paused = true)]
    async fn large_replies_last_as_long_as_the_peer_keeps_up() -> Result<()> {
        let rows = || Reply::Shrex(Ok(Some(Payload::Rows(vec![vec![0; 1 << 18]; 256]))));
        let start = tokio::time::Instant::now();
        assert!(rows().send(&mut SlowPeer::new(2 << 20)).await?);
        assert!(start.elapsed() > 2 * TIMEOUT);

        let start = tokio::time::Instant::now();
        assert!(rows().send(&mut SlowPeer::new(1 << 19)).await.is_err());
        assert!(start.elapsed() < 3 * TIMEOUT);

        let start = tokio::time::Instant::now();
        assert!(rows().send(&mut SlowPeer::new(1)).await.is_err());
        assert!(start.elapsed() <= TIMEOUT + Duration::from_secs(1));
        Ok(())
    }
}
