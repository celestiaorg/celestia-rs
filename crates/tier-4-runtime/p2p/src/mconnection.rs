//! Multiplexed connection (port of `p2p/conn/connection.go`).
//!
//! One `MConnection` per peer carries messages for several channels over a
//! byte stream of length-delimited `tendermint.p2p.Packet`s. Outgoing
//! messages are split into `PacketMsg`s of at most
//! `max_packet_msg_payload_size` bytes; the send routine picks the channel
//! with the lowest `recently_sent / priority`, batches up to 10 packets,
//! flushes at most every `flush_throttle`, pings every `ping_interval` and
//! fails the connection if no pong arrives within `pong_timeout`. Both
//! directions are rate-limited to `send_rate` / `recv_rate`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU64, Ordering};
use std::time::Duration;

use celestia_core_proto::tendermint::p2p as pb;
use prost::Message as _;
use tokio::sync::{Notify, Semaphore, mpsc, watch};
use tokio::time::Instant;

use crate::flowrate::{Monitor, MonitorStatus};
use crate::secret_connection::{ByteRead, ByteWrite, encode_delimited, read_delimited};

/// Default maximum payload per `PacketMsg`.
pub const DEFAULT_MAX_PACKET_MSG_PAYLOAD_SIZE: usize = 1024;
const NUM_BATCH_PACKET_MSGS: usize = 10;
const MIN_WRITE_BUFFER_SIZE: usize = 65536;
const UPDATE_STATS: Duration = Duration::from_secs(2);
/// Default channel send queue capacity.
pub const DEFAULT_SEND_QUEUE_CAPACITY: usize = 1;
/// Default channel receive buffer capacity.
pub const DEFAULT_RECV_BUFFER_CAPACITY: usize = 4096;
/// Default maximum message size per channel (21 MB).
pub const DEFAULT_RECV_MESSAGE_CAPACITY: usize = 22_020_096;
/// How long `send` waits for queue space.
pub const DEFAULT_SEND_TIMEOUT: Duration = Duration::from_secs(10);

// Limit each network write, and the entire drain on a flush stop. Rate
// limiting between writes does not run down the normal write deadline.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// `sendQueueBytesPollInterval`: how often a blocking send rechecks a send
/// queue that is at its byte limit (celestia-core v0.43).
const SEND_QUEUE_BYTES_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// MConnection configuration (`MConnConfig`).
#[derive(Debug, Clone)]
pub struct MConnConfig {
    /// Send rate limit, bytes/s (<= 0: unlimited).
    pub send_rate: i64,
    /// Receive rate limit, bytes/s (<= 0: unlimited).
    pub recv_rate: i64,
    /// Maximum payload per `PacketMsg`.
    pub max_packet_msg_payload_size: usize,
    /// Minimum interval between flushes of buffered packets.
    pub flush_throttle: Duration,
    /// Interval between pings.
    pub ping_interval: Duration,
    /// Time to wait for a pong before failing the connection.
    pub pong_timeout: Duration,
}

impl Default for MConnConfig {
    /// Go's `DefaultMConnConfig`.
    fn default() -> Self {
        Self {
            send_rate: 512_000,
            recv_rate: 512_000,
            max_packet_msg_payload_size: DEFAULT_MAX_PACKET_MSG_PAYLOAD_SIZE,
            flush_throttle: Duration::from_millis(100),
            ping_interval: Duration::from_secs(60),
            pong_timeout: Duration::from_secs(45),
        }
    }
}

/// A channel's configuration (`ChannelDescriptor`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelDescriptor {
    /// Channel ID.
    pub id: u8,
    /// Relative send priority (> 0).
    pub priority: i32,
    /// Messages that may wait in the send queue (0: default 1).
    pub send_queue_capacity: usize,
    /// Bytes that may wait in the send queue (`SendQueueCapacityBytes`,
    /// celestia-core v0.43): past it a send is refused, unless the queue is
    /// empty. 0: no limit.
    pub send_queue_capacity_bytes: usize,
    /// Initial receive buffer capacity (0: default 4096).
    pub recv_buffer_capacity: usize,
    /// Maximum size of one received message (0: default 21 MB).
    pub recv_message_capacity: usize,
}

impl ChannelDescriptor {
    /// A descriptor with default capacities.
    #[must_use]
    pub fn new(id: u8, priority: i32) -> Self {
        Self {
            id,
            priority,
            send_queue_capacity: 0,
            send_queue_capacity_bytes: 0,
            recv_buffer_capacity: 0,
            recv_message_capacity: 0,
        }
    }

    /// `FillDefaults`.
    #[must_use]
    pub fn fill_defaults(mut self) -> Self {
        if self.send_queue_capacity == 0 {
            self.send_queue_capacity = DEFAULT_SEND_QUEUE_CAPACITY;
        }
        if self.recv_buffer_capacity == 0 {
            self.recv_buffer_capacity = DEFAULT_RECV_BUFFER_CAPACITY;
        }
        if self.recv_message_capacity == 0 {
            self.recv_message_capacity = DEFAULT_RECV_MESSAGE_CAPACITY;
        }
        self
    }
}

/// Status of one channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelStatus {
    /// Channel ID.
    pub id: u8,
    /// Send queue capacity.
    pub send_queue_capacity: usize,
    /// Messages queued or partially sent.
    pub send_queue_size: i32,
    /// Bytes of the messages queued or partially sent (`SendQueueBytes`).
    pub send_queue_bytes: i64,
    /// Priority.
    pub priority: i32,
    /// Exponentially decayed bytes sent.
    pub recently_sent: i64,
}

/// Status of a connection (`ConnectionStatus`).
#[derive(Debug, Clone)]
pub struct ConnectionStatus {
    /// Age of the connection.
    pub duration: Duration,
    /// Send-side monitor.
    pub send_monitor: MonitorStatus,
    /// Receive-side monitor.
    pub recv_monitor: MonitorStatus,
    /// Pings received from the peer.
    pub pings_received: u64,
    /// Pongs received from the peer.
    pub pongs_received: u64,
    /// Per-channel status.
    pub channels: Vec<ChannelStatus>,
}

/// Lifecycle state, observable with [`MConnection::closed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnState {
    /// Running.
    Running,
    /// Stopped by the owner.
    Stopped,
    /// Failed with an error (Go's `onError`).
    Errored(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Quit {
    Running,
    Stop,
    FlushStop,
}

#[derive(Debug)]
struct Channel {
    desc: ChannelDescriptor,
    queue: Mutex<VecDeque<Queued>>,
    replies: Arc<Mutex<HashSet<Arc<[u8]>>>>,
    space: Semaphore,
    queue_size: AtomicI32,
    /// `sendQueueBytes`: bytes of the messages counted by `queue_size`.
    queued_bytes: AtomicI64,
    recently_sent: AtomicI64,
}

#[derive(Debug)]
struct Queued {
    bytes: Vec<u8>,
    // Keep the key until the last packet, including while partially sent.
    _reply: Option<Reply>,
}

// A failed build, a rejected enqueue and a disconnect all free the key.
#[derive(Debug)]
struct Reply {
    key: Arc<[u8]>,
    replies: Arc<Mutex<HashSet<Arc<[u8]>>>>,
}

impl Drop for Reply {
    fn drop(&mut self) {
        let removed = lock(&self.replies).remove(&self.key);
        debug_assert!(removed);
    }
}

/// Bytes reserved in a channel's send queue for a message not queued yet.
/// Dropped without [`Reserved::keep`], it releases them: a send that fails
/// or is cancelled after the reservation leaks nothing.
struct Reserved<'a> {
    channel: &'a Channel,
    size: usize,
}

impl Reserved<'_> {
    /// The message is queued: its bytes are released when it is written.
    fn keep(self) {
        std::mem::forget(self);
    }
}

impl Drop for Reserved<'_> {
    fn drop(&mut self) {
        self.channel.release_bytes(self.size);
    }
}

impl Channel {
    /// [`Self::reserve_bytes`] held by a guard.
    fn reserve(&self, size: usize) -> Option<Reserved<'_>> {
        // `then`, not `then_some`: a guard built for a refused reservation
        // would release bytes it never reserved.
        self.reserve_bytes(size).then(|| Reserved {
            channel: self,
            size,
        })
    }

    /// `reserveSendQueueBytes`: adds `size` to the queued bytes, or returns
    /// false if that would pass the channel's byte limit. An empty queue
    /// takes any message, so one bigger than the limit can still be sent.
    fn reserve_bytes(&self, size: usize) -> bool {
        let size = i64::try_from(size).unwrap_or(i64::MAX);
        let limit = i64::try_from(self.desc.send_queue_capacity_bytes).unwrap_or(i64::MAX);
        let mut queued = self.queued_bytes.load(Ordering::SeqCst);
        loop {
            if limit > 0 && queued != 0 && queued.saturating_add(size) > limit {
                return false;
            }
            match self.queued_bytes.compare_exchange(
                queued,
                queued.saturating_add(size),
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return true,
                // Another sender changed the count: try again.
                Err(now) => queued = now,
            }
        }
    }

    /// `releaseSendQueueBytes`. Every release matches one reservation: a
    /// failed or cancelled send's (its `Reserved` guard), or a queued
    /// message's, released once when the writer takes its last packet or
    /// when a stop drops it. A message is in one place at a time (the
    /// queue or the writer), so the count cannot go below 0.
    fn release_bytes(&self, size: usize) {
        let size = i64::try_from(size).unwrap_or(i64::MAX);
        let before = self.queued_bytes.fetch_sub(size, Ordering::SeqCst);
        debug_assert!(
            before >= size,
            "send queue byte count below 0: {before} - {size}"
        );
    }
}

