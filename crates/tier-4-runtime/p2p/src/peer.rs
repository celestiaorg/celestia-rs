//! A connected peer (port of `p2p/peer.go`).

use std::any::Any;
use std::collections::HashMap;
use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::{Notify, mpsc};

use crate::key::NodeId;
use crate::mconnection::{
    ChannelDescriptor, ConnState, ConnectionStatus, MConnConfig, MConnection, Received,
};
use crate::netaddress::NetAddress;
use crate::node_info::NodeInfo;
use crate::transport::UpgradedConn;

/// A connected, authenticated peer. Shared as `Arc<Peer>`.
pub struct Peer {
    id: NodeId,
    node_info: NodeInfo,
    outbound: bool,
    persistent: bool,
    socket_addr: NetAddress,
    net_address: NetAddress,
    remote_addr: SocketAddr,
    mconn: MConnection,
    data: Mutex<HashMap<String, Arc<dyn Any + Send + Sync>>>,
    /// Messages from this peer queued to reactors and not yet processed.
    in_flight: AtomicUsize,
    /// Notified when `in_flight` drops to zero.
    drained: Notify,
}

impl fmt::Debug for Peer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let dir = if self.outbound { "out" } else { "in" };
        write!(f, "Peer{{MConn{{{}}} {} {dir}}}", self.remote_addr, self.id)
    }
}

impl fmt::Display for Peer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

impl Peer {
    /// Start the peer's MConnection over an upgraded connection. Returns the
    /// peer and the stream of received messages.
    pub fn start(
        conn: UpgradedConn,
        persistent: bool,
        descs: &[ChannelDescriptor],
        config: MConnConfig,
    ) -> Result<(Arc<Self>, mpsc::Receiver<Received>), String> {
        let (mconn, rx) = MConnection::start(conn.reader, conn.writer, descs, config)?;
        let peer = Arc::new(Self {
            id: conn.id,
            node_info: conn.node_info,
            outbound: conn.outbound,
            persistent,
            socket_addr: conn.socket_addr,
            net_address: conn.net_address,
            remote_addr: conn.remote_addr,
            mconn,
            data: Mutex::new(HashMap::new()),
            in_flight: AtomicUsize::new(0),
            drained: Notify::new(),
        });
        Ok((peer, rx))
    }

    /// The peer's ID.
    #[must_use]
    pub fn id(&self) -> NodeId {
        self.id
    }

    /// The peer's NodeInfo.
    #[must_use]
    pub fn node_info(&self) -> &NodeInfo {
        &self.node_info
    }

    /// Whether we dialed the peer.
    #[must_use]
    pub fn is_outbound(&self) -> bool {
        self.outbound
    }

    /// Whether we redial the peer after a disconnect.
    #[must_use]
    pub fn is_persistent(&self) -> bool {
        self.persistent
    }

    /// The dialed address (outbound) or `id@remote` (inbound).
    #[must_use]
    pub fn socket_addr(&self) -> &NetAddress {
        &self.socket_addr
    }

    /// The address the peer reports for itself (`ID@listen_addr`). The
    /// handshake resolved it one time; reading it never does a lookup.
    #[must_use]
    pub fn net_address(&self) -> &NetAddress {
        &self.net_address
    }

    /// Remote socket address.
    #[must_use]
    pub fn remote_addr(&self) -> SocketAddr {
        self.remote_addr
    }

    /// Remote IP.
    #[must_use]
    pub fn remote_ip(&self) -> IpAddr {
        self.remote_addr.ip()
    }

    /// Whether the connection is running.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.mconn.is_running()
    }

    /// Queue `msg` on channel `ch`, waiting up to 10s (`Send`). False if the
    /// peer does not advertise the channel.
    pub async fn send(&self, ch: u8, msg: Vec<u8>) -> bool {
        if !self.is_running() || !self.node_info.has_channel(ch) {
            return false;
        }
        self.mconn.send(ch, msg).await
    }

    /// Queue `msg` without waiting (`TrySend`).
    #[must_use]
    pub fn try_send(&self, ch: u8, msg: Vec<u8>) -> bool {
        if !self.is_running() || !self.node_info.has_channel(ch) {
            return false;
        }
        self.mconn.try_send(ch, msg)
    }

    /// Whether this key is already being built, queued or sent on the channel.
    #[must_use]
    pub fn reply_pending(&self, ch: u8, key: &[u8]) -> bool {
        self.mconn.reply_pending(ch, key)
    }

    /// Queue one reply for this channel and request key. A duplicate
    /// cannot trigger another build until the previous reply leaves the
    /// queue. The builder receives the current byte budget, or `usize::MAX`
    /// when the queue is empty and may take a single oversized message.
    #[must_use]
    pub fn try_reply(
        &self,
        ch: u8,
        key: &[u8],
        build: impl FnOnce(usize) -> Option<Vec<u8>>,
    ) -> bool {
        self.node_info.has_channel(ch) && self.mconn.try_reply(ch, key, build)
    }

    /// Encode and send a protobuf message.
    pub async fn send_msg<M: prost::Message>(&self, ch: u8, msg: &M) -> bool {
        self.send(ch, msg.encode_to_vec()).await
    }

    /// Encode and try to send a protobuf message.
    #[must_use]
    pub fn try_send_msg<M: prost::Message>(&self, ch: u8, msg: &M) -> bool {
        self.try_send(ch, msg.encode_to_vec())
    }

    /// Heuristic: can a send on `ch` proceed without blocking.
    #[must_use]
    pub fn can_send(&self, ch: u8) -> bool {
        self.mconn.can_send(ch)
    }

    /// Connection status.
    #[must_use]
    pub fn status(&self) -> ConnectionStatus {
        self.mconn.status()
    }

    /// Stop and close the connection.
    pub fn stop(&self) {
        self.mconn.stop();
    }

    /// A message from this peer was queued to a reactor.
    pub(crate) fn message_queued(&self) {
        self.in_flight.fetch_add(1, Ordering::SeqCst);
    }

    /// A message from this peer was processed (or dropped) by a reactor.
    pub(crate) fn message_done(&self) {
        if self.in_flight.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.drained.notify_waiters();
        }
    }

    /// Wait until the reactors have processed every message queued from
    /// this peer, or until `limit` passes.
    pub(crate) async fn messages_processed(&self, limit: std::time::Duration) {
        let wait = async {
            loop {
                let notified = self.drained.notified();
                if self.in_flight.load(Ordering::SeqCst) == 0 {
                    return;
                }
                notified.await;
            }
        };
        let _ = tokio::time::timeout(limit, wait).await;
    }

    /// Flush queued messages, then close (`FlushStop`).
    pub fn flush_stop(&self) {
        self.mconn.flush_stop();
    }

    /// Wait until the connection stops.
    pub async fn closed(&self) -> ConnState {
        self.mconn.closed().await
    }

    /// Store reactor-specific data on the peer (`Set`).
    pub fn set(&self, key: &str, value: Arc<dyn Any + Send + Sync>) {
        self.data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key.to_string(), value);
    }

    /// Fetch reactor-specific data (`Get`).
    #[must_use]
    pub fn get(&self, key: &str) -> Option<Arc<dyn Any + Send + Sync>> {
        self.data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .cloned()
    }
}