#[derive(Debug)]
struct Shared {
    config: MConnConfig,
    channels: Vec<Channel>,
    index: HashMap<u8, usize>,
    wake: Notify,
    running: AtomicBool,
    quit: watch::Sender<Quit>,
    state: watch::Sender<ConnState>,
    send_monitor: Monitor,
    recv_monitor: Monitor,
    pings_received: AtomicU64,
    pongs_received: AtomicU64,
    created: Instant,
    max_packet_msg_size: usize,
}

impl Shared {
    fn stop_with(&self, mode: Quit, state: ConnState) {
        if self.running.swap(false, Ordering::SeqCst) {
            // A plain stop sends nothing more: release the queued messages
            // at once. The send routine cancels any pending socket write
            // and releases its partially sent message on receipt of quit.
            // A flush stop sends the queue first.
            if mode == Quit::Stop {
                self.drop_queued();
            }
            // State first: the send routine wakes on `quit` and reads
            // `state` to choose between a FIN and a reset.
            self.state.send_replace(state);
            self.quit.send_replace(mode);
        }
    }

    /// Drops the queued messages of every channel and releases their bytes
    /// and count slots. Under the queue lock, after `running` is false, so
    /// no `enqueue` adds one behind it.
    fn drop_queued(&self) {
        for c in &self.channels {
            let dropped: Vec<usize> = lock(&c.queue).drain(..).map(|m| m.bytes.len()).collect();
            for n in dropped {
                c.release_bytes(n);
                c.queue_size.fetch_sub(1, Ordering::SeqCst);
            }
        }
    }

    fn stop_for_error(&self, err: String) {
        tracing::debug!(%err, "MConnection failed");
        self.stop_with(Quit::Stop, ConnState::Errored(err));
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Encoded size of the largest possible `PacketMsg` packet for a payload
/// limit (Go's `maxPacketMsgSize`).
#[must_use]
pub fn max_packet_msg_size(max_payload: usize) -> usize {
    wrap_msg(1, true, vec![0; max_payload]).encoded_len()
}

fn wrap_msg(channel_id: u8, eof: bool, data: Vec<u8>) -> pb::Packet {
    pb::Packet {
        sum: Some(pb::packet::Sum::PacketMsg(pb::PacketMsg {
            channel_id: i32::from(channel_id),
            eof,
            data,
        })),
    }
}

/// Delimited bytes of a ping packet.
#[must_use]
pub fn ping_packet() -> Vec<u8> {
    encode_delimited(&pb::Packet {
        sum: Some(pb::packet::Sum::PacketPing(pb::PacketPing {})),
    })
}

/// Delimited bytes of a pong packet.
#[must_use]
pub fn pong_packet() -> Vec<u8> {
    encode_delimited(&pb::Packet {
        sum: Some(pb::packet::Sum::PacketPong(pb::PacketPong {})),
    })
}

/// Delimited bytes of a `PacketMsg` packet.
#[must_use]
pub fn msg_packet(channel_id: u8, eof: bool, data: Vec<u8>) -> Vec<u8> {
    encode_delimited(&wrap_msg(channel_id, eof, data))
}

/// A received, reassembled message.
pub type Received = (u8, Vec<u8>);

/// Handle to a running multiplexed connection. Cloning shares it.
#[derive(Debug, Clone)]
pub struct MConnection {
    shared: Arc<Shared>,
}

impl MConnection {
    /// Start the send and receive routines over `reader` / `writer`.
    /// Reassembled messages arrive on the returned receiver, which closes
    /// when the connection stops; [`Self::closed`] then reports why.
    pub fn start<R, W>(
        reader: R,
        writer: W,
        descs: &[ChannelDescriptor],
        config: MConnConfig,
    ) -> Result<(Self, mpsc::Receiver<Received>), String>
    where
        R: ByteRead + 'static,
        W: ByteWrite + 'static,
    {
        if config.pong_timeout >= config.ping_interval {
            return Err("pongTimeout must be less than pingInterval".into());
        }
        let mut channels = Vec::new();
        let mut index = HashMap::new();
        for d in descs {
            let desc = d.clone().fill_defaults();
            if desc.priority <= 0 {
                return Err("Channel default priority must be a positive integer".into());
            }
            index.insert(desc.id, channels.len());
            channels.push(Channel {
                space: Semaphore::new(desc.send_queue_capacity),
                desc,
                queue: Mutex::new(VecDeque::new()),
                replies: Arc::default(),
                queue_size: AtomicI32::new(0),
                queued_bytes: AtomicI64::new(0),
                recently_sent: AtomicI64::new(0),
            });
        }
        let (quit, _) = watch::channel(Quit::Running);
        let (state, _) = watch::channel(ConnState::Running);
        let shared = Arc::new(Shared {
            max_packet_msg_size: max_packet_msg_size(config.max_packet_msg_payload_size),
            config,
            channels,
            index,
            wake: Notify::new(),
            running: AtomicBool::new(true),
            quit,
            state,
            send_monitor: Monitor::new(),
            recv_monitor: Monitor::new(),
            pings_received: AtomicU64::new(0),
            pongs_received: AtomicU64::new(0),
            created: Instant::now(),
        });
        let (tx, rx) = mpsc::channel(16);
        let sender = SendRoutine {
            sending: std::iter::repeat_with(|| None)
                .take(shared.channels.len())
                .collect(),
            shared: shared.clone(),
            writer,
            writing: false,
            buf: Vec::with_capacity(MIN_WRITE_BUFFER_SIZE),
            flush_at: None,
        };
        let (pong_req_tx, pong_req_rx) = mpsc::channel(1);
        let (pong_got_tx, pong_got_rx) = mpsc::channel(1);
        // Both routines watch `quit` from here, before they are spawned. A
        // routine that subscribed when it first ran would take a stop made
        // before that as the starting value and never see it.
        tokio::spawn(sender.run(shared.quit.subscribe(), pong_req_rx, pong_got_rx));
        let recv = RecvRoutine {
            recving: shared
                .channels
                .iter()
                .map(|c| Vec::with_capacity(c.desc.recv_buffer_capacity))
                .collect(),
            shared: shared.clone(),
            reader,
            out: tx,
            pong_req: pong_req_tx,
            pong_got: pong_got_tx,
        };
        tokio::spawn(recv.run(shared.quit.subscribe()));
        Ok((Self { shared }, rx))
    }

    /// Whether the connection is running.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.shared.running.load(Ordering::SeqCst)
    }

    /// Queue `msg` on channel `ch`, waiting up to 10s for queue space
    /// (`Send`). Returns false if not running, unknown channel or timeout.
    pub async fn send(&self, ch: u8, msg: Vec<u8>) -> bool {
        if !self.is_running() {
            return false;
        }
        let Some(&i) = self.shared.index.get(&ch) else {
            tracing::error!("Cannot send bytes, unknown channel {ch:X}");
            return false;
        };
        let c = &self.shared.channels[i];
        let deadline = tokio::time::Instant::now() + DEFAULT_SEND_TIMEOUT;
        // `waitForSendQueueBytes`: recheck the byte room every 10 ms.
        let reserved = loop {
            if let Some(r) = c.reserve(msg.len()) {
                break r;
            }
            if !self.is_running()
                || tokio::time::Instant::now() + SEND_QUEUE_BYTES_POLL_INTERVAL > deadline
            {
                return false;
            }
            tokio::time::sleep(SEND_QUEUE_BYTES_POLL_INTERVAL).await;
        };
        // `reserved` releases the bytes if this future is dropped or fails
        // before the message is queued.
        let Ok(Ok(p)) = tokio::time::timeout_at(deadline, c.space.acquire()).await else {
            return false;
        };
        p.forget();
        self.enqueue(i, msg, reserved, None)
    }

    /// Queue `msg` without waiting (`TrySend`).
    #[must_use]
    pub fn try_send(&self, ch: u8, msg: Vec<u8>) -> bool {
        if !self.is_running() {
            return false;
        }
        let Some(&i) = self.shared.index.get(&ch) else {
            tracing::error!("Cannot send bytes, unknown channel {ch:X}");
            return false;
        };
        let c = &self.shared.channels[i];
        // A full queue is refused before the byte count is touched.
        if c.space.available_permits() == 0 {
            return false;
        }
        let Some(reserved) = c.reserve(msg.len()) else {
            return false;
        };
        let Ok(p) = c.space.try_acquire() else {
            return false;
        };
        p.forget();
        self.enqueue(i, msg, reserved, None)
    }

    pub(crate) fn reply_pending(&self, ch: u8, key: &[u8]) -> bool {
        self.shared
            .index
            .get(&ch)
            .is_some_and(|&i| lock(&self.shared.channels[i].replies).contains(key))
    }

    // Reserve a count slot and suppress duplicates before doing disk I/O or
    // copying a response. The size is not always known until it is encoded,
    // so pass available room to the builder and charge the result atomically.
    pub(crate) fn try_reply(
        &self,
        ch: u8,
        key: &[u8],
        build: impl FnOnce(usize) -> Option<Vec<u8>>,
    ) -> bool {
        let Some(&i) = self.shared.index.get(&ch) else {
            return false;
        };
        let c = &self.shared.channels[i];
        let Ok(slot) = c.space.try_acquire() else {
            return false;
        };
        let limit = c.desc.send_queue_capacity_bytes;
        let queued = usize::try_from(c.queued_bytes.load(Ordering::SeqCst)).unwrap_or(usize::MAX);
        let room = if queued == 0 || limit == 0 {
            usize::MAX
        } else {
            limit.saturating_sub(queued)
        };
        if !self.is_running() || room == 0 {
            return false;
        }
        let key = Arc::<[u8]>::from(key);
        if !lock(&c.replies).insert(key.clone()) {
            return false;
        }
        let reply = Reply {
            key,
            replies: c.replies.clone(),
        };
        let Some(msg) = build(room) else { return false };
        let Some(reserved) = c.reserve(msg.len()) else {
            return false;
        };
        slot.forget();
        self.enqueue(i, msg, reserved, Some(reply))
    }

    /// Queues `msg`, whose bytes and slot are reserved, unless the
    /// connection stopped. The check is under the queue lock: the send
    /// routine's final cleanup (`release_unsent`) drains the queue under it
    /// once `running` is false, so a message is either drained or refused.
    fn enqueue(
        &self,
        i: usize,
        msg: Vec<u8>,
        reserved: Reserved<'_>,
        reply: Option<Reply>,
    ) -> bool {
        let c = &self.shared.channels[i];
        {
            let mut q = lock(&c.queue);
            if !self.is_running() {
                drop(q);
                c.space.add_permits(1);
                return false;
            }
            q.push_back(Queued {
                bytes: msg,
                _reply: reply,
            });
            c.queue_size.fetch_add(1, Ordering::SeqCst);
            reserved.keep();
        }
        self.shared.wake.notify_one();
        true
    }

    /// Heuristic: whether a send on `ch` would not block (`CanSend`; Go
    /// compares against the default queue capacity).
    #[must_use]
    pub fn can_send(&self, ch: u8) -> bool {
        if !self.is_running() {
            return false;
        }
        self.shared.index.get(&ch).is_some_and(|&i| {
            usize::try_from(self.shared.channels[i].queue_size.load(Ordering::SeqCst))
                .is_ok_and(|n| n < DEFAULT_SEND_QUEUE_CAPACITY)
        })
    }

    /// Stop without flushing (`Stop`).
    pub fn stop(&self) {
        self.shared.stop_with(Quit::Stop, ConnState::Stopped);
    }

    /// Stop after sending everything queued (`FlushStop`).
    pub fn flush_stop(&self) {
        self.shared.stop_with(Quit::FlushStop, ConnState::Stopped);
    }

    /// Wait until the connection stops; returns the final state.
    pub async fn closed(&self) -> ConnState {
        let mut rx = self.shared.state.subscribe();
        loop {
            let s = rx.borrow_and_update().clone();
            if s != ConnState::Running {
                return s;
            }
            if rx.changed().await.is_err() {
                return ConnState::Stopped;
            }
        }
    }

    /// The current state.
    #[must_use]
    pub fn state(&self) -> ConnState {
        self.shared.state.borrow().clone()
    }

    /// A status snapshot.
    #[must_use]
    pub fn status(&self) -> ConnectionStatus {
        ConnectionStatus {
            duration: self.shared.created.elapsed(),
            send_monitor: self.shared.send_monitor.status(),
            recv_monitor: self.shared.recv_monitor.status(),
            pings_received: self.shared.pings_received.load(Ordering::Relaxed),
            pongs_received: self.shared.pongs_received.load(Ordering::Relaxed),
            channels: self
                .shared
                .channels
                .iter()
                .map(|c| ChannelStatus {
                    id: c.desc.id,
                    send_queue_capacity: c.desc.send_queue_capacity,
                    send_queue_size: c.queue_size.load(Ordering::SeqCst),
                    send_queue_bytes: c.queued_bytes.load(Ordering::SeqCst),
                    priority: c.desc.priority,
                    recently_sent: c.recently_sent.load(Ordering::SeqCst),
                })
                .collect(),
        }
    }
}

async fn sleep_until_opt(at: Option<Instant>) {
    match at {
        Some(t) => tokio::time::sleep_until(t).await,
        None => std::future::pending().await,
    }
}

struct SendRoutine<W> {
    shared: Arc<Shared>,
    writer: W,
    // Remains set when a stop interrupts a write or flush.
    writing: bool,
    buf: Vec<u8>,
    /// Per channel: message being sent and offset.
    sending: Vec<Option<(Queued, usize)>>,
    flush_at: Option<Instant>,
}

impl<W: ByteWrite> SendRoutine<W> {
    async fn run(
        mut self,
        quit: watch::Receiver<Quit>,
        pong_req: mpsc::Receiver<()>,
        pong_got: mpsc::Receiver<()>,
    ) {
        // Race the entire loop, including writes, flushes and rate waits.
        // A cancelled partial frame is never resumed on the connection.
        let mut stop = quit.clone();
        let deadline = async {
            if stop.changed().await.is_ok() && *stop.borrow() == Quit::FlushStop {
                tokio::time::sleep(WRITE_TIMEOUT).await;
                true
            } else {
                false
            }
        };
        let failed = tokio::select! {
            biased;
            expired = deadline => expired,
            result = self.drive(quit, pong_req, pong_got) => {
                if let Err(error) = result {
                    self.shared.stop_for_error(error);
                    true
                } else {
                    false
                }
            }
        };
        self.release_unsent();
        // Reset on an error or interrupted write to free kernel buffers.
        // An ordinary idle close still sends FIN, as Go's conn.Close does.
        let abort =
            failed || self.writing || matches!(*self.shared.state.borrow(), ConnState::Errored(_));
        let close = async {
            if abort {
                self.writer.abort_bytes().await
            } else {
                self.writer.shutdown_bytes().await
            }
        };
        // The transport is dropped even if its close fails or stalls.
        let _ = tokio::time::timeout(WRITE_TIMEOUT, close).await;
    }

    async fn drive(
        &mut self,
        mut quit: watch::Receiver<Quit>,
        mut pong_req: mpsc::Receiver<()>,
        mut pong_got: mpsc::Receiver<()>,
    ) -> Result<(), String> {
        let cfg = self.shared.config.clone();
        let mut ping =
            tokio::time::interval_at(Instant::now() + cfg.ping_interval, cfg.ping_interval);
        let mut stats = tokio::time::interval_at(Instant::now() + UPDATE_STATS, UPDATE_STATS);
        let mut pong_deadline: Option<Instant> = None;
        loop {
            let res: Result<(), String> = tokio::select! {
                r = quit.changed() => {
                    let mode = if r.is_err() { Quit::Stop } else { *quit.borrow_and_update() };
                    match mode {
                        Quit::Running => Ok(()),
                        Quit::Stop => break,
                        Quit::FlushStop => {
                            // No new messages after stop. The outer deadline
                            // bounds slow writes and throttling in this drain.
                            while !self.send_some().await? {}
                            return self.flush().await;
                        }
                    }
                }
                () = sleep_until_opt(self.flush_at) => self.flush().await,
                _ = stats.tick() => {
                    for c in &self.shared.channels {
                        let v = c.recently_sent.load(Ordering::SeqCst);
                        #[expect(
                            clippy::cast_possible_truncation,
                            clippy::cast_precision_loss,
                            reason = "mirrors Go's 0.8 decay of recentlySent, a small byte count"
                        )]
                        c.recently_sent.store((v as f64 * 0.8) as i64, Ordering::SeqCst);
                    }
                    Ok(())
                }
                _ = ping.tick() => {
                    let p = ping_packet();
                    self.buf.extend_from_slice(&p);
                    self.shared.send_monitor.update(p.len(), cfg.send_rate);
                    pong_deadline = Some(Instant::now() + cfg.pong_timeout);
                    self.flush().await
                }
                () = sleep_until_opt(pong_deadline) => Err("pong timeout".to_string()),
                Some(()) = pong_req.recv() => {
                    let p = pong_packet();
                    self.buf.extend_from_slice(&p);
                    self.shared.send_monitor.update(p.len(), cfg.send_rate);
                    self.flush().await
                }
                Some(()) = pong_got.recv() => {
                    pong_deadline = None;
                    Ok(())
                }
                () = self.shared.wake.notified() => {
                    match self.send_some().await {
                        Ok(true) => Ok(()),
                        Ok(false) => {
                            self.shared.wake.notify_one();
                            Ok(())
                        }
                        Err(e) => Err(e),
                    }
                }
            };
            res?;
            // Only `quit` says how to stop. `stop_with` clears `running`
            // just before it sets `quit`: between the two, a check of
            // `running` took a `flush_stop` for a plain stop and dropped
            // the queued messages.
            if *quit.borrow() == Quit::Stop {
                break;
            }
        }
        Ok(())
    }

    /// Drops the messages a stopped connection will not send (queued, or
    /// taken by the writer and not finished) and releases their bytes and
    /// count slots. Sends are refused once the connection stops running.
    fn release_unsent(&mut self) {
        self.shared.drop_queued();
        for (i, c) in self.shared.channels.iter().enumerate() {
            if let Some((m, _)) = self.sending[i].take() {
                c.release_bytes(m.bytes.len());
                c.queue_size.fetch_sub(1, Ordering::SeqCst);
            }
        }
    }

    async fn flush(&mut self) -> Result<(), String> {
        self.flush_at = None;
        if self.buf.is_empty() {
            return Ok(());
        }
        self.write_buffer().await?;
        self.writing = true;
        tokio::time::timeout(WRITE_TIMEOUT, self.writer.flush_bytes())
            .await
            .map_err(|_| "flush timeout".to_owned())?
            .map_err(|e| e.to_string())?;
        self.writing = false;
        Ok(())
    }

    async fn write_buffer(&mut self) -> Result<(), String> {
        self.writing = true;
        tokio::time::timeout(WRITE_TIMEOUT, self.writer.write_all_bytes(&self.buf))
            .await
            .map_err(|_| "write timeout".to_owned())?
            .map_err(|e| e.to_string())?;
        self.writing = false;
        self.buf.clear();
        Ok(())
    }

    /// `sendSomePacketMsgs`: returns true if all channels are exhausted.
    async fn send_some(&mut self) -> Result<bool, String> {
        let cfg = &self.shared.config;
        self.shared
            .send_monitor
            .limit(self.shared.max_packet_msg_size, cfg.send_rate)
            .await;
        let mut total = 0;
        let mut exhausted = false;
        for _ in 0..NUM_BATCH_PACKET_MSGS {
            let Some(i) = self.select_channel() else {
                exhausted = true;
                break;
            };
            total += self.write_packet(i).await?;
        }
        if total > 0 {
            self.shared
                .send_monitor
                .update(total, self.shared.config.send_rate);
        }
        Ok(exhausted)
    }

    /// `isSendPending` for channel `i`: pulls the next queued message.
    fn is_send_pending(&mut self, i: usize) -> bool {
        if self.sending[i].is_some() {
            return true;
        }
        let c = &self.shared.channels[i];
        let next = lock(&c.queue).pop_front();
        match next {
            Some(m) => {
                c.space.add_permits(1);
                self.sending[i] = Some((m, 0));
                true
            }
            None => false,
        }
    }

    /// `selectChannelToGossipOn`.
    fn select_channel(&mut self) -> Option<usize> {
        let mut least = f32::MAX;
        let mut best = None;
        for i in 0..self.shared.channels.len() {
            if !self.is_send_pending(i) {
                continue;
            }
            let c = &self.shared.channels[i];
            #[expect(
                clippy::cast_precision_loss,
                reason = "Go compares float32 ratios of byte counts and priorities"
            )]
            let ratio = c.recently_sent.load(Ordering::SeqCst) as f32 / c.desc.priority as f32;
            if ratio < least {
                least = ratio;
                best = Some(i);
            }
        }
        best
    }

    async fn write_packet(&mut self, i: usize) -> Result<usize, String> {
        let max = self.shared.config.max_packet_msg_payload_size;
        let c = &self.shared.channels[i];
        let Some((queued, off)) = self.sending[i].take() else {
            return Ok(0);
        };
        let msg = &queued.bytes;
        let rest = msg.len() - off;
        let packet = if rest <= max {
            c.queue_size.fetch_sub(1, Ordering::SeqCst);
            c.release_bytes(msg.len());
            msg_packet(c.desc.id, true, msg[off..].to_vec())
        } else {
            let p = msg_packet(c.desc.id, false, msg[off..off + max].to_vec());
            self.sending[i] = Some((queued, off + max));
            p
        };
        let n = packet.len();
        self.buf.extend_from_slice(&packet);
        c.recently_sent
            .fetch_add(i64::try_from(n).unwrap_or(i64::MAX), Ordering::SeqCst);
        if self.buf.len() >= MIN_WRITE_BUFFER_SIZE {
            self.write_buffer().await?;
        }
        if self.flush_at.is_none() {
            self.flush_at = Some(Instant::now() + self.shared.config.flush_throttle);
        }
        Ok(n)
    }
}

struct RecvRoutine<R> {
    shared: Arc<Shared>,
    reader: R,
    recving: Vec<Vec<u8>>,
    out: mpsc::Sender<Received>,
    pong_req: mpsc::Sender<()>,
    pong_got: mpsc::Sender<()>,
}

impl<R: ByteRead> RecvRoutine<R> {
    async fn run(mut self, mut quit: watch::Receiver<Quit>) {
        loop {
            if *quit.borrow_and_update() != Quit::Running {
                break;
            }
            tokio::select! {
                _ = quit.changed() => break,
                r = self.recv_one() => {
                    if let Err(e) = r {
                        if self.shared.running.load(Ordering::SeqCst) {
                            self.shared.stop_for_error(e);
                        }
                        break;
                    }
                }
            }
        }
    }

    async fn recv_one(&mut self) -> Result<(), String> {
        let max = self.shared.max_packet_msg_size;
        let rate = self.shared.config.recv_rate;
        self.shared.recv_monitor.limit(max, rate).await;
        let (body, n) = read_delimited(&mut self.reader, max).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                "EOF".to_string()
            } else {
                e.to_string()
            }
        })?;
        self.shared.recv_monitor.update(n, rate);
        let packet = celestia_core_proto::gogo_decode::<pb::Packet>(body.as_slice())
            .map_err(|e| e.to_string())?;
        match packet.sum {
            Some(pb::packet::Sum::PacketPing(_)) => {
                self.shared.pings_received.fetch_add(1, Ordering::Relaxed);
                let _ = self.pong_req.try_send(());
            }
            Some(pb::packet::Sum::PacketPong(_)) => {
                self.shared.pongs_received.fetch_add(1, Ordering::Relaxed);
                let _ = self.pong_got.try_send(());
            }
            Some(pb::packet::Sum::PacketMsg(m)) => {
                let idx = u8::try_from(m.channel_id)
                    .ok()
                    .and_then(|id| self.shared.index.get(&id).copied());
                let Some(i) = idx else {
                    return Err(format!("unknown channel {:X}", m.channel_id));
                };
                let desc = &self.shared.channels[i].desc;
                let received = self.recving[i].len() + m.data.len();
                if desc.recv_message_capacity < received {
                    return Err(format!(
                        "received message exceeds available capacity: {} < {received}",
                        desc.recv_message_capacity
                    ));
                }
                self.recving[i].extend_from_slice(&m.data);
                if m.eof {
                    let msg = std::mem::replace(
                        &mut self.recving[i],
                        Vec::with_capacity(desc.recv_buffer_capacity),
                    );
                    if self.out.send((desc.id, msg)).await.is_err() {
                        return Err("receiver dropped".into());
                    }
                }
            }
            None => return Err("unknown message type <nil>".into()),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secret_connection::Plain;

    fn cfg() -> MConnConfig {
        MConnConfig {
            flush_throttle: Duration::from_millis(5),
            ..MConnConfig::default()
        }
    }

    #[tokio::test]
    async fn roundtrip_and_priorities() {
        let (a, b) = tokio::io::duplex(1 << 20);
        let (ar, aw) = tokio::io::split(a);
        let (br, bw) = tokio::io::split(b);
        let descs = vec![
            ChannelDescriptor {
                send_queue_capacity: 10,
                ..ChannelDescriptor::new(1, 1)
            },
            ChannelDescriptor {
                send_queue_capacity: 10,
                ..ChannelDescriptor::new(2, 5)
            },
        ];
        let (ca, _ra) = MConnection::start(Plain(ar), Plain(aw), &descs, cfg()).unwrap();
        let (_cb, mut rb) = MConnection::start(Plain(br), Plain(bw), &descs, cfg()).unwrap();
        let big: Vec<u8> = (0..5000u32).map(|i| (i % 13) as u8).collect();
        assert!(ca.send(1, big.clone()).await);
        assert!(ca.send(2, b"hi".to_vec()).await);
        let mut got = HashMap::new();
        for _ in 0..2 {
            let (ch, m) = rb.recv().await.unwrap();
            got.insert(ch, m);
        }
        assert_eq!(got[&1], big);
        assert_eq!(got[&2], b"hi");
        ca.stop();
        assert_eq!(ca.closed().await, ConnState::Stopped);
    }

    #[tokio::test]
    async fn unknown_channel_errors() {
        let (a, b) = tokio::io::duplex(1 << 16);
        let (br, bw) = tokio::io::split(b);
        let descs = vec![ChannelDescriptor::new(1, 1)];
        let (cb, mut rb) = MConnection::start(Plain(br), Plain(bw), &descs, cfg()).unwrap();
        let (_ar, aw) = tokio::io::split(a);
        let mut aw = Plain(aw);
        aw.write_all_bytes(&msg_packet(9, true, vec![1]))
            .await
            .unwrap();
        assert!(rb.recv().await.is_none());
        assert!(
            matches!(cb.closed().await, ConnState::Errored(e) if e.contains("unknown channel"))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn pong_timeout_fails_connection() {
        let (a, _b) = tokio::io::duplex(1 << 16);
        let (ar, aw) = tokio::io::split(a);
        let c = MConnConfig {
            ping_interval: Duration::from_secs(2),
            pong_timeout: Duration::from_secs(1),
            ..cfg()
        };
        let (ca, _r) =
            MConnection::start(Plain(ar), Plain(aw), &[ChannelDescriptor::new(1, 1)], c).unwrap();
        assert_eq!(ca.closed().await, ConnState::Errored("pong timeout".into()));
    }

    /// Two connections ping each other on the interval and answer in time:
    /// neither fails with a pong timeout. The clock is paused, so a pong is
    /// never late because the machine is busy.
    #[tokio::test(start_paused = true)]
    async fn pings_flow_between_two_connections_without_a_disconnect() {
        let (a, b) = tokio::io::duplex(1 << 16);
        let (ar, aw) = tokio::io::split(a);
        let (br, bw) = tokio::io::split(b);
        let c = MConnConfig {
            ping_interval: Duration::from_millis(500),
            pong_timeout: Duration::from_millis(300),
            ..cfg()
        };
        let descs = [ChannelDescriptor::new(1, 1)];
        let (ca, _ra) = MConnection::start(Plain(ar), Plain(aw), &descs, c.clone()).unwrap();
        let (cb, _rb) = MConnection::start(Plain(br), Plain(bw), &descs, c).unwrap();
        // Pings go out at 500, 1000 and 1500 ms.
        tokio::time::sleep(Duration::from_millis(1_700)).await;
        for conn in [&ca, &cb] {
            let status = conn.status();
            assert_eq!((status.pings_received, status.pongs_received), (3, 3));
            assert!(conn.is_running());
            assert_eq!(conn.state(), ConnState::Running);
        }
    }

    type PeerReader = Plain<tokio::io::ReadHalf<tokio::io::DuplexStream>>;
    type PeerWriter = Plain<tokio::io::WriteHalf<tokio::io::DuplexStream>>;
    type RawPeer = (
        MConnection,
        mpsc::Receiver<Received>,
        PeerReader,
        PeerWriter,
    );

    /// A connection whose peer side the test writes and reads by hand.
    fn with_raw_peer(descs: &[ChannelDescriptor], config: MConnConfig) -> RawPeer {
        let (a, b) = tokio::io::duplex(1 << 20);
        let (ar, aw) = tokio::io::split(a);
        let (br, bw) = tokio::io::split(b);
        let (conn, rx) = MConnection::start(Plain(ar), Plain(aw), descs, config).unwrap();
        (conn, rx, Plain(br), Plain(bw))
    }

    async fn error_of(conn: &MConnection) -> String {
        match tokio::time::timeout(Duration::from_secs(5), conn.closed())
            .await
            .unwrap()
        {
            ConnState::Errored(e) => e,
            other => panic!("expected an error, got {other:?}"),
        }
    }

    /// A message larger than the channel's receive capacity ends the
    /// connection before the message is delivered; a message of exactly
    /// the capacity is fine. The peer cannot grow the buffer by never
    /// sending the last packet.
    #[tokio::test]
    async fn message_over_the_receive_capacity_ends_the_connection() {
        let descs = [ChannelDescriptor {
            recv_message_capacity: 10,
            ..ChannelDescriptor::new(1, 1)
        }];
        let (conn, mut rx, _pr, mut pw) = with_raw_peer(&descs, cfg());
        pw.write_all_bytes(&msg_packet(1, false, vec![7; 6]))
            .await
            .unwrap();
        pw.write_all_bytes(&msg_packet(1, true, vec![8; 4]))
            .await
            .unwrap();
        assert_eq!(
            rx.recv().await,
            Some((1, [vec![7; 6], vec![8; 4]].concat()))
        );
        assert!(conn.is_running());
        // Eleven bytes in parts, never finished.
        pw.write_all_bytes(&msg_packet(1, false, vec![7; 6]))
            .await
            .unwrap();
        pw.write_all_bytes(&msg_packet(1, false, vec![8; 5]))
            .await
            .unwrap();
        assert_eq!(
            error_of(&conn).await,
            "received message exceeds available capacity: 10 < 11"
        );
        assert_eq!(rx.recv().await, None);
        assert!(!conn.is_running());
        assert!(!conn.send(1, vec![1]).await);
        assert!(!conn.try_send(1, vec![1]));
        assert!(!conn.can_send(1));
    }

    /// A packet that announces more bytes than the largest allowed packet
    /// is refused from its length prefix alone.
    #[tokio::test]
    async fn oversized_packet_is_refused_by_its_length_prefix() {
        let config = MConnConfig {
            max_packet_msg_payload_size: 100,
            ..cfg()
        };
        let limit = max_packet_msg_size(100);
        let (conn, mut rx, _pr, mut pw) = with_raw_peer(&[ChannelDescriptor::new(1, 1)], config);
        // The largest packet is accepted.
        pw.write_all_bytes(&msg_packet(1, true, vec![5; 100]))
            .await
            .unwrap();
        assert_eq!(rx.recv().await, Some((1, vec![5; 100])));
        // One byte more in the prefix, with no body at all.
        let mut prefix = Vec::new();
        crate::secret_connection::put_uvarint(&mut prefix, limit as u64 + 1);
        pw.write_all_bytes(&prefix).await.unwrap();
        assert_eq!(
            error_of(&conn).await,
            format!("message exceeds max size ({} > {limit})", limit + 1)
        );
        assert_eq!(rx.recv().await, None);
    }

    /// Bytes that are not a packet end the connection with the reason:
    /// an empty packet, bytes that do not decode, and a clean close.
    #[tokio::test]
    async fn malformed_packets_and_eof_end_the_connection() {
        for (bytes, want) in [
            (vec![0u8], "unknown message type <nil>"),
            (vec![2, 0xff, 0xff], "failed to decode Protobuf message"),
            (Vec::new(), "EOF"),
        ] {
            let (conn, mut rx, _pr, mut pw) = with_raw_peer(&[ChannelDescriptor::new(1, 1)], cfg());
            pw.write_all_bytes(&bytes).await.unwrap();
            pw.shutdown_bytes().await.unwrap();
            let error = error_of(&conn).await;
            assert!(error.starts_with(want), "{error} (want {want})");
            assert_eq!(rx.recv().await, None);
        }
    }

    /// Parts of messages on different channels may interleave; each
    /// channel reassembles its own message.
    #[tokio::test]
    async fn interleaved_channels_are_reassembled_separately() {
        let descs = [ChannelDescriptor::new(1, 1), ChannelDescriptor::new(2, 1)];
        let (_conn, mut rx, _pr, mut pw) = with_raw_peer(&descs, cfg());
        for packet in [
            msg_packet(1, false, b"one-".to_vec()),
            msg_packet(2, false, b"two-".to_vec()),
            msg_packet(1, false, b"still one-".to_vec()),
            msg_packet(2, true, b"done".to_vec()),
            msg_packet(1, true, b"done".to_vec()),
        ] {
            pw.write_all_bytes(&packet).await.unwrap();
        }
        assert_eq!(rx.recv().await, Some((2, b"two-done".to_vec())));
        assert_eq!(rx.recv().await, Some((1, b"one-still one-done".to_vec())));
    }

    /// A ping is answered with a pong, and both are counted.
    #[tokio::test]
    async fn ping_is_answered_with_pong() {
        let (conn, _rx, mut pr, mut pw) = with_raw_peer(&[ChannelDescriptor::new(1, 1)], cfg());
        pw.write_all_bytes(&ping_packet()).await.unwrap();
        let (body, _) = tokio::time::timeout(Duration::from_secs(5), read_delimited(&mut pr, 64))
            .await
            .unwrap()
            .unwrap();
        let mut expected = pong_packet();
        expected.remove(0);
        assert_eq!(body, expected);
        pw.write_all_bytes(&pong_packet()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while conn.status().pongs_received == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let status = conn.status();
        assert_eq!((status.pings_received, status.pongs_received), (1, 1));
        assert!(conn.is_running());
    }

    /// A connection cannot start with a pong timeout that would never fire
    /// before the next ping, or with a channel that can never be picked.
    #[tokio::test]
    async fn invalid_settings_are_refused_at_start() {
        let start = |descs: Vec<ChannelDescriptor>, config: MConnConfig| {
            let (a, _b) = tokio::io::duplex(64);
            let (ar, aw) = tokio::io::split(a);
            MConnection::start(Plain(ar), Plain(aw), &descs, config).map(|_| ())
        };
        let equal = MConnConfig {
            ping_interval: Duration::from_secs(3),
            pong_timeout: Duration::from_secs(3),
            ..cfg()
        };
        assert_eq!(
            start(vec![ChannelDescriptor::new(1, 1)], equal),
            Err("pongTimeout must be less than pingInterval".into())
        );
        for priority in [0, -1] {
            assert_eq!(
                start(vec![ChannelDescriptor::new(1, priority)], cfg()),
                Err("Channel default priority must be a positive integer".into())
            );
        }
        assert_eq!(start(vec![ChannelDescriptor::new(1, 1)], cfg()), Ok(()));
    }

    /// The send queue is bounded: `try_send` fails when it is full, and
    /// nothing is queued for an unknown channel or a stopped connection.
    #[tokio::test]
    async fn send_queue_is_bounded_and_refuses_unknown_channels() {
        // A peer that never reads: the first message blocks in the writer
        // once the pipe is full, the queue then fills up.
        let (a, _b) = tokio::io::duplex(16);
        let (ar, aw) = tokio::io::split(a);
        let descs = [ChannelDescriptor {
            send_queue_capacity: 2,
            ..ChannelDescriptor::new(1, 1)
        }];
        let (conn, _rx) = MConnection::start(Plain(ar), Plain(aw), &descs, cfg()).unwrap();
        assert!(!conn.try_send(9, vec![1]));
        assert!(!conn.send(9, vec![1]).await);
        assert!(!conn.can_send(9));
        assert!(conn.can_send(1));
        let mut accepted = 0;
        for _ in 0..50 {
            if conn.try_send(1, vec![0; 4096]) {
                accepted += 1;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        // The queue capacity plus what the writer took before it blocked:
        // far fewer than were offered.
        assert!((2..20).contains(&accepted), "{accepted}");
        assert!(!conn.try_send(1, vec![0; 4096]));
        let status = conn.status();
        assert_eq!(status.channels.len(), 1);
        assert_eq!(status.channels[0].id, 1);
        assert_eq!(status.channels[0].send_queue_capacity, 2);
        assert_eq!(status.channels[0].send_queue_size, 2);
        conn.stop();
        assert_eq!(conn.closed().await, ConnState::Stopped);
        assert_eq!(conn.state(), ConnState::Stopped);
        assert!(!conn.try_send(1, vec![1]));
    }

    /// A channel that queues at most `bytes` bytes (and 100 messages).
    fn byte_capped(bytes: usize) -> [ChannelDescriptor; 1] {
        [ChannelDescriptor {
            send_queue_capacity: 100,
            send_queue_capacity_bytes: bytes,
            ..ChannelDescriptor::new(1, 1)
        }]
    }

    /// Admission comes before building a reply. A failed build and a
    /// finished send both release the key for an honest retry.
    #[tokio::test(start_paused = true)]
    async fn replies_are_bounded_and_retryable() {
        let (conn, _rx, mut pr, _pw) = with_raw_peer(&byte_capped(10), cfg());
        let mut builds = 0;
        let mut count = |_| {
            builds += 1;
            Some(vec![0])
        };
        assert!(conn.try_reply(1, b"a", |_| Some(vec![1; 8])));
        assert!(conn.reply_pending(1, b"a"));
        assert!(!conn.try_reply(1, b"a", &mut count));
        assert!(!conn.try_reply(1, b"b", |room| {
            assert_eq!(room, 2);
            None
        }));
        assert!(!conn.try_reply(1, b"b", |_| Some(vec![2; 3])));
        assert!(conn.try_reply(1, b"b", |_| Some(vec![2; 2])));
        assert!(!conn.try_reply(1, b"c", &mut count));
        assert_eq!(builds, 0);
        assert_eq!(conn.status().channels[0].send_queue_bytes, 10);
        for _ in 0..2 {
            read_delimited(&mut pr, 64).await.unwrap();
        }
        assert!(lock(&conn.shared.channels[0].replies).is_empty());
        assert!(!conn.reply_pending(1, b"a"));
        assert!(conn.try_reply(1, b"a", |_| Some(vec![1; 11])));
        conn.stop();
        assert!(lock(&conn.shared.channels[0].replies).is_empty());
    }

    /// A large block may exceed the queue budget. Once a prior message
    /// drains, the block and an eventual retry both arrive intact, even
    /// across multiple writes and a flush stop.
    #[tokio::test(start_paused = true)]
    async fn oversized_reply_can_retry_after_drain() {
        let (a, b) = tokio::io::duplex(MIN_WRITE_BUFFER_SIZE);
        let (ar, aw) = tokio::io::split(a);
        let (br, bw) = tokio::io::split(b);
        let desc = byte_capped(1024);
        let (sender, _rx) = MConnection::start(Plain(ar), Plain(aw), &desc, cfg()).unwrap();
        let (_peer, mut rx) = MConnection::start(Plain(br), Plain(bw), &desc, cfg()).unwrap();
        let block = vec![9; 2 * MIN_WRITE_BUFFER_SIZE];
        let build = |room| (room >= block.len()).then(|| block.clone());
        assert!(sender.try_send(1, vec![1]));
        assert!(!sender.try_reply(1, b"height", build));
        assert_eq!(rx.recv().await, Some((1, vec![1])));
        for drain in [false, true] {
            assert!(sender.try_reply(1, b"height", build));
            assert!(!sender.try_reply(1, b"next", |_| Some(vec![2])));
            if drain {
                sender.flush_stop();
            }
            assert_eq!(rx.recv().await, Some((1, block.clone())));
            assert_eq!(queued_bytes(&sender), 0);
        }
        assert_eq!(sender.state(), ConnState::Stopped);
    }

    /// A snapshot batch can hold its last slot and key while sending the
    /// preceding offers, even with a local discovery request outstanding.
    #[tokio::test(start_paused = true)]
    async fn a_batch_holds_its_key_through_the_last_reply() {
        let desc = [ChannelDescriptor {
            send_queue_capacity: 3,
            send_queue_capacity_bytes: 3,
            ..ChannelDescriptor::new(1, 1)
        }];
        let (conn, _rx, mut pr, _pw) = with_raw_peer(&desc, cfg());
        assert!(conn.try_send(1, vec![0]));
        assert!(conn.try_reply(1, b"offers", |room| {
            assert_eq!(room, 2);
            assert!(!conn.try_reply(1, b"offers", |_| Some(vec![3])));
            assert!(conn.try_send(1, vec![1]));
            assert!(!conn.try_send(1, vec![3]));
            Some(vec![2])
        }));
        for i in 0..3 {
            let (body, _) = read_delimited(&mut pr, 16).await.unwrap();
            assert_eq!(body, msg_packet(1, true, vec![i])[1..]);
        }
        assert!(conn.try_reply(1, b"offers", |_| Some(vec![1])));
        conn.stop();
    }

    /// #1027 item 16 (celestia-core v0.43.2 `reserveSendQueueBytes`): past
    /// the channel's byte limit, `try_send` fails, although the message
    /// count limit has room. The bytes of a message count until its last
    /// packet is written.
    #[tokio::test]
    async fn try_send_fails_past_the_byte_limit() {
        // A peer that never reads: the writer blocks on the first message.
        let (a, _b) = tokio::io::duplex(16);
        let (ar, aw) = tokio::io::split(a);
        let (conn, _rx) =
            MConnection::start(Plain(ar), Plain(aw), &byte_capped(10_000), cfg()).unwrap();
        assert!(conn.try_send(1, vec![0; 4096]));
        assert!(conn.try_send(1, vec![0; 4096]));
        assert!(!conn.try_send(1, vec![0; 4096]), "12288 bytes > 10000");
        assert!(conn.try_send(1, vec![0; 1000]), "9192 bytes fit");
        assert_eq!(conn.status().channels[0].send_queue_bytes, 9192);
        conn.stop();
    }

    /// An empty queue takes a message bigger than the byte limit, so a
    /// large message can still be sent.
    #[tokio::test]
    async fn an_empty_queue_takes_a_message_over_the_byte_limit() {
        let (a, _b) = tokio::io::duplex(16);
        let (ar, aw) = tokio::io::split(a);
        let (conn, _rx) =
            MConnection::start(Plain(ar), Plain(aw), &byte_capped(1000), cfg()).unwrap();
        assert!(conn.try_send(1, vec![0; 4096]));
        assert!(!conn.try_send(1, vec![0; 1]), "not empty any more");
        conn.stop();
    }

    /// `send` waits for byte room (`waitForSendQueueBytes`) and gives up at
    /// the send timeout. The queue is filled until `try_send` is refused:
    /// the writer releases a message's bytes once it has moved the last
    /// packet into its write buffer, as Go does, so the first messages leave
    /// the count before the pipe blocks.
    #[tokio::test(start_paused = true)]
    async fn send_times_out_without_byte_room() {
        let (a, _b) = tokio::io::duplex(16);
        let (ar, aw) = tokio::io::split(a);
        let (conn, _rx) =
            MConnection::start(Plain(ar), Plain(aw), &byte_capped(50_000), cfg()).unwrap();
        // Fill until the writer is blocked on the pipe and the queue stays
        // at the byte limit.
        let mut queued = -1;
        for _ in 0..50 {
            while conn.try_send(1, vec![0; 10_000]) {}
            tokio::time::sleep(Duration::from_millis(200)).await;
            let now = conn.status().channels[0].send_queue_bytes;
            if now == queued {
                break;
            }
            queued = now;
        }
        assert!(queued > 40_000, "{queued}");
        let start = tokio::time::Instant::now();
        assert!(!conn.send(1, vec![0; 10_000]).await);
        assert!(start.elapsed() + SEND_QUEUE_BYTES_POLL_INTERVAL >= DEFAULT_SEND_TIMEOUT);
        assert_eq!(
            conn.status().channels[0].send_queue_bytes,
            queued,
            "nothing leaked"
        );
        conn.stop();
    }

    /// #1027 item 16 review: concurrent `try_send` calls cannot queue more
    /// than the byte limit (the reservation is one compare-and-swap); only
    /// a message on an empty queue may pass it, and these all fit.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_try_sends_stay_within_the_byte_limit() {
        let (a, _b) = tokio::io::duplex(16);
        let (ar, aw) = tokio::io::split(a);
        let (conn, _rx) =
            MConnection::start(Plain(ar), Plain(aw), &byte_capped(10_000), cfg()).unwrap();
        let accepted = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    for _ in 0..200 {
                        if conn.try_send(1, vec![0; 1000]) {
                            accepted.fetch_add(1, Ordering::SeqCst);
                        }
                        let queued = conn.status().channels[0].send_queue_bytes;
                        assert!(queued <= 10_000, "{queued} bytes queued");
                    }
                });
            }
        });
        assert!(accepted.load(Ordering::SeqCst) >= 10);
        assert!(conn.status().channels[0].send_queue_bytes <= 10_000);
        conn.stop();
    }

    /// #1027 item 16 review: a stopped connection releases the bytes of the
    /// messages it still held (queued, or taken by the writer and not
    /// finished), so its count goes back to 0.
    #[tokio::test]
    async fn a_stopped_connection_releases_its_queued_bytes() {
        let (a, _b) = tokio::io::duplex(16);
        let (ar, aw) = tokio::io::split(a);
        let (conn, _rx) =
            MConnection::start(Plain(ar), Plain(aw), &byte_capped(50_000), cfg()).unwrap();
        while conn.try_send(1, vec![0; 10_000]) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert!(conn.status().channels[0].send_queue_bytes > 0);
        conn.stop();
        assert_eq!(conn.closed().await, ConnState::Stopped);
        // The send routine ends after the state changes.
        for _ in 0..100 {
            if conn.status().channels[0].send_queue_bytes == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let status = conn.status();
        assert_eq!(status.channels[0].send_queue_bytes, 0);
        assert_eq!(status.channels[0].send_queue_size, 0);
    }

    /// Codex review on #1063: a `send` cancelled while it waits for a
    /// message slot (it already holds the byte room) releases that room.
    #[tokio::test]
    async fn a_cancelled_send_releases_its_byte_reservation() {
        let (a, _b) = tokio::io::duplex(16);
        let (ar, aw) = tokio::io::split(a);
        let descs = [ChannelDescriptor {
            send_queue_capacity: 1,
            send_queue_capacity_bytes: 1_000_000,
            ..ChannelDescriptor::new(1, 1)
        }];
        let (conn, _rx) = MConnection::start(Plain(ar), Plain(aw), &descs, cfg()).unwrap();
        // Fill the message slot until the writer is blocked and the queue
        // stays full.
        let mut queued = -1;
        for _ in 0..50 {
            while conn.try_send(1, vec![0; 50_000]) {}
            tokio::time::sleep(Duration::from_millis(100)).await;
            let now = conn.status().channels[0].send_queue_bytes;
            if now == queued {
                break;
            }
            queued = now;
        }
        // Waits for a slot with its bytes reserved, then is cancelled.
        let r = tokio::time::timeout(Duration::from_millis(100), conn.send(1, vec![0; 1000])).await;
        assert!(r.is_err(), "the send waited for a slot");
        assert_eq!(conn.status().channels[0].send_queue_bytes, queued);
        conn.stop();
    }

    /// Codex review on #1063: a `send` waiting for byte room when the
    /// connection stops is refused, and nothing is left counted.
    #[tokio::test]
    async fn a_send_waiting_for_room_is_refused_when_the_connection_stops() {
        let (a, _b) = tokio::io::duplex(16);
        let (ar, aw) = tokio::io::split(a);
        let (conn, _rx) =
            MConnection::start(Plain(ar), Plain(aw), &byte_capped(50_000), cfg()).unwrap();
        let conn = std::sync::Arc::new(conn);
        let mut queued = -1;
        for _ in 0..50 {
            while conn.try_send(1, vec![0; 10_000]) {}
            tokio::time::sleep(Duration::from_millis(100)).await;
            let now = conn.status().channels[0].send_queue_bytes;
            if now == queued {
                break;
            }
            queued = now;
        }
        let waiting = {
            let conn = conn.clone();
            tokio::spawn(async move { conn.send(1, vec![0; 10_000]).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        conn.stop();
        assert!(!waiting.await.unwrap(), "refused after the stop");
        // The stop drops queued messages synchronously. The writer releases
        // at most one more message when it observes the stop signal.
        let status = conn.status();
        assert!(status.channels[0].send_queue_bytes <= 10_000, "{status:?}");
        assert!(status.channels[0].send_queue_size <= 1, "{status:?}");
        assert!(!conn.try_send(1, vec![0; 1]));
    }

    /// Codex review on #1063: a message that reaches `enqueue` after the
    /// connection stopped (its sender checked `running` just before the
    /// stop) is refused, and its reservation is released.
    #[tokio::test]
    async fn an_enqueue_after_the_stop_is_refused() {
        let (a, _b) = tokio::io::duplex(1 << 16);
        let (ar, aw) = tokio::io::split(a);
        let (conn, _rx) =
            MConnection::start(Plain(ar), Plain(aw), &byte_capped(50_000), cfg()).unwrap();
        let c = &conn.shared.channels[0];
        let reserved = c.reserve(1000).unwrap();
        assert!(c.space.try_acquire().is_ok_and(|p| {
            p.forget();
            true
        }));
        conn.stop();
        assert_eq!(conn.closed().await, ConnState::Stopped);
        assert!(!conn.enqueue(0, vec![0; 1000], reserved, None));
        assert_eq!(queued_bytes(&conn), 0);
        assert_eq!(conn.status().channels[0].send_queue_size, 0);
    }

    /// The byte count of channel 1, read directly.
    fn queued_bytes(conn: &MConnection) -> i64 {
        conn.shared.channels[0].queued_bytes.load(Ordering::SeqCst)
    }

    /// A peer that reads everything, with random stalls.
    async fn stalling_reader(mut r: tokio::io::ReadHalf<tokio::io::DuplexStream>, seed: u64) {
        use rand::{Rng, SeedableRng};
        use tokio::io::AsyncReadExt;
        let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
        let mut buf = vec![0u8; 8192];
        loop {
            if rng.random_bool(0.2) {
                tokio::time::sleep(Duration::from_millis(rng.random_range(1..30))).await;
            }
            match r.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
        }
    }

    /// 40 sends of random sizes on channel 1: half `try_send`, half `send`
    /// that may be cancelled while it waits.
    async fn random_sends(conn: std::sync::Arc<MConnection>, seed: u64, max_msg: usize) {
        use rand::{Rng, SeedableRng};
        let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
        for _ in 0..40 {
            let msg = vec![7; rng.random_range(1..=max_msg)];
            if rng.random_bool(0.5) {
                let _ = conn.try_send(1, msg);
            } else {
                let wait = Duration::from_millis(rng.random_range(0..40));
                let _ = tokio::time::timeout(wait, conn.send(1, msg)).await;
            }
        }
    }

    /// One seeded run of [`byte_count_invariant_under_random_load`].
    async fn byte_count_stress(seed: u64) {
        use rand::{Rng, SeedableRng};
        const LIMIT: usize = 64 * 1024;
        const MESSAGE_BYTES_MAX: usize = 20_000;
        let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
        // A peer that reads with random stalls (the writer stalls with it).
        let (a, b) = tokio::io::duplex(4096);
        let (ar, aw) = tokio::io::split(a);
        let (br, _bw) = tokio::io::split(b);
        let reader = tokio::spawn(stalling_reader(br, rng.random::<u64>()));
        let descs = [ChannelDescriptor {
            send_queue_capacity: 8,
            send_queue_capacity_bytes: LIMIT,
            ..ChannelDescriptor::new(1, 1)
        }];
        let (conn, _rx) = MConnection::start(Plain(ar), Plain(aw), &descs, cfg()).unwrap();
        let conn = std::sync::Arc::new(conn);
        let stop_at = rng.random_range(0..3u8); // 0: never, 1: stop, 2: flush stop
        let done = std::sync::Arc::new(AtomicBool::new(false));
        // A sampler checks the bounds while the senders run.
        let sampler = {
            let (conn, done) = (conn.clone(), done.clone());
            tokio::spawn(async move {
                while !done.load(Ordering::SeqCst) {
                    let q = queued_bytes(&conn);
                    assert!(q >= 0, "negative byte count {q}");
                    assert!(
                        usize::try_from(q).unwrap() <= LIMIT + MESSAGE_BYTES_MAX,
                        "{q} bytes queued"
                    );
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
        };
        let senders: Vec<_> = (0..8)
            .map(|_| {
                tokio::spawn(random_sends(
                    conn.clone(),
                    rng.random::<u64>(),
                    MESSAGE_BYTES_MAX,
                ))
            })
            .collect();
        if stop_at != 0 {
            tokio::time::sleep(Duration::from_millis(rng.random_range(0..200))).await;
            if stop_at == 1 {
                conn.stop();
            } else {
                conn.flush_stop();
            }
        }
        for s in senders {
            s.await.unwrap();
        }
        if stop_at == 0 {
            // Quiescence: everything queued is written, nothing is left
            // counted by failed or cancelled sends.
            for _ in 0..500 {
                if conn.status().channels[0].send_queue_size == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(conn.status().channels[0].send_queue_size, 0, "seed {seed}");
            assert_eq!(
                queued_bytes(&conn),
                0,
                "seed {seed}: bytes left after quiescence"
            );
            conn.stop();
        }
        done.store(true, Ordering::SeqCst);
        sampler.await.unwrap();
        // After the stop and the send routine's end, nothing is counted.
        let _ = conn.closed().await;
        for _ in 0..500 {
            if queued_bytes(&conn) == 0 && conn.status().channels[0].send_queue_size == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            queued_bytes(&conn),
            0,
            "seed {seed} stop {stop_at}: bytes left after stop"
        );
        assert_eq!(conn.status().channels[0].send_queue_size, 0, "seed {seed}");
        reader.abort();
    }

    /// #1063 review: the byte count's invariant under random load. Seeded
    /// runs of 8 tasks doing `send`/`try_send` with random sizes, random
    /// cancellation of waiting sends, a peer that stalls at random, and a
    /// stop or flush stop at a random point (or none). The count is never
    /// negative or above the limit plus one message, is 0 once everything
    /// queued is written, and is 0 after a stop.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn byte_count_invariant_under_random_load() {
        for seed in 0..8 {
            tokio::time::timeout(Duration::from_secs(20), byte_count_stress(seed))
                .await
                .unwrap_or_else(|_| panic!("seed {seed} did not finish"));
        }
    }

    /// Written messages release their bytes, and a waiting `send` gets the
    /// room: many messages over the limit go through to a reading peer.
    #[tokio::test]
    async fn written_messages_release_their_bytes() {
        let (a, b) = tokio::io::duplex(1 << 20);
        let (ar, aw) = tokio::io::split(a);
        let (br, bw) = tokio::io::split(b);
        let descs = byte_capped(10_000);
        let (ca, _ra) = MConnection::start(Plain(ar), Plain(aw), &descs, cfg()).unwrap();
        let (_cb, mut rb) = MConnection::start(Plain(br), Plain(bw), &descs, cfg()).unwrap();
        for i in 0..20u8 {
            assert!(ca.send(1, vec![i; 4096]).await, "message {i}");
        }
        for i in 0..20u8 {
            assert_eq!(rb.recv().await, Some((1, vec![i; 4096])));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(ca.status().channels[0].send_queue_bytes, 0);
        ca.stop();
    }

    /// A stop is not lost when it comes before the connection's routines
    /// first run: the peer sees the close at once. (It used to see it only
    /// when the next statistics tick ended the send routine.)
    #[tokio::test(start_paused = true)]
    async fn a_stop_right_after_start_closes_the_connection() {
        let (conn, _rx, mut pr, _pw) = with_raw_peer(&[ChannelDescriptor::new(1, 1)], cfg());
        // No await since the start: neither routine has run yet.
        conn.stop();
        let stopped = Instant::now();
        let err = read_delimited(&mut pr, 1024).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
        assert_eq!(stopped.elapsed(), Duration::ZERO);
        assert_eq!(conn.closed().await, ConnState::Stopped);
    }

    /// Likewise for `flush_stop`: the queued message goes out and the peer
    /// sees the close at once. (The send routine used to miss the stop and
    /// keep the connection open until a ping went without its pong.)
    #[tokio::test(start_paused = true)]
    async fn a_flush_stop_right_after_start_sends_the_queue_and_closes() {
        let descs = [ChannelDescriptor {
            send_queue_capacity: 10,
            ..ChannelDescriptor::new(1, 1)
        }];
        let (conn, _rx, mut pr, _pw) = with_raw_peer(&descs, cfg());
        // No await since the start: neither routine has run yet.
        assert!(conn.try_send(1, b"last".to_vec()));
        conn.flush_stop();
        let stopped = Instant::now();
        let (body, _) = read_delimited(&mut pr, 1024).await.unwrap();
        let mut expected = msg_packet(1, true, b"last".to_vec());
        expected.remove(0);
        assert_eq!(body, expected);
        let err = read_delimited(&mut pr, 1024).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
        // The rate limiter may take its 1 ms step after the message.
        assert!(stopped.elapsed() <= Duration::from_millis(1));
        assert_eq!(conn.closed().await, ConnState::Stopped);
    }

    /// `flush_stop` never drops the message queued just before it. The
    /// send routine used to lose it when it looked at the stop between the
    /// two steps of `stop_with`, about once in 20,000 tries here. The test
    /// cannot fail by chance; without the fix it fails most of the time.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn flush_stop_never_drops_the_message_queued_before_it() {
        let descs = [ChannelDescriptor {
            send_queue_capacity: 10,
            ..ChannelDescriptor::new(1, 1)
        }];
        let mut expected = msg_packet(1, true, b"last".to_vec());
        expected.remove(0);
        for i in 0..30_000u32 {
            let (conn, _rx, mut pr, _pw) = with_raw_peer(&descs, cfg());
            // Let the routines start, so the stop below meets the send
            // routine at work on the message.
            tokio::task::yield_now().await;
            assert!(conn.send(1, b"last".to_vec()).await);
            // Vary the distance between the message and the stop.
            match i % 3 {
                0 => tokio::task::yield_now().await,
                1 => (0..i % 200).for_each(|_| std::hint::spin_loop()),
                _ => {}
            }
            conn.flush_stop();
            let (body, _) = read_delimited(&mut pr, 1024)
                .await
                .unwrap_or_else(|e| panic!("try {i}: the message was dropped: {e}"));
            assert_eq!(body, expected, "try {i}");
        }
    }

    /// `flush_stop` sends what is queued before the connection stops.
    #[tokio::test]
    async fn flush_stop_sends_the_queued_messages_first() {
        let descs = [ChannelDescriptor {
            send_queue_capacity: 10,
            ..ChannelDescriptor::new(1, 1)
        }];
        let (conn, _rx, mut pr, _pw) = with_raw_peer(&descs, cfg());
        for i in 0..5u8 {
            assert!(conn.try_send(1, vec![i; 3]));
        }
        conn.flush_stop();
        for i in 0..5u8 {
            let (body, _) =
                tokio::time::timeout(Duration::from_secs(5), read_delimited(&mut pr, 1024))
                    .await
                    .unwrap()
                    .unwrap();
            let mut expected = msg_packet(1, true, vec![i; 3]);
            expected.remove(0);
            assert_eq!(body, expected, "{i}");
        }
        assert_eq!(conn.closed().await, ConnState::Stopped);
    }

    /// Records how the send routine closed its writer.
    #[derive(Clone, Default)]
    struct CloseLog(Arc<Mutex<Vec<&'static str>>>);

    /// Stalls in one of the two transport operations, then records how the
    /// connection closes and when the writer is released.
    struct StalledWriter {
        flush: bool,
        started: Arc<Notify>,
        released: Arc<Notify>,
        log: CloseLog,
    }

    impl Drop for StalledWriter {
        fn drop(&mut self) {
            self.released.notify_one();
        }
    }

    impl ByteWrite for StalledWriter {
        async fn write_all_bytes(&mut self, _: &[u8]) -> std::io::Result<()> {
            if self.flush {
                return Ok(());
            }
            self.started.notify_one();
            std::future::pending().await
        }

        async fn flush_bytes(&mut self) -> std::io::Result<()> {
            self.started.notify_one();
            std::future::pending().await
        }

        fn shutdown_bytes(
            &mut self,
        ) -> impl std::future::Future<Output = std::io::Result<()>> + Send {
            self.log.shutdown_bytes()
        }

        fn abort_bytes(&mut self) -> impl std::future::Future<Output = std::io::Result<()>> + Send {
            self.log.abort_bytes()
        }
    }

    /// Ordinary writes and graceful drains have deadlines. Explicit stops
    /// and read errors must release the writer without waiting for either.
    #[tokio::test(start_paused = true)]
    async fn stalled_io_is_cancelled_and_releases_the_writer() {
        for flush in [true, false] {
            for quit in [
                Some(Quit::Stop),
                Some(Quit::FlushStop),
                Some(Quit::Running),
                None,
            ] {
                let (reader, peer) = tokio::io::duplex(16);
                let writer = StalledWriter {
                    flush,
                    started: Arc::default(),
                    released: Arc::default(),
                    log: CloseLog::default(),
                };
                let started = writer.started.clone();
                let released = writer.released.clone();
                let log = writer.log.clone();
                let (conn, _rx) =
                    MConnection::start(Plain(reader), writer, &byte_capped(400_000), cfg())
                        .unwrap();
                let size = if flush { 10 } else { 2 * MIN_WRITE_BUFFER_SIZE };
                assert!(conn.try_reply(1, b"a", |_| Some(vec![1; size])));
                tokio::time::timeout(Duration::from_secs(1), started.notified())
                    .await
                    .unwrap();
                if !flush {
                    assert!(!conn.try_reply(1, b"a", |_| Some(vec![2])));
                }
                let mut wait = Duration::from_secs(1);
                match quit {
                    Some(Quit::Stop) => conn.stop(),
                    Some(Quit::FlushStop) => {
                        conn.flush_stop();
                        wait += WRITE_TIMEOUT;
                    }
                    Some(Quit::Running) => wait += WRITE_TIMEOUT,
                    None => drop(peer),
                }
                tokio::time::timeout(wait, released.notified())
                    .await
                    .unwrap();
                assert_eq!(log.wait().await, vec!["abort"]);
                assert_eq!(conn.status().channels[0].send_queue_bytes, 0);
                assert!(lock(&conn.shared.channels[0].replies).is_empty());
                if quit == Some(Quit::Running) {
                    let err = if flush {
                        "flush timeout"
                    } else {
                        "write timeout"
                    };
                    assert_eq!(conn.state(), ConnState::Errored(err.to_owned()));
                }
            }
        }
    }

    impl ByteWrite for CloseLog {
        fn write_all_bytes(
            &mut self,
            _: &[u8],
        ) -> impl std::future::Future<Output = std::io::Result<()>> + Send {
            std::future::ready(Ok(()))
        }
        fn flush_bytes(&mut self) -> impl std::future::Future<Output = std::io::Result<()>> + Send {
            std::future::ready(Ok(()))
        }
        fn shutdown_bytes(
            &mut self,
        ) -> impl std::future::Future<Output = std::io::Result<()>> + Send {
            lock(&self.0).push("shutdown");
            std::future::ready(Ok(()))
        }
        fn abort_bytes(&mut self) -> impl std::future::Future<Output = std::io::Result<()>> + Send {
            lock(&self.0).push("abort");
            std::future::ready(Ok(()))
        }
    }

    impl CloseLog {
        async fn wait(&self) -> Vec<&'static str> {
            for _ in 0..1000 {
                let got = lock(&self.0).clone();
                if !got.is_empty() {
                    return got;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            Vec::new()
        }
    }

    fn start_logged(c: MConnConfig) -> (MConnection, CloseLog, tokio::io::DuplexStream) {
        let (a, b) = tokio::io::duplex(1 << 16);
        let (ar, _) = tokio::io::split(a);
        let log = CloseLog::default();
        let (conn, _r) =
            MConnection::start(Plain(ar), log.clone(), &[ChannelDescriptor::new(1, 1)], c).unwrap();
        (conn, log, b)
    }

    /// A requested `Stop` closes with a FIN, as Go's `conn.Close` does. A
    /// RST here makes a Go peer log "connection reset by peer" on every
    /// ordinary disconnect (shutdown, duplicate peer, reactor removal).
    #[tokio::test]
    async fn stop_shuts_writer_down_gracefully() {
        let (conn, log, _peer) = start_logged(cfg());
        conn.stop();
        assert_eq!(log.wait().await, vec!["shutdown"]);
    }

    #[tokio::test]
    async fn flush_stop_shuts_writer_down_gracefully() {
        let (conn, log, _peer) = start_logged(cfg());
        conn.flush_stop();
        assert_eq!(log.wait().await, vec!["shutdown"]);
    }

    /// A read-side failure resets the socket too. It reaches the send
    /// routine only through `stop_with`, which must publish `Errored`
    /// before it wakes that routine.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn read_error_aborts_writer() {
        for _ in 0..500 {
            let (conn, log, peer) = start_logged(cfg());
            drop(peer);
            assert!(matches!(conn.closed().await, ConnState::Errored(_)));
            assert_eq!(log.wait().await, vec!["abort"]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn error_aborts_writer() {
        let c = MConnConfig {
            ping_interval: Duration::from_secs(2),
            pong_timeout: Duration::from_secs(1),
            ..cfg()
        };
        let (conn, log, _peer) = start_logged(c);
        assert_eq!(
            conn.closed().await,
            ConnState::Errored("pong timeout".into())
        );
        assert_eq!(log.wait().await, vec!["abort"]);
    }
}
