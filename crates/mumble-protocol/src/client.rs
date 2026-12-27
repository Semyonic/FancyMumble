//! Client orchestrator - the async event loop that ties everything together.
//!
//! Spawns independent tasks for TCP reading, UDP reading, and a periodic
//! ping timer, all feeding into the priority work queue. The main loop
//! drains the queue and dispatches each item.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};
use tracing::{debug, error, info, trace, warn};

use crate::command::{BoxedCommand, CommandAction};
use crate::error::{Error, Result};
use crate::event::EventHandler;
use crate::fancy_codec::{self, FancyCodec};
use crate::message::{ControlMessage, ServerMessage, UdpMessage};
use crate::transport::ocb2::Ocb2CryptState;
use crate::proto::mumble_tcp;
use crate::state::ServerState;
use crate::transport::tcp::{TcpConfig, TcpTransport};
use crate::transport::udp::{CryptState, UdpConfig, UdpTransport};
use crate::work_queue::{self, WorkItem, WorkQueueSender};

/// The Mumble protocol version advertised to the server.
///
/// The server uses this to decide which features to enable (e.g. channel
/// listen requires >= 1.4, protobuf audio requires >= 1.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MumbleVersion {
    /// Major version component (e.g. **1** in 1.6.0).
    pub major: u16,
    /// Minor version component (e.g. **6** in 1.6.0).
    pub minor: u16,
    /// Patch version component (e.g. **0** in 1.6.0).
    pub patch: u16,
}

impl MumbleVersion {
    /// Create a new version from major/minor/patch components.
    pub const fn new(major: u16, minor: u16, patch: u16) -> Self {
        Self { major, minor, patch }
    }

    /// Legacy v1 encoding: `(major << 16) | (minor << 8) | patch`.
    pub const fn encode_v1(self) -> u32 {
        ((self.major as u32) << 16) | ((self.minor as u32) << 8) | (self.patch as u32)
    }

    /// v2 encoding: `(major << 48) | (minor << 32) | (patch << 16)`.
    pub const fn encode_v2(self) -> u64 {
        ((self.major as u64) << 48) | ((self.minor as u64) << 32) | ((self.patch as u64) << 16)
    }
}

impl std::fmt::Display for MumbleVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

impl Default for MumbleVersion {
    fn default() -> Self {
        Self::new(1, 6, 0)
    }
}

/// Top-level configuration for the Mumble client.
#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// TCP transport configuration (host, port, TLS).
    pub tcp: TcpConfig,
    /// UDP transport configuration (host, port).
    pub udp: UdpConfig,
    /// Interval between keep-alive TCP pings.
    pub ping_interval: Duration,
    /// Mumble protocol version advertised to the server.
    pub version: MumbleVersion,
    /// When true, always send audio via TCP tunnel even if UDP is available.
    pub force_tcp: bool,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            tcp: TcpConfig::default(),
            udp: UdpConfig::default(),
            ping_interval: Duration::from_secs(5),
            version: MumbleVersion::default(),
            force_tcp: false,
        }
    }
}

/// Lock-free counters for outbound audio transport health and OCB2 resyncs.
#[derive(Debug, Default)]
pub struct OutboundTransportStats {
    /// Total outbound audio packets sent over UDP.
    pub udp_audio_sent: AtomicU64,
    /// Total outbound audio packets sent over the TCP tunnel.
    pub tcp_audio_sent: AtomicU64,
    /// Outbound UDP audio sends that fell back to TCP (`WouldBlock` or error).
    pub udp_send_fallbacks: AtomicU64,
    /// Outbound audio packets dropped because the TCP tunnel queue was full.
    pub tcp_tunnel_dropped: AtomicU64,
    /// Empty `CryptSetup` resync requests received from the server.
    pub server_resync_requests: AtomicU64,
    /// `CryptSetup` replies carrying `client_nonce` sent back to the server.
    pub client_nonce_resyncs_sent: AtomicU64,
    /// UDP ping replies received from the server.
    pub udp_pongs_received: AtomicU64,
    /// TCP `Ping` replies received from the server.
    pub server_ping_replies: AtomicU64,
    /// Server-reported count of good UDP packets received from this client.
    pub server_udp_good: AtomicU32,
    /// Server-reported count of late UDP packets received from this client.
    pub server_udp_late: AtomicU32,
    /// Server-reported count of lost UDP packets from this client.
    pub server_udp_lost: AtomicU32,
    /// Server-reported count of UDP resyncs for this client.
    pub server_udp_resync: AtomicU32,
    /// Local client count of good UDP packets decrypted from the server.
    pub client_udp_good: AtomicU32,
    /// Whether the UDP transport is currently active for outbound audio.
    pub udp_active: AtomicBool,
    /// Whether audio is currently routed via automatic TCP fallback because UDP failed.
    pub udp_fallback_active: AtomicBool,
    /// Number of automatic fallbacks from UDP to TCP tunnel.
    pub udp_fallbacks: AtomicU64,
    /// Number of automatic recoveries from TCP fallback back to UDP.
    pub udp_recoveries: AtomicU64,
    /// Total inbound UDP packets that failed OCB2 decryption.
    pub rx_decrypt_errors: AtomicU64,
    /// Number of `CryptSetup` resync requests sent by the UDP reader.
    pub rx_resyncs_requested: AtomicU64,
    /// Number of server-supplied decrypt nonces applied by the UDP reader.
    pub rx_resyncs_applied: AtomicU64,
}

/// Handle returned to callers for submitting commands into the running client.
#[derive(Debug, Clone)]
pub struct ClientHandle {
    cmd_tx: mpsc::Sender<BoxedCommand>,
    force_tcp_tx: watch::Sender<bool>,
    audio_out_tx: mpsc::Sender<UdpMessage>,
    transport_stats: Arc<OutboundTransportStats>,
}

impl ClientHandle {
    /// Submit a command to the running client.
    ///
    /// The command carries its own data and will produce the right protocol
    /// messages when processed by the event loop.
    pub async fn send<C: CommandAction>(&self, cmd: C) -> Result<()> {
        self.cmd_tx
            .send(Box::new(cmd))
            .await
            .map_err(|_| Error::QueueClosed)
    }

    /// Submit an outbound audio packet on the high-priority audio channel.
    ///
    /// Unlike [`send`], this bypasses the command queue and is drained at
    /// the same priority as inbound UDP, so audio is never starved by
    /// control traffic.  Non-blocking: drops the packet if the channel is
    /// full.
    pub fn send_audio(&self, msg: UdpMessage) -> Result<()> {
        self.audio_out_tx.try_send(msg).map_err(|e| match e {
            mpsc::error::TrySendError::Full(_) => {
                Error::InvalidState("audio channel full".into())
            }
            mpsc::error::TrySendError::Closed(_) => Error::QueueClosed,
        })
    }

    /// Toggle force-TCP mode at runtime.
    ///
    /// `true` sends audio through the TCP tunnel.  The UDP socket stays open
    /// so that `false` can return to UDP once a ping echo confirms the path.
    pub fn set_force_tcp(&self, force: bool) {
        // watch::Sender::send only fails if all receivers are dropped,
        // which means the event loop has already exited.
        let _ = self.force_tcp_tx.send(force);
    }

    /// Lock-free counters for outbound audio transport health and OCB2 resyncs.
    pub fn transport_stats(&self) -> Arc<OutboundTransportStats> {
        Arc::clone(&self.transport_stats)
    }
}

/// Build and run the Mumble client.
///
/// Returns a [`ClientHandle`] for submitting commands and a `JoinHandle`
/// for the main event loop task.
pub async fn run<H: EventHandler>(
    config: ClientConfig,
    handler: H,
) -> Result<(ClientHandle, tokio::task::JoinHandle<()>)> {
    // 1. Connect TCP - a single attempt.  Retry/backoff is owned by the
    //    caller (the desktop app's auto-reconnect loop drives retries with a
    //    growing Fibonacci delay).  Doing it here as well meant every caller
    //    "attempt" silently fanned out into several fixed-delay TCP tries,
    //    which slowed the visible reconnect cadence and contradicted the
    //    caller's backoff schedule.  Fail fast and let the caller decide.
    let mut tcp = TcpTransport::connect(&config.tcp).await?;
    info!("TCP connected to {}:{}", config.tcp.server_host, config.tcp.server_port);

    // 2. Send the Version message FIRST - before anything else touches the
    //    stream.  The server requires version >= 1.4 for channel listen.
    let ver = config.version;
    let version_msg = ControlMessage::Version(mumble_tcp::Version {
        version_v1: Some(ver.encode_v1()),
        version_v2: Some(ver.encode_v2()),
        release: Some(format!("FancyMumble {}", env!("CARGO_PKG_VERSION"))),
        os: Some(std::env::consts::OS.into()),
        os_version: None,
        // Announce Fancy Mumble extension support, version derived from Cargo.toml.
        // The server responds with its own fancy_version if it supports them.
        fancy_version: Some(crate::FANCY_VERSION),
    });
    tcp.send(&version_msg).await?;
    info!("Version {ver} sent");

    let tcp_peer_addr = tcp.peer_addr();
    let (tcp_reader, tcp_writer) = tcp.split();

    // 2. Create work queue
    let (wq_sender, wq_receiver, audio_out_rx) = work_queue::create();

    // 3. Build client handle (for external command submission)
    let (ext_cmd_tx, ext_cmd_rx) = mpsc::channel::<BoxedCommand>(32);
    let (force_tcp_tx, force_tcp_rx) = watch::channel(config.force_tcp);
    let transport_stats = Arc::new(OutboundTransportStats::default());
    let client_handle = ClientHandle {
        cmd_tx: ext_cmd_tx,
        force_tcp_tx,
        audio_out_tx: wq_sender.audio_sender(),
        transport_stats: Arc::clone(&transport_stats),
    };

    // 4. Spawn the main event loop
    let ping_interval = config.ping_interval;
    let udp_config = config.udp;

    let join = tokio::spawn(async move {
        if let Err(e) = event_loop(
            handler,
            tcp_reader,
            tcp_writer,
            tcp_peer_addr,
            udp_config,
            force_tcp_rx,
            wq_sender,
            wq_receiver,
            audio_out_rx,
            ext_cmd_rx,
            ping_interval,
            transport_stats,
        )
        .await
        {
            error!("client event loop error: {e}");
        }
        warn!("client event loop task exiting");
    });

    Ok((client_handle, join))
}

// -- Event loop -----------------------------------------------------

#[allow(clippy::too_many_arguments, reason = "protocol event loop requires all transport handles")]
async fn event_loop<H: EventHandler>(
    mut handler: H,
    tcp_reader: crate::transport::tcp::TcpReader,
    tcp_writer: crate::transport::tcp::TcpWriter,
    tcp_peer_addr: Option<std::net::SocketAddr>,
    udp_config: UdpConfig,
    mut force_tcp_rx: watch::Receiver<bool>,
    wq_sender: WorkQueueSender,
    mut wq_receiver: work_queue::WorkQueueReceiver,
    mut audio_out_rx: mpsc::Receiver<UdpMessage>,
    ext_cmd_rx: mpsc::Receiver<BoxedCommand>,
    ping_interval: Duration,
    transport_stats: Arc<OutboundTransportStats>,
) -> Result<()> {
    let mut state = ServerState::new();
    let state_decrypt_stats = state.decrypt_stats.clone();
    let (outbound_tx, outbound_rx) = mpsc::channel::<ControlMessage>(64);
    let mut tasks = EventLoopTasks {
        tcp_writer: tokio::spawn(tcp_writer_loop(tcp_writer, outbound_rx)),
        tcp_reader: tokio::spawn(tcp_reader_loop(tcp_reader, wq_sender.clone())),
        ping: tokio::spawn(ping_loop(
            outbound_tx.clone(),
            state.ping_stats.clone(),
            state.decrypt_stats.clone(),
            ping_interval,
        )),
        cmd_forwarder: tokio::spawn(cmd_forwarder_loop(ext_cmd_rx, wq_sender.clone())),
        tcp_reader_alive: true,
        tcp_writer_alive: true,
    };

    let mut codec: Box<dyn FancyCodec> = Box::new(fancy_codec::LegacyCodec);
    let mut udp_sender: Option<UdpSender> = None;
    let mut udp_reader_task: Option<tokio::task::JoinHandle<()>> = None;
    let mut udp_resync_tx: Option<mpsc::Sender<Vec<u8>>> = None;
    let mut stored_crypto: Option<StoredCrypto> = None;
    let mut force_tcp = *force_tcp_rx.borrow();
    let mut udp_liveness = UdpLivenessState::default();

    info!("entering main event loop");
    let mut outbound_audio_count: u64 = 0;
    let mut loop_iteration: u64 = 0;
    let mut last_tcp_recv = tokio::time::Instant::now();
    let mut liveness_interval = tokio::time::interval(UDP_PING_INTERVAL);
    liveness_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let _ = liveness_interval.tick().await;

    loop {
        loop_iteration += 1;
        let Some(item) = select_next_work_item(
            &mut wq_receiver,
            &mut audio_out_rx,
            &mut force_tcp_rx,
            &mut force_tcp,
            &mut tasks,
            &mut udp_sender,
            &mut udp_reader_task,
            &mut udp_resync_tx,
            &mut stored_crypto,
            &mut udp_liveness,
            &outbound_tx,
            &mut outbound_audio_count,
            &state,
            &udp_config,
            tcp_peer_addr,
            &wq_sender,
            &transport_stats,
            &mut handler,
            &mut liveness_interval,
            last_tcp_recv,
        )
        .await
        else {
            continue;
        };
        if matches!(item, WorkItem::ServerMessage(ServerMessage::Control(_))) {
            last_tcp_recv = tokio::time::Instant::now();
        }
        let mut ctx = EventLoopCtx {
            handler: &mut handler, state: &mut state, outbound_tx: &outbound_tx,
            codec: &mut codec, udp_sender: &mut udp_sender,
            udp_reader_task: &mut udp_reader_task, udp_resync_tx: &mut udp_resync_tx,
            stored_crypto: &mut stored_crypto, decrypt_stats: state_decrypt_stats.clone(),
            udp_config: &udp_config, tcp_peer_addr, wq_sender: &wq_sender,
            force_tcp, transport_stats: &transport_stats, udp_liveness: &mut udp_liveness,
        };
        if ctx.dispatch_item(item, loop_iteration).await == LoopAction::Break {
            break;
        }
    }

    tasks.abort_all(udp_reader_task.as_ref());
    debug!("all sub-tasks aborted");
    Ok(())
}

struct EventLoopTasks {
    tcp_writer: tokio::task::JoinHandle<()>,
    tcp_reader: tokio::task::JoinHandle<()>,
    ping: tokio::task::JoinHandle<()>,
    cmd_forwarder: tokio::task::JoinHandle<()>,
    tcp_reader_alive: bool,
    tcp_writer_alive: bool,
}

impl EventLoopTasks {
    fn abort_all(&self, udp_reader_task: Option<&tokio::task::JoinHandle<()>>) {
        self.ping.abort();
        self.cmd_forwarder.abort();
        if self.tcp_reader_alive {
            self.tcp_reader.abort();
        }
        if self.tcp_writer_alive {
            self.tcp_writer.abort();
        }
        if let Some(task) = udp_reader_task {
            task.abort();
        }
    }
}

#[allow(clippy::too_many_arguments, reason = "selects across all transport channels and liveness timers")]
async fn select_next_work_item<H: EventHandler>(
    wq_receiver: &mut work_queue::WorkQueueReceiver,
    audio_out_rx: &mut mpsc::Receiver<UdpMessage>,
    force_tcp_rx: &mut watch::Receiver<bool>,
    force_tcp: &mut bool,
    tasks: &mut EventLoopTasks,
    udp_sender: &mut Option<UdpSender>,
    udp_reader_task: &mut Option<tokio::task::JoinHandle<()>>,
    udp_resync_tx: &mut Option<mpsc::Sender<Vec<u8>>>,
    stored_crypto: &mut Option<StoredCrypto>,
    udp_liveness: &mut UdpLivenessState,
    outbound_tx: &mpsc::Sender<ControlMessage>,
    outbound_audio_count: &mut u64,
    state: &ServerState,
    udp_config: &UdpConfig,
    tcp_peer_addr: Option<std::net::SocketAddr>,
    wq_sender: &WorkQueueSender,
    transport_stats: &Arc<OutboundTransportStats>,
    handler: &mut H,
    liveness_interval: &mut tokio::time::Interval,
    last_tcp_recv: tokio::time::Instant,
) -> Option<WorkItem> {
    tokio::select! {
        biased;
        item = wq_receiver.recv() => Some(item),
        Some(msg) = audio_out_rx.recv() => {
            handle_outbound_audio_msg(
                &msg, udp_sender, udp_liveness, outbound_tx, outbound_audio_count,
                state.connection.supports_protobuf_audio(), transport_stats, handler,
            );
            None
        }
        Ok(()) = force_tcp_rx.changed() => {
            let new_force = *force_tcp_rx.borrow_and_update();
            if new_force != *force_tcp {
                *force_tcp = new_force;
                handle_force_tcp_change(
                    *force_tcp, stored_crypto, udp_config, tcp_peer_addr, wq_sender,
                    udp_sender, udp_reader_task, udp_resync_tx, outbound_tx,
                    &state.decrypt_stats, handler,
                    state.connection.supports_protobuf_audio(), transport_stats, udp_liveness,
                ).await;
            }
            None
        }
        result = await_optional_task(udp_reader_task), if udp_reader_task.is_some() => {
            // The reader survives socket errors, so this is a bug or a panic.  Do
            // not start over with the login nonces: the server would reject
            // the packets, and reusing nonces breaks the encryption.
            error!("UDP reader exited: {result:?}; using the TCP tunnel for the rest of the session");
            *udp_reader_task = None;
            *udp_sender = None;
            *udp_resync_tx = None;
            *stored_crypto = None;
            trigger_udp_fallback(
                udp_liveness, transport_stats, outbound_tx,
                state.connection.supports_protobuf_audio(), handler,
            );
            None
        }
        _ = liveness_interval.tick() => {
            if last_tcp_recv.elapsed() >= TCP_RECV_TIMEOUT {
                warn!("TCP control channel silent for {:?}, disconnecting", TCP_RECV_TIMEOUT);
                return Some(WorkItem::Shutdown);
            }
            check_udp_liveness(
                *force_tcp, stored_crypto, udp_config, tcp_peer_addr, wq_sender,
                outbound_tx, udp_sender, udp_reader_task, udp_resync_tx,
                &state.decrypt_stats, handler,
                state.connection.supports_protobuf_audio(), transport_stats, udp_liveness,
            ).await;
            None
        }
        result = &mut tasks.tcp_reader, if tasks.tcp_reader_alive => {
            tasks.tcp_reader_alive = false;
            warn!("TCP reader ended unexpectedly: {result:?}");
            Some(WorkItem::Shutdown)
        }
        result = &mut tasks.tcp_writer, if tasks.tcp_writer_alive => {
            tasks.tcp_writer_alive = false;
            warn!("TCP writer ended unexpectedly: {result:?}");
            Some(WorkItem::Shutdown)
        }
    }
}

#[allow(clippy::too_many_arguments, reason = "forwards outbound audio packet and updates UDP fallback state")]
fn handle_outbound_audio_msg<H: EventHandler>(
    msg: &UdpMessage,
    udp_sender: &mut Option<UdpSender>,
    udp_liveness: &mut UdpLivenessState,
    outbound_tx: &mpsc::Sender<ControlMessage>,
    outbound_audio_count: &mut u64,
    protobuf_audio: bool,
    transport_stats: &OutboundTransportStats,
    handler: &mut H,
) {
    let hard_err = send_one_audio_packet(
        msg,
        udp_sender,
        udp_liveness.verified,
        outbound_tx,
        outbound_audio_count,
        protobuf_audio,
        transport_stats,
    );
    if udp_liveness.record_send_outcome(hard_err) {
        warn!("UDP sends keep failing, switching audio to the TCP tunnel");
        trigger_udp_fallback(udp_liveness, transport_stats, outbound_tx, protobuf_audio, handler);
    }
}

// -- Helpers --------------------------------------------------------

/// Drains the outbound channel and writes each message to the TCP stream.
async fn tcp_writer_loop(
    mut tcp_writer: crate::transport::tcp::TcpWriter,
    mut outbound_rx: mpsc::Receiver<ControlMessage>,
) {
    while let Some(msg) = outbound_rx.recv().await {
        // On a half-open connection the write blocks once the socket buffer is
        // full.  The queue behind it then fills up and blocks the event loop,
        // including the watchdog that is supposed to notice.
        match tokio::time::timeout(TCP_SEND_TIMEOUT, tcp_writer.send(&msg)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                error!("failed to send TCP message: {e}");
                break;
            }
            Err(_) => {
                error!("TCP send blocked for {TCP_SEND_TIMEOUT:?}, closing the connection");
                break;
            }
        }
    }
}

/// Reads control messages from the TCP stream and feeds them into the
/// work queue.
async fn tcp_reader_loop(
    mut tcp_reader: crate::transport::tcp::TcpReader,
    wq_sender: WorkQueueSender,
) {
    loop {
        match tcp_reader.recv().await {
            Ok(msg) => {
                if wq_sender.send_tcp(msg).await.is_err() {
                    break;
                }
            }
            Err(e) => {
                warn!("TCP read error: {e}");
                break;
            }
        }
    }
}

/// Sends periodic TCP pings with accumulated latency statistics.
async fn ping_loop(
    outbound_tx: mpsc::Sender<ControlMessage>,
    ping_stats: crate::state::SharedPingStats,
    decrypt_stats: crate::transport::ocb2::SharedPacketStats,
    interval_duration: Duration,
) {
    let mut interval = tokio::time::interval(interval_duration);
    loop {
        let _ = interval.tick().await;
        let stats_snapshot = ping_stats
            .lock()
            .ok()
            .map(|s| s.clone())
            .unwrap_or_default();
        let crypto_snapshot = decrypt_stats
            .lock()
            .ok()
            .map(|s| s.clone())
            .unwrap_or_default();
        let ping = mumble_tcp::Ping {
            timestamp: Some(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64,
            ),
            good: Some(crypto_snapshot.good),
            late: Some(crypto_snapshot.late),
            lost: Some(crypto_snapshot.lost),
            resync: Some(crypto_snapshot.resync),
            tcp_packets: Some(stats_snapshot.tcp_packets),
            tcp_ping_avg: Some(stats_snapshot.tcp_ping_avg),
            tcp_ping_var: Some(stats_snapshot.tcp_ping_var),
            udp_packets: Some(stats_snapshot.udp_packets),
            udp_ping_avg: Some(stats_snapshot.udp_ping_avg),
            udp_ping_var: Some(stats_snapshot.udp_ping_var),
        };
        if outbound_tx
            .send(ControlMessage::Ping(ping))
            .await
            .is_err()
        {
            break;
        }
    }
}

/// Forwards externally submitted commands into the priority work queue.
async fn cmd_forwarder_loop(
    mut ext_cmd_rx: mpsc::Receiver<BoxedCommand>,
    wq_sender: WorkQueueSender,
) {
    while let Some(cmd) = ext_cmd_rx.recv().await {
        if wq_sender.send_command(cmd).await.is_err() {
            break;
        }
    }
}

/// Signal from a dispatch handler: keep looping or exit.
#[derive(PartialEq, Eq)]
enum LoopAction {
    Continue,
    Break,
}

/// Mutable context threaded through event-loop dispatch helpers,
/// avoiding long parameter lists on each function call.
struct EventLoopCtx<'a, H> {
    handler: &'a mut H,
    state: &'a mut ServerState,
    outbound_tx: &'a mpsc::Sender<ControlMessage>,
    codec: &'a mut Box<dyn FancyCodec>,
    udp_sender: &'a mut Option<UdpSender>,
    udp_reader_task: &'a mut Option<tokio::task::JoinHandle<()>>,
    /// Sender side of the channel that pushes new server decrypt nonces
    /// into the active UDP reader task (see `udp_reader_loop`).
    udp_resync_tx: &'a mut Option<mpsc::Sender<Vec<u8>>>,
    stored_crypto: &'a mut Option<StoredCrypto>,
    decrypt_stats: crate::transport::ocb2::SharedPacketStats,
    udp_config: &'a UdpConfig,
    tcp_peer_addr: Option<std::net::SocketAddr>,
    wq_sender: &'a WorkQueueSender,
    force_tcp: bool,
    transport_stats: &'a Arc<OutboundTransportStats>,
    udp_liveness: &'a mut UdpLivenessState,
}

impl<H: EventHandler> EventLoopCtx<'_, H> {
    async fn dispatch_item(&mut self, item: WorkItem, loop_iteration: u64) -> LoopAction {
        let before = tokio::time::Instant::now();
        let action = match item {
            WorkItem::ServerMessage(msg) => self.handle_server_message(msg).await,
            WorkItem::UserCommand(cmd) => self.handle_user_command(cmd).await,
            WorkItem::Shutdown => {
                info!("shutdown signal");
                self.handler.on_disconnected();
                LoopAction::Break
            }
        };
        let elapsed = before.elapsed();
        if elapsed.as_millis() > 50 {
            warn!("event loop: processing took {elapsed:?} (iter={loop_iteration})");
        }
        action
    }

    async fn handle_server_message(&mut self, server_msg: ServerMessage) -> LoopAction {
        // Decode: unwrap Fancy messages from PluginData on legacy servers.
        let server_msg = match server_msg {
            ServerMessage::Control(ctrl) => ServerMessage::Control(self.codec.decode(ctrl)),
            udp @ ServerMessage::Udp(_) => udp,
        };

        match &server_msg {
            ServerMessage::Control(ctrl) => {
                if !matches!(
                    ctrl,
                    ControlMessage::UdpTunnel(_)
                        | ControlMessage::Ping(_)
                        | ControlMessage::PermissionQuery(_)
                ) {
                    trace!(type_id = ctrl.type_id(), "inbound control message");
                }
                if let ControlMessage::UdpTunnel(ref data) = ctrl {
                    trace!("handle_server_message: UdpTunnel ({} bytes)", data.len());
                    match crate::transport::audio_codec::decode_tunnel_audio(data) {
                        Ok(audio) => self.handler.on_udp_message(&UdpMessage::Audio(audio)),
                        Err(e) => {
                            warn!(
                                "UdpTunnel audio decode failed ({} bytes): {e}",
                                data.len()
                            );
                        }
                    }
                } else {
                    if let ControlMessage::CryptSetup(cs) = ctrl {
                        handle_crypt_setup(
                            cs,
                            self.udp_config,
                            self.tcp_peer_addr,
                            self.force_tcp,
                            self.wq_sender,
                            self.outbound_tx,
                            self.stored_crypto,
                            self.udp_sender,
                            self.udp_reader_task,
                            self.udp_resync_tx,
                            &self.decrypt_stats,
                            self.handler,
                            self.state.connection.supports_protobuf_audio(),
                            self.transport_stats,
                            self.udp_liveness,
                        )
                        .await;
                    }

                    handle_control_message(ctrl, self.state, self.handler, self.transport_stats);

                    // Upgrade the codec when the server announces its Fancy version.
                    if matches!(ctrl, ControlMessage::Version(_)) {
                        *self.codec = fancy_codec::select_codec(
                            self.state.connection.server_fancy_version,
                        );
                    }

                    if matches!(ctrl, ControlMessage::Reject(_)) {
                        info!("server rejected connection, exiting event loop");
                        self.handler.on_disconnected();
                        return LoopAction::Break;
                    }
                }
            }
            ServerMessage::Udp(udp_msg) => {
                trace!("handle_server_message: UDP message");
                if let UdpMessage::Ping(p) = udp_msg {
                    let now = tokio::time::Instant::now();
                    let usable = !self.force_tcp && self.udp_sender.is_some();
                    if usable && self.udp_liveness.on_udp_pong(self.transport_stats, now) {
                        info!("UDP path confirmed by ping echo");
                        self.handler.on_audio_transport_changed(true);
                    }
                    let _ = self
                        .transport_stats
                        .udp_pongs_received
                        .fetch_add(1, Ordering::Relaxed);
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64;
                    let rtt_ms = now_ms.saturating_sub(p.timestamp) as f32;
                    self.state.record_udp_ping(rtt_ms);
                }
                self.handler.on_udp_message(udp_msg);
                trace!("handle_server_message: on_udp_message returned");
            }
        }
        LoopAction::Continue
    }

    async fn handle_user_command(&mut self, cmd: BoxedCommand) -> LoopAction {
        let output = cmd.execute(self.state);

        for msg in output.tcp_messages {
            let type_id = msg.type_id();
            let Some(msg) = self.codec.encode(msg, self.state) else {
                warn!(type_id, "codec dropped outbound message");
                continue;
            };
            if self.outbound_tx.send(msg).await.is_err() {
                error!("outbound channel closed");
                break;
            }
        }

        self.send_udp_output(&output.udp_messages).await;

        if output.disconnect {
            info!("disconnect requested");
            self.handler.on_disconnected();
            return LoopAction::Break;
        }
        LoopAction::Continue
    }

    /// Send outbound UDP audio, preferring verified UDP with TCP tunnel fallback.
    async fn send_udp_output(&mut self, messages: &[UdpMessage]) {
        let protobuf_audio = self.state.connection.supports_protobuf_audio();
        for udp_msg in messages {
            let UdpMessage::Audio(audio) = udp_msg else {
                continue;
            };

            let use_tunnel = match (self.udp_liveness.verified, &mut self.udp_sender) {
                (true, Some(sender)) => {
                    let payload =
                        crate::transport::udp::encode_udp_message_for(udp_msg, protobuf_audio);
                    if let Err(e) = sender.send_raw(&payload).await {
                        warn!("UDP send failed, falling back to TCP tunnel: {e}");
                        true
                    } else {
                        false
                    }
                }
                _ => true,
            };

            if use_tunnel {
                let tunnel_data =
                    crate::transport::audio_codec::encode_tunnel_audio(audio, protobuf_audio);
                let tunnel = ControlMessage::UdpTunnel(tunnel_data);
                if self.outbound_tx.send(tunnel).await.is_err() {
                    error!("outbound channel closed");
                    break;
                }
            }
        }
    }
}

fn handle_control_message<H: EventHandler>(
    msg: &ControlMessage,
    state: &mut ServerState,
    handler: &mut H,
    transport_stats: &OutboundTransportStats,
) {
    // Update internal state
    match msg {
        ControlMessage::Version(v) => {
            state.apply_version(v);
            if let Some(fv) = v.fancy_version {
                let version_str = fancy_utils::version::fancy_version_string(fv);
                info!(fancy_version = %version_str, "server supports Fancy Mumble extensions");
            }
        }
        ControlMessage::Ping(p) => {
            if let Some(ts) = p.timestamp {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64;
                let rtt_ms = now.saturating_sub(ts) as f32;
                state.record_tcp_ping(rtt_ms);
            }
            // Store the server's packet counters from the Ping reply.
            let to_client = crate::transport::ocb2::PacketStats {
                good: p.good.unwrap_or(0),
                late: p.late.unwrap_or(0),
                lost: p.lost.unwrap_or(0),
                resync: p.resync.unwrap_or(0),
            };
            if let Ok(mut stats) = state.server_packet_stats.lock() {
                stats.clone_from(&to_client);
            }
            let from_client = state
                .decrypt_stats
                .lock()
                .ok()
                .map(|s| s.clone())
                .unwrap_or_default();
            transport_stats
                .server_udp_good
                .store(to_client.good, Ordering::Relaxed);
            transport_stats
                .server_udp_late
                .store(to_client.late, Ordering::Relaxed);
            transport_stats
                .server_udp_lost
                .store(to_client.lost, Ordering::Relaxed);
            transport_stats
                .server_udp_resync
                .store(to_client.resync, Ordering::Relaxed);
            transport_stats
                .client_udp_good
                .store(from_client.good, Ordering::Relaxed);
            let _ = transport_stats
                .server_ping_replies
                .fetch_add(1, Ordering::Relaxed);
            handler.on_ping_stats(from_client, to_client);
        }
        ControlMessage::ServerSync(sync) => {
            state.apply_server_sync(sync);
            info!(
                session = state.own_session(),
                "server sync complete"
            );
            handler.on_connected();
        }
        ControlMessage::UserState(us) => state.apply_user_state(us),
        ControlMessage::UserRemove(ur) => state.remove_user(ur.session),
        ControlMessage::ChannelState(cs) => state.apply_channel_state(cs),
        ControlMessage::ChannelRemove(cr) => state.remove_channel(cr.channel_id),
        ControlMessage::Reject(r) => {
            warn!(reason = ?r.reason, reject_type = ?r.r#type, "connection rejected");
        }
        ControlMessage::PermissionDenied(pd) => {
            warn!(reason = ?pd.reason, r#type = ?pd.r#type, "permission denied");
        }
        ControlMessage::PermissionQuery(pq) => {
            state.apply_permission_query(pq);
        }
        _ => {}
    }

    // Notify the event handler
    handler.on_control_message(msg);
}

// -- UDP sender handle -----------------------------------------------

/// Lightweight handle for sending encrypted UDP packets.
struct UdpSender {
    socket: Arc<UdpSocket>,
    crypt: Ocb2CryptState,
}

impl UdpSender {
    /// Encrypt and send a pre-encoded UDP payload, rolling back `encrypt_iv`
    /// on send failure so unsent packets never advance the nonce.
    async fn send_raw(&mut self, payload: &[u8]) -> Result<()> {
        let saved_iv = *self.crypt.encrypt_iv();
        let encrypted = self.crypt.encrypt(payload)?;
        if let Err(e) = self.socket.send(&encrypted).await {
            self.crypt.restore_encrypt_iv(saved_iv);
            return Err(Error::Io(e));
        }
        Ok(())
    }

    /// Non-blocking encrypt + send. Returns `Ok(true)` when the packet
    /// was sent, `Ok(false)` when the OS buffer was full (packet dropped),
    /// or `Err` for other failures. Rolls back `encrypt_iv` when not sent.
    fn try_send_raw(&mut self, payload: &[u8]) -> Result<bool> {
        let saved_iv = *self.crypt.encrypt_iv();
        let encrypted = self.crypt.encrypt(payload)?;
        match self.socket.try_send(&encrypted) {
            Ok(_) => Ok(true),
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                self.crypt.restore_encrypt_iv(saved_iv);
                Ok(false)
            }
            Err(e) => {
                self.crypt.restore_encrypt_iv(saved_iv);
                Err(Error::Io(e))
            }
        }
    }
}

const TCP_RECV_TIMEOUT: Duration = Duration::from_secs(30);
const TCP_SEND_TIMEOUT: Duration = Duration::from_secs(10);
/// How often the UDP path is probed with a ping.
const UDP_PING_INTERVAL: Duration = Duration::from_secs(2);
/// Unanswered pings before audio moves to the TCP tunnel.
const MAX_MISSED_UDP_PINGS: u32 = 3;
const MAX_CONSECUTIVE_SEND_ERRORS: u32 = 3;
const RESYNC_EVERY_MISSED_PINGS: u32 = 30;
/// Answered pings in a row before audio moves back to UDP after a fallback.
const RECOVERY_PONGS: u32 = 3;
const MAX_RECOVERY_PONGS: u32 = 24;
/// A fallback this soon after a recovery means the path is flapping.
const FLAPPING_WINDOW: Duration = Duration::from_secs(60);

/// Decides whether outbound audio may use UDP.
///
/// Only ping echoes count as proof: they need both directions.  Voice from
/// others only shows that the downlink works, and trusting it would hide
/// exactly the case where we hear them but they do not hear us.
#[derive(Debug, Default)]
struct UdpLivenessState {
    /// Audio is sent over UDP.
    verified: bool,
    missed_udp_pings: u32,
    /// Echoes still required before `verified` is set.
    pongs_needed: u32,
    pongs_in_a_row: u32,
    consecutive_send_errors: u32,
    in_fallback: bool,
    recovered_at: Option<tokio::time::Instant>,
}

impl UdpLivenessState {
    /// Start confirming the path from scratch; one echo is enough.
    fn on_udp_started(&mut self) {
        *self = Self { pongs_needed: 1, in_fallback: self.in_fallback, ..Self::default() };
    }

    fn on_ping_sent(&mut self) {
        self.missed_udp_pings = self.missed_udp_pings.saturating_add(1);
        if self.missed_udp_pings > 1 {
            self.pongs_in_a_row = 0;
        }
    }

    /// Record a ping echo.  Returns `true` when audio may now use UDP.
    fn on_udp_pong(&mut self, stats: &OutboundTransportStats, now: tokio::time::Instant) -> bool {
        self.missed_udp_pings = 0;
        self.consecutive_send_errors = 0;
        self.pongs_in_a_row = self.pongs_in_a_row.saturating_add(1);
        if self.verified || self.pongs_in_a_row < self.pongs_needed {
            return false;
        }
        self.verified = true;
        stats.udp_active.store(true, Ordering::Relaxed);
        stats.udp_fallback_active.store(false, Ordering::Relaxed);
        if self.in_fallback {
            self.in_fallback = false;
            self.recovered_at = Some(now);
            let _ = stats.udp_recoveries.fetch_add(1, Ordering::Relaxed);
        }
        true
    }

    fn record_send_outcome(&mut self, hard_error: Option<bool>) -> bool {
        match hard_error {
            Some(true) => {
                self.consecutive_send_errors += 1;
                self.consecutive_send_errors >= MAX_CONSECUTIVE_SEND_ERRORS
            }
            Some(false) => {
                self.consecutive_send_errors = 0;
                false
            }
            None => false,
        }
    }

    /// Move audio to the TCP tunnel.  Returns `false` when it already was there.
    fn enter_fallback(&mut self, stats: &OutboundTransportStats, now: tokio::time::Instant) -> bool {
        if self.in_fallback {
            return false;
        }
        let flapping = self.recovered_at.is_some_and(|t| now.duration_since(t) < FLAPPING_WINDOW);
        self.pongs_needed = if flapping {
            (self.pongs_needed * 2).clamp(RECOVERY_PONGS, MAX_RECOVERY_PONGS)
        } else {
            RECOVERY_PONGS
        };
        self.verified = false;
        self.in_fallback = true;
        self.pongs_in_a_row = 0;
        self.consecutive_send_errors = 0;
        stats.udp_active.store(false, Ordering::Relaxed);
        stats.udp_fallback_active.store(true, Ordering::Relaxed);
        let _ = stats.udp_fallbacks.fetch_add(1, Ordering::Relaxed);
        true
    }

    fn on_force_tcp(&mut self, stats: &OutboundTransportStats) {
        *self = Self::default();
        stats.udp_active.store(false, Ordering::Relaxed);
        stats.udp_fallback_active.store(false, Ordering::Relaxed);
    }
}

/// Ask the server to send us voice through the TCP tunnel.
///
/// The server keeps sending voice to our UDP address until it receives any
/// `UDPTunnel` message.  Talking over the tunnel does that as a side effect,
/// but someone who only listens would hear nothing after a fallback.
fn request_tunnelled_voice(outbound_tx: &mpsc::Sender<ControlMessage>, protobuf_audio: bool) {
    let ping = crate::transport::udp::encode_udp_message_for(&udp_ping_message(), protobuf_audio);
    if outbound_tx.try_send(ControlMessage::UdpTunnel(ping)).is_err() {
        debug!("could not request tunnelled voice; repeated on the next liveness tick");
    }
}

/// Send a single outbound audio packet via verified UDP or TCP tunnel fallback.
/// Returns `Some(true)` on a hard UDP OS send error, `Some(false)` on a
/// successful UDP send, or `None` when routed via TCP or `WouldBlock`.
fn send_one_audio_packet(
    msg: &UdpMessage,
    udp_sender: &mut Option<UdpSender>,
    udp_verified: bool,
    outbound_tx: &mpsc::Sender<ControlMessage>,
    counter: &mut u64,
    protobuf_audio: bool,
    transport_stats: &OutboundTransportStats,
) -> Option<bool> {
    let UdpMessage::Audio(audio) = msg else {
        return None;
    };
    *counter += 1;
    if *counter == 1 || counter.is_multiple_of(500) {
        debug!(
            "event loop: outbound audio #{} (udp={}, verified={})",
            counter,
            udp_sender.is_some(),
            udp_verified,
        );
    }

    let mut hard_err = None;
    let sent_udp = if udp_verified {
        if let Some(sender) = udp_sender.as_mut() {
            let payload = crate::transport::udp::encode_udp_message_for(msg, protobuf_audio);
            match sender.try_send_raw(&payload) {
                Ok(true) => {
                    let _ = transport_stats
                        .udp_audio_sent
                        .fetch_add(1, Ordering::Relaxed);
                    hard_err = Some(false);
                    true
                }
                Ok(false) => {
                    let _ = transport_stats
                        .udp_send_fallbacks
                        .fetch_add(1, Ordering::Relaxed);
                    trace!("UDP send would block, falling back to TCP tunnel");
                    false
                }
                Err(e) => {
                    let _ = transport_stats
                        .udp_send_fallbacks
                        .fetch_add(1, Ordering::Relaxed);
                    warn!("UDP audio send failed: {e}");
                    hard_err = Some(true);
                    false
                }
            }
        } else {
            false
        }
    } else {
        false
    };

    if !sent_udp {
        let tunnel_data =
            crate::transport::audio_codec::encode_tunnel_audio(audio, protobuf_audio);
        let tunnel = ControlMessage::UdpTunnel(tunnel_data);
        if outbound_tx.try_send(tunnel).is_ok() {
            let _ = transport_stats
                .tcp_audio_sent
                .fetch_add(1, Ordering::Relaxed);
        } else {
            let _ = transport_stats
                .tcp_tunnel_dropped
                .fetch_add(1, Ordering::Relaxed);
            warn!("TCP tunnel channel full, dropping audio packet");
        }
    }
    hard_err
}

/// Key material from the last full `CryptSetup`, used to open the UDP path
/// when that was not possible at login (`force_tcp`, or no network route).
struct StoredCrypto {
    key: Vec<u8>,
    client_nonce: Vec<u8>,
    server_nonce: Vec<u8>,
}

/// Route audio through the TCP tunnel while the UDP path is not usable.
///
/// The socket and its reader stay open for the whole session: the server
/// learns our UDP address once and ignores packets from any other port, so
/// UDP could never recover on a new socket.
fn trigger_udp_fallback<H: EventHandler>(
    udp_liveness: &mut UdpLivenessState,
    transport_stats: &OutboundTransportStats,
    outbound_tx: &mpsc::Sender<ControlMessage>,
    protobuf_audio: bool,
    handler: &mut H,
) {
    if udp_liveness.enter_fallback(transport_stats, tokio::time::Instant::now()) {
        request_tunnelled_voice(outbound_tx, protobuf_audio);
        handler.on_audio_transport_changed(false);
    }
}

/// Handle a `CryptSetup` message: extract keys and start the UDP transport.
#[allow(clippy::too_many_arguments, reason = "mirrors handle_control_message pattern; grouping would add indirection")]
async fn handle_crypt_setup<H: EventHandler>(
    cs: &mumble_tcp::CryptSetup,
    udp_config: &UdpConfig,
    tcp_peer_addr: Option<std::net::SocketAddr>,
    force_tcp: bool,
    wq_sender: &WorkQueueSender,
    outbound_tx: &mpsc::Sender<ControlMessage>,
    stored_crypto: &mut Option<StoredCrypto>,
    udp_sender: &mut Option<UdpSender>,
    udp_reader_task: &mut Option<tokio::task::JoinHandle<()>>,
    udp_resync_tx: &mut Option<mpsc::Sender<Vec<u8>>>,
    decrypt_stats: &crate::transport::ocb2::SharedPacketStats,
    handler: &mut H,
    protobuf_audio: bool,
    transport_stats: &Arc<OutboundTransportStats>,
    udp_liveness: &mut UdpLivenessState,
) {
    let (Some(key), Some(client_nonce), Some(server_nonce)) =
        (&cs.key, &cs.client_nonce, &cs.server_nonce)
    else {
        if let Some(sn) = &cs.server_nonce {
            if let Some(tx) = udp_resync_tx.as_ref() {
                if tx.try_send(sn.clone()).is_err() {
                    warn!("CryptSetup nonce resync received but reader channel full or closed");
                } else {
                    info!("CryptSetup nonce resync forwarded to UDP reader");
                }
            } else {
                debug!("CryptSetup nonce resync received but UDP reader is not running");
            }
        } else if cs.key.is_none() && cs.client_nonce.is_none() && cs.server_nonce.is_none() {
            handle_empty_crypt_setup_resync(
                udp_sender.as_ref(),
                outbound_tx,
                transport_stats,
            )
            .await;
        }
        return;
    };

    *stored_crypto = Some(StoredCrypto {
        key: key.clone(),
        client_nonce: client_nonce.clone(),
        server_nonce: server_nonce.clone(),
    });

    if force_tcp {
        info!("UDP disabled (force_tcp=true), using TCP tunnel for audio");
        udp_liveness.on_force_tcp(transport_stats);
        handler.on_audio_transport_changed(false);
        return;
    }

    start_udp(
        key,
        client_nonce,
        server_nonce,
        udp_config,
        tcp_peer_addr,
        wq_sender,
        outbound_tx,
        udp_sender,
        udp_reader_task,
        udp_resync_tx,
        decrypt_stats,
        protobuf_audio,
        transport_stats,
        udp_liveness,
    )
    .await;
}

/// Reply to a server's empty `CryptSetup {}` resync request with our current
/// outbound encrypt IV (`client_nonce`) so the server can resynchronise its
/// OCB2 decrypt state instead of dropping all our UDP packets.
async fn handle_empty_crypt_setup_resync(
    udp_sender: Option<&UdpSender>,
    outbound_tx: &mpsc::Sender<ControlMessage>,
    transport_stats: &OutboundTransportStats,
) {
    let _ = transport_stats
        .server_resync_requests
        .fetch_add(1, Ordering::Relaxed);
    let Some(sender) = udp_sender else {
        debug!("CryptSetup resync requested by server while UDP sender is inactive");
        return;
    };
    let reply = ControlMessage::CryptSetup(mumble_tcp::CryptSetup {
        key: None,
        client_nonce: Some(sender.crypt.encrypt_iv().to_vec()),
        server_nonce: None,
    });
    if outbound_tx.send(reply).await.is_ok() {
        let _ = transport_stats
            .client_nonce_resyncs_sent
            .fetch_add(1, Ordering::Relaxed);
        info!("CryptSetup resync requested by server; sent current client_nonce");
    } else {
        warn!("CryptSetup resync reply failed: outbound channel closed");
    }
}

/// Handle a runtime `force_tcp` toggle from the UI.
#[allow(clippy::too_many_arguments, reason = "mirrors handle_crypt_setup pattern")]
async fn handle_force_tcp_change<H: EventHandler>(
    force_tcp: bool,
    stored_crypto: &mut Option<StoredCrypto>,
    udp_config: &UdpConfig,
    tcp_peer_addr: Option<std::net::SocketAddr>,
    wq_sender: &WorkQueueSender,
    udp_sender: &mut Option<UdpSender>,
    udp_reader_task: &mut Option<tokio::task::JoinHandle<()>>,
    udp_resync_tx: &mut Option<mpsc::Sender<Vec<u8>>>,
    outbound_tx: &mpsc::Sender<ControlMessage>,
    decrypt_stats: &crate::transport::ocb2::SharedPacketStats,
    handler: &mut H,
    protobuf_audio: bool,
    transport_stats: &Arc<OutboundTransportStats>,
    udp_liveness: &mut UdpLivenessState,
) {
    if force_tcp {
        udp_liveness.on_force_tcp(transport_stats);
        if udp_sender.is_some() {
            request_tunnelled_voice(outbound_tx, protobuf_audio);
        }
        info!("force_tcp enabled at runtime, switched to TCP tunnel");
        handler.on_audio_transport_changed(false);
    } else if udp_sender.is_some() {
        info!("force_tcp disabled, confirming the UDP path");
        udp_liveness.on_udp_started();
        send_udp_ping(udp_sender, udp_liveness, protobuf_audio).await;
    } else if let Some(crypto) = stored_crypto.as_ref() {
        start_udp(
            &crypto.key,
            &crypto.client_nonce,
            &crypto.server_nonce,
            udp_config,
            tcp_peer_addr,
            wq_sender,
            outbound_tx,
            udp_sender,
            udp_reader_task,
            udp_resync_tx,
            decrypt_stats,
            protobuf_audio,
            transport_stats,
            udp_liveness,
        )
        .await;
    } else {
        debug!("force_tcp disabled but no CryptSetup received yet; UDP will start when server sends keys");
    }
}

#[allow(clippy::too_many_arguments, reason = "periodic UDP liveness check requires transport handles")]
async fn check_udp_liveness<H: EventHandler>(
    force_tcp: bool,
    stored_crypto: &mut Option<StoredCrypto>,
    udp_config: &UdpConfig,
    tcp_peer_addr: Option<std::net::SocketAddr>,
    wq_sender: &WorkQueueSender,
    outbound_tx: &mpsc::Sender<ControlMessage>,
    udp_sender: &mut Option<UdpSender>,
    udp_reader_task: &mut Option<tokio::task::JoinHandle<()>>,
    udp_resync_tx: &mut Option<mpsc::Sender<Vec<u8>>>,
    decrypt_stats: &crate::transport::ocb2::SharedPacketStats,
    handler: &mut H,
    protobuf_audio: bool,
    transport_stats: &Arc<OutboundTransportStats>,
    udp_liveness: &mut UdpLivenessState,
) {
    if udp_sender.is_none() {
        // The socket could not be opened yet (for example no route to the server).
        if let (false, Some(crypto)) = (force_tcp, stored_crypto.as_ref()) {
            start_udp(
                &crypto.key,
                &crypto.client_nonce,
                &crypto.server_nonce,
                udp_config,
                tcp_peer_addr,
                wq_sender,
                outbound_tx,
                udp_sender,
                udp_reader_task,
                udp_resync_tx,
                decrypt_stats,
                protobuf_audio,
                transport_stats,
                udp_liveness,
            )
            .await;
            if udp_sender.is_none() {
                trigger_udp_fallback(udp_liveness, transport_stats, outbound_tx, protobuf_audio, handler);
            }
        }
        return;
    }

    if !force_tcp && udp_liveness.missed_udp_pings >= MAX_MISSED_UDP_PINGS && !udp_liveness.in_fallback {
        warn!("UDP pings unanswered, switching audio to the TCP tunnel");
        trigger_udp_fallback(udp_liveness, transport_stats, outbound_tx, protobuf_audio, handler);
    } else if force_tcp || udp_liveness.in_fallback {
        // Repeated because a UDP audio packet that was still in flight, or a
        // full queue, would leave the server sending voice over UDP.
        request_tunnelled_voice(outbound_tx, protobuf_audio);
    }

    // A nonce mismatch looks like a dead path.  Ask for the server's nonce
    // once per outage and then about once a minute.  The server asks for ours
    // by itself when it cannot decrypt our packets.
    if !force_tcp && udp_liveness.missed_udp_pings % RESYNC_EVERY_MISSED_PINGS == 2 {
        let _ = outbound_tx.try_send(ControlMessage::CryptSetup(mumble_tcp::CryptSetup::default()));
    }
    // Pings continue on TCP too: they keep the NAT mapping, and with it the
    // address the server knows, alive.
    send_udp_ping(udp_sender, udp_liveness, protobuf_audio).await;
}

async fn send_udp_ping(
    udp_sender: &mut Option<UdpSender>,
    udp_liveness: &mut UdpLivenessState,
    protobuf_audio: bool,
) {
    let Some(sender) = udp_sender.as_mut() else {
        return;
    };
    let payload = crate::transport::udp::encode_udp_message_for(&udp_ping_message(), protobuf_audio);
    if let Err(e) = sender.send_raw(&payload).await {
        debug!("UDP keepalive ping failed: {e}");
    }
    udp_liveness.on_ping_sent();
}

/// Initialize the encrypted UDP transport and spawn the reader task.
#[allow(clippy::too_many_arguments, reason = "groups all transport handles needed to set up UDP")]
async fn start_udp(
    key: &[u8],
    client_nonce: &[u8],
    server_nonce: &[u8],
    udp_config: &UdpConfig,
    tcp_peer_addr: Option<std::net::SocketAddr>,
    wq_sender: &WorkQueueSender,
    outbound_tx: &mpsc::Sender<ControlMessage>,
    udp_sender: &mut Option<UdpSender>,
    udp_reader_task: &mut Option<tokio::task::JoinHandle<()>>,
    udp_resync_tx: &mut Option<mpsc::Sender<Vec<u8>>>,
    decrypt_stats: &crate::transport::ocb2::SharedPacketStats,
    protobuf_audio: bool,
    transport_stats: &Arc<OutboundTransportStats>,
    udp_liveness: &mut UdpLivenessState,
) {
    // Initialize encrypt CryptState (for outbound audio)
    let mut encrypt_crypt = Ocb2CryptState::new();
    if let Err(e) = encrypt_crypt.set_key(key, client_nonce, server_nonce) {
        warn!("failed to initialize UDP encrypt crypto: {e}");
        return;
    }

    // Initialize decrypt CryptState (for inbound audio)
    let mut decrypt_crypt = Ocb2CryptState::new();
    if let Err(e) = decrypt_crypt.set_key(key, client_nonce, server_nonce) {
        warn!("failed to initialize UDP decrypt crypto: {e}");
        return;
    }

    // Connect UDP socket using the same remote IP as TCP when available
    // to prevent dual-stack / DNS round-robin mismatches.
    let connect_result = if let Some(addr) = tcp_peer_addr {
        let udp_addr = std::net::SocketAddr::new(addr.ip(), udp_config.server_port);
        UdpTransport::connect_addr(udp_addr, crate::transport::udp::PlaintextCryptState).await
    } else {
        UdpTransport::connect(udp_config, crate::transport::udp::PlaintextCryptState).await
    };
    let transport = match connect_result {
        Ok(t) => t,
        Err(e) => {
            warn!("failed to connect UDP socket: {e}");
            return;
        }
    };

    let socket = transport.socket_arc();

    // Abort any previous reader task
    if let Some(task) = udp_reader_task.take() {
        task.abort();
    }

    // Channel used by the control loop to push new server decrypt nonces
    // (from a partial CryptSetup resync) into the running reader.
    let (server_nonce_tx, server_nonce_rx) = mpsc::channel::<Vec<u8>>(4);
    *udp_resync_tx = Some(server_nonce_tx);

    // Spawn UDP reader task
    let reader_socket = socket.clone();
    let reader_wq = wq_sender.clone();
    let reader_stats = decrypt_stats.clone();
    let reader_outbound = outbound_tx.clone();
    let reader_transport_stats = Arc::clone(transport_stats);
    *udp_reader_task = Some(tokio::spawn(async move {
        udp_reader_loop(
            reader_socket,
            decrypt_crypt,
            reader_stats,
            reader_wq,
            server_nonce_rx,
            reader_outbound,
            reader_transport_stats,
        )
        .await;
    }));

    // Store sender handle
    *udp_sender = Some(UdpSender {
        socket,
        crypt: encrypt_crypt,
    });
    udp_liveness.on_udp_started();

    // Send an initial encrypted UDP ping so the server discovers our
    // public UDP endpoint (NAT traversal).
    if let Some(sender) = udp_sender.as_mut() {
        let payload = crate::transport::udp::encode_udp_message_for(
            &udp_ping_message(),
            protobuf_audio,
        );
        if let Err(e) = sender.send_raw(&payload).await {
            warn!("failed to send initial UDP ping: {e}");
        } else {
            debug!("sent initial UDP ping for NAT traversal");
        }
        udp_liveness.on_ping_sent();
    }

    info!("UDP socket opened; awaiting UDP ping echo to confirm path");
}

/// Build a timestamped UDP ping message.
fn udp_ping_message() -> UdpMessage {
    use crate::proto::mumble_udp;
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    UdpMessage::Ping(mumble_udp::Ping {
        timestamp,
        ..Default::default()
    })
}

async fn await_optional_task(
    task: &mut Option<tokio::task::JoinHandle<()>>,
) -> std::result::Result<(), tokio::task::JoinError> {
    match task.as_mut() {
        Some(t) => t.await,
        None => std::future::pending().await,
    }
}

fn maybe_request_rx_resync(
    consecutive_failures: &mut u32,
    last_resync_request: &mut tokio::time::Instant,
    outbound_tx: &mpsc::Sender<ControlMessage>,
    transport_stats: &OutboundTransportStats,
) -> bool {
    const RESYNC_FAILURE_THRESHOLD: u32 = 5;
    const RESYNC_REQUEST_COOLDOWN: Duration = Duration::from_secs(3);

    if *consecutive_failures < RESYNC_FAILURE_THRESHOLD
        || last_resync_request.elapsed() < RESYNC_REQUEST_COOLDOWN
    {
        return true;
    }
    let resync_msg = ControlMessage::CryptSetup(mumble_tcp::CryptSetup::default());
    match outbound_tx.try_send(resync_msg) {
        Ok(()) => {
            let _ = transport_stats
                .rx_resyncs_requested
                .fetch_add(1, Ordering::Relaxed);
            info!(
                "UDP: requested CryptSetup resync ({consecutive_failures} consecutive decrypt failures)"
            );
            *last_resync_request = tokio::time::Instant::now();
            *consecutive_failures = 0;
            true
        }
        Err(mpsc::error::TrySendError::Full(_)) => {
            warn!("UDP: cannot send resync request, outbound channel full");
            true
        }
        Err(mpsc::error::TrySendError::Closed(_)) => {
            debug!("UDP reader: outbound channel closed, exiting");
            false
        }
    }
}

/// Background task: reads encrypted UDP datagrams, decrypts, decodes, and
/// feeds them into the work queue.
///
/// Also recovers from OCB2 nonce desync in two ways:
///   1. A `server_nonce_rx` channel delivers fresh decrypt nonces pushed
///      by the control loop when the server sends a partial `CryptSetup`
///      resync.  These are applied via `set_decrypt_iv`.
///   2. When more than [`RESYNC_FAILURE_THRESHOLD`] consecutive packets
///      fail to decrypt, the reader sends an empty `CryptSetup` to the
///      server (rate-limited to one per [`RESYNC_REQUEST_COOLDOWN`]).
///      The server replies with a partial `CryptSetup` carrying its
///      current encrypt IV, which path #1 then applies.
async fn udp_reader_loop(
    socket: Arc<UdpSocket>,
    mut crypt: Ocb2CryptState,
    shared_stats: crate::transport::ocb2::SharedPacketStats,
    wq_sender: WorkQueueSender,
    mut server_nonce_rx: mpsc::Receiver<Vec<u8>>,
    outbound_tx: mpsc::Sender<ControlMessage>,
    transport_stats: Arc<OutboundTransportStats>,
) {
    // The server's limit of 1024 bytes does not include the 4-byte crypt header.
    let mut buf = vec![0u8; 2048];
    let mut consecutive_failures: u32 = 0;
    let mut last_resync_request = tokio::time::Instant::now()
        .checked_sub(Duration::from_secs(3))
        .unwrap_or_else(tokio::time::Instant::now);
    loop {
        let n = tokio::select! {
            biased;
            maybe_nonce = server_nonce_rx.recv() => {
                match maybe_nonce {
                    Some(nonce) => {
                        crypt.set_decrypt_iv(&nonce);
                        consecutive_failures = 0;
                        let _ = transport_stats
                            .rx_resyncs_applied
                            .fetch_add(1, Ordering::Relaxed);
                        if let Ok(mut stats) = shared_stats.lock() {
                            stats.clone_from(&crypt.stats);
                        }
                        info!("UDP: applied server-supplied decrypt nonce resync");
                        continue;
                    }
                    None => {
                        debug!("UDP reader: resync channel closed");
                        break;
                    }
                }
            }
            recv = socket.recv(&mut buf) => {
                match recv {
                    Ok(n) => n,
                    Err(e) => {
                        // UDP has no connection to lose: these are ICMP replies
                        // or a network that is down right now.  Pause so that a
                        // persistent error does not spin.
                        debug!("UDP read error: {e}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                }
            }
        };

        let decrypted = match crypt.decrypt(&buf[..n]) {
            Ok(data) => {
                consecutive_failures = 0;
                data
            }
            Err(e) => {
                consecutive_failures = consecutive_failures.saturating_add(1);
                let _ = transport_stats
                    .rx_decrypt_errors
                    .fetch_add(1, Ordering::Relaxed);
                warn!("UDP decrypt failed, skipping: {e}");
                if !maybe_request_rx_resync(
                    &mut consecutive_failures,
                    &mut last_resync_request,
                    &outbound_tx,
                    &transport_stats,
                ) {
                    break;
                }
                continue;
            }
        };

        if let Ok(mut stats) = shared_stats.lock() {
            stats.clone_from(&crypt.stats);
        }
        match crate::transport::udp::decode_udp_message(&decrypted) {
            Ok(msg) => {
                if wq_sender.send_udp(msg).await.is_err() {
                    break;
                }
            }
            Err(e) => warn!("UDP decode failed, skipping: {e}"),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "unwrap/expect is acceptable in test code")]
mod tests {
    use super::*;

    #[test]
    fn mumble_version_v1_encoding() {
        let v = MumbleVersion::new(1, 6, 0);
        // (1 << 16) | (6 << 8) | 0 = 0x0001_0600
        assert_eq!(v.encode_v1(), 0x0001_0600);
    }

    #[test]
    fn mumble_version_v2_encoding() {
        let v = MumbleVersion::new(1, 6, 0);
        assert_eq!(v.encode_v2(), (1u64 << 48) | (6u64 << 32));
    }

    #[test]
    fn mumble_version_display() {
        assert_eq!(MumbleVersion::new(1, 6, 0).to_string(), "1.6.0");
        assert_eq!(MumbleVersion::new(1, 5, 1).to_string(), "1.5.1");
    }

    #[test]
    fn mumble_version_default_is_1_6_0() {
        let v = MumbleVersion::default();
        assert_eq!(v, MumbleVersion::new(1, 6, 0));
    }

    #[test]
    fn mumble_version_v1_v2_consistency() {
        // v1 and v2 should encode the same version, just different bit layout
        let v = MumbleVersion::new(1, 5, 0);
        assert_eq!(v.encode_v1(), (1 << 16) | (5 << 8));
        assert_eq!(v.encode_v2(), 0x0001_0005_0000_0000);
    }

    #[tokio::test]
    async fn empty_crypt_setup_replies_with_client_nonce_when_udp_active() {
        let key = [0x11_u8; 16];
        let client_nonce = [0x22_u8; 16];
        let server_nonce = [0x33_u8; 16];

        let mut client_crypt = Ocb2CryptState::new();
        client_crypt.set_key(&key, &client_nonce, &server_nonce).unwrap();

        let mut server_crypt = Ocb2CryptState::new();
        server_crypt.set_key(&key, &server_nonce, &client_nonce).unwrap();

        // Advance client encrypt IV by 200 packets (>128 window) without server receiving them.
        for _ in 0..200 {
            let _ = client_crypt.encrypt(b"audio").unwrap();
        }
        let next_pkt = client_crypt.encrypt(b"lost-before-resync").unwrap();
        assert!(server_crypt.decrypt(&next_pkt).is_err());
        let expected_iv = *client_crypt.encrypt_iv();

        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let udp_sender = UdpSender {
            socket,
            crypt: client_crypt,
        };
        let (outbound_tx, mut outbound_rx) = mpsc::channel::<ControlMessage>(4);
        let stats = OutboundTransportStats::default();

        handle_empty_crypt_setup_resync(Some(&udp_sender), &outbound_tx, &stats).await;

        assert_eq!(stats.server_resync_requests.load(Ordering::Relaxed), 1);
        assert_eq!(stats.client_nonce_resyncs_sent.load(Ordering::Relaxed), 1);

        let reply = outbound_rx.try_recv().unwrap();
        match reply {
            ControlMessage::CryptSetup(cs) => {
                assert!(cs.key.is_none());
                assert!(cs.server_nonce.is_none());
                let nonce = cs.client_nonce.expect("client_nonce must be present");
                assert_eq!(nonce, expected_iv.to_vec());

                // Server applies client_nonce and recovers decryption on the next packet.
                server_crypt.set_decrypt_iv(&nonce);
                let mut client_crypt = udp_sender.crypt;
                let recovered_pkt = client_crypt.encrypt(b"after-resync").unwrap();
                assert_eq!(server_crypt.decrypt(&recovered_pkt).unwrap(), b"after-resync");
            }
            other => panic!("expected CryptSetup reply, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn empty_crypt_setup_without_udp_sender_sends_nothing() {
        let (outbound_tx, mut outbound_rx) = mpsc::channel::<ControlMessage>(4);
        let stats = OutboundTransportStats::default();

        handle_empty_crypt_setup_resync(None, &outbound_tx, &stats).await;

        assert_eq!(stats.server_resync_requests.load(Ordering::Relaxed), 1);
        assert_eq!(stats.client_nonce_resyncs_sent.load(Ordering::Relaxed), 0);
        assert!(outbound_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn try_send_raw_rolls_back_iv_on_failure() {
        let mut crypt = Ocb2CryptState::new();
        crypt.set_key(&[0x11; 16], &[0x22; 16], &[0x33; 16]).unwrap();
        let initial_iv = *crypt.encrypt_iv();

        // Unconnected UDP socket causes try_send to return an error (EDESTADDRREQ / ENOTCONN).
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let mut sender = UdpSender { socket, crypt };

        let res = sender.try_send_raw(b"audio-frame");
        assert!(!matches!(res, Ok(true)));
        assert_eq!(*sender.crypt.encrypt_iv(), initial_iv);
    }

    #[test]
    fn a_flapping_udp_path_needs_longer_proof_each_time() {
        let stats = OutboundTransportStats::default();
        let mut liveness = UdpLivenessState::default();
        let t0 = tokio::time::Instant::now();
        liveness.on_udp_started();
        assert!(liveness.on_udp_pong(&stats, t0), "one echo is enough at login");

        let mut pongs_until_recovery = |now: tokio::time::Instant| {
            assert!(liveness.enter_fallback(&stats, now));
            assert!(!liveness.enter_fallback(&stats, now), "counted once per outage");
            (1..100).find(|_| {
                liveness.on_ping_sent();
                liveness.on_udp_pong(&stats, now)
            })
        };
        let at = |secs| t0 + Duration::from_secs(secs);
        let proofs = [100, 110, 120, 130, 140].map(|secs| pongs_until_recovery(at(secs)).unwrap());
        assert_eq!(proofs, [3, 6, 12, 24, 24]);
        assert_eq!(pongs_until_recovery(at(300)), Some(3), "stable for a while: start over");
        assert_eq!(stats.udp_fallbacks.load(Ordering::Relaxed), 6);
        assert_eq!(stats.udp_recoveries.load(Ordering::Relaxed), 6);
    }

    #[test]
    fn a_lost_ping_restarts_the_recovery_count() {
        let stats = OutboundTransportStats::default();
        let mut liveness = UdpLivenessState::default();
        let now = tokio::time::Instant::now();
        assert!(liveness.enter_fallback(&stats, now));
        for _ in 0..10 {
            liveness.on_ping_sent();
            assert!(!liveness.on_udp_pong(&stats, now));
            liveness.on_ping_sent();
            assert!(!liveness.on_udp_pong(&stats, now));
            liveness.on_ping_sent(); // lost
            liveness.on_ping_sent();
            assert!(!liveness.on_udp_pong(&stats, now));
            liveness.on_ping_sent(); // lost
        }
        assert!(!liveness.verified);
    }

    // -- UDP path against a server that behaves like murmur ---------------

    const KEY: [u8; 16] = [0x11; 16];
    const CLIENT_NONCE: [u8; 16] = [0x22; 16];
    const SERVER_NONCE: [u8; 16] = [0x33; 16];

    /// UDP side of murmur (`Server::run`): the address of a client is learned
    /// from its first packet that decrypts.  Packets from any other address
    /// are dropped for the rest of the session.
    struct FakeServer {
        socket: UdpSocket,
        crypt: Ocb2CryptState,
        peer: Option<std::net::SocketAddr>,
    }

    impl FakeServer {
        async fn bind(addr: std::net::SocketAddr) -> Self {
            let mut crypt = Ocb2CryptState::new();
            crypt.set_key(&KEY, &SERVER_NONCE, &CLIENT_NONCE).unwrap();
            Self { socket: UdpSocket::bind(addr).await.unwrap(), crypt, peer: None }
        }

        async fn recv(&mut self) -> Option<UdpMessage> {
            let mut buf = [0_u8; 1024];
            let recv = self.socket.recv_from(&mut buf);
            let (n, from) = tokio::time::timeout(Duration::from_millis(300), recv).await.ok()?.unwrap();
            if self.peer.is_some_and(|peer| peer != from) {
                return None;
            }
            let plain = self.crypt.decrypt(&buf[..n]).ok()?;
            self.peer = Some(from);
            crate::transport::udp::decode_udp_message(&plain).ok()
        }

        async fn send(&mut self, msg: &UdpMessage) {
            let payload = crate::transport::udp::encode_udp_message_for(msg, true);
            let packet = self.crypt.encrypt(&payload).unwrap();
            let _ = self.socket.send_to(&packet, self.peer.expect("client address known")).await.unwrap();
        }

        /// Answer the next ping; false when none reached us.
        async fn echo_ping(&mut self) -> bool {
            match self.recv().await {
                Some(ping @ UdpMessage::Ping(_)) => {
                    self.send(&ping).await;
                    true
                }
                _ => false,
            }
        }
    }

    struct NoopHandler;
    impl EventHandler for NoopHandler {}

    /// The parts of the event loop that own the UDP path.
    struct Client {
        udp_config: UdpConfig,
        server_addr: std::net::SocketAddr,
        state: ServerState,
        codec: Box<dyn FancyCodec>,
        udp_sender: Option<UdpSender>,
        udp_reader_task: Option<tokio::task::JoinHandle<()>>,
        udp_resync_tx: Option<mpsc::Sender<Vec<u8>>>,
        stored_crypto: Option<StoredCrypto>,
        liveness: UdpLivenessState,
        stats: Arc<OutboundTransportStats>,
        force_tcp: bool,
        outbound_tx: mpsc::Sender<ControlMessage>,
        outbound_rx: mpsc::Receiver<ControlMessage>,
        wq_sender: WorkQueueSender,
        wq_receiver: work_queue::WorkQueueReceiver,
    }

    impl Client {
        /// Connect and process the full `CryptSetup` the server sends at login.
        async fn login(server_addr: std::net::SocketAddr) -> Self {
            let (outbound_tx, outbound_rx) = mpsc::channel(64);
            let (wq_sender, wq_receiver, _audio) = work_queue::create();
            let mut client = Self {
                udp_config: UdpConfig { server_port: server_addr.port(), ..Default::default() },
                server_addr,
                state: ServerState::new(),
                codec: Box::new(fancy_codec::LegacyCodec),
                udp_sender: None,
                udp_reader_task: None,
                udp_resync_tx: None,
                stored_crypto: None,
                liveness: UdpLivenessState::default(),
                stats: Arc::default(),
                force_tcp: false,
                outbound_tx,
                outbound_rx,
                wq_sender,
                wq_receiver,
            };
            client
                .handle(ServerMessage::Control(ControlMessage::CryptSetup(mumble_tcp::CryptSetup {
                    key: Some(KEY.to_vec()),
                    client_nonce: Some(CLIENT_NONCE.to_vec()),
                    server_nonce: Some(SERVER_NONCE.to_vec()),
                })))
                .await;
            client
        }

        async fn handle(&mut self, msg: ServerMessage) {
            let decrypt_stats = self.state.decrypt_stats.clone();
            let mut ctx = EventLoopCtx {
                handler: &mut NoopHandler,
                state: &mut self.state,
                outbound_tx: &self.outbound_tx,
                codec: &mut self.codec,
                udp_sender: &mut self.udp_sender,
                udp_reader_task: &mut self.udp_reader_task,
                udp_resync_tx: &mut self.udp_resync_tx,
                stored_crypto: &mut self.stored_crypto,
                decrypt_stats,
                udp_config: &self.udp_config,
                tcp_peer_addr: Some(self.server_addr),
                wq_sender: &self.wq_sender,
                force_tcp: self.force_tcp,
                transport_stats: &self.stats,
                udp_liveness: &mut self.liveness,
            };
            let _ = ctx.handle_server_message(msg).await;
        }

        /// Handle everything the UDP reader received within a short time.
        async fn receive(&mut self) {
            while let Ok(item) =
                tokio::time::timeout(Duration::from_millis(100), self.wq_receiver.recv()).await
            {
                if let WorkItem::ServerMessage(msg) = item {
                    self.handle(msg).await;
                }
            }
        }

        /// One tick of the liveness timer.
        async fn tick(&mut self) {
            check_udp_liveness(
                self.force_tcp,
                &mut self.stored_crypto,
                &self.udp_config,
                Some(self.server_addr),
                &self.wq_sender,
                &self.outbound_tx,
                &mut self.udp_sender,
                &mut self.udp_reader_task,
                &mut self.udp_resync_tx,
                &self.state.decrypt_stats,
                &mut NoopHandler,
                true,
                &self.stats,
                &mut self.liveness,
            )
            .await;
        }

        async fn set_force_tcp(&mut self, force: bool) {
            self.force_tcp = force;
            handle_force_tcp_change(
                force,
                &mut self.stored_crypto,
                &self.udp_config,
                Some(self.server_addr),
                &self.wq_sender,
                &mut self.udp_sender,
                &mut self.udp_reader_task,
                &mut self.udp_resync_tx,
                &self.outbound_tx,
                &self.state.decrypt_stats,
                &mut NoopHandler,
                true,
                &self.stats,
                &mut self.liveness,
            )
            .await;
        }

        /// `UDPTunnel` messages queued for the server.  Any of them makes murmur
        /// switch the voice it sends us from UDP to the TCP tunnel.
        fn tunnelled(&mut self) -> usize {
            let mut count = 0;
            while let Ok(msg) = self.outbound_rx.try_recv() {
                count += usize::from(matches!(msg, ControlMessage::UdpTunnel(ref data) if data.len() >= 2));
            }
            count
        }

        fn in_fallback(&self) -> bool {
            self.stats.udp_fallback_active.load(Ordering::Relaxed)
        }
    }

    async fn connected_pair() -> (FakeServer, Client) {
        let mut server = FakeServer::bind("127.0.0.1:0".parse().unwrap()).await;
        let mut client = Client::login(server.socket.local_addr().unwrap()).await;
        assert!(server.echo_ping().await, "login sends a first ping");
        client.receive().await;
        assert!(client.liveness.verified, "UDP path must be confirmed by the echo");
        assert_eq!(client.tunnelled(), 0);
        (server, client)
    }

    #[tokio::test]
    async fn listener_keeps_hearing_others_after_a_fallback() {
        let (mut server, mut client) = connected_pair().await;
        for _ in 0..6 {
            client.tick().await;
            let _ = server.recv().await; // pings are lost: no echo
        }
        assert!(client.in_fallback());
        assert!(client.tunnelled() > 0, "the server must be told to stop sending voice over UDP");
    }

    #[tokio::test]
    async fn udp_recovers_after_a_fallback() {
        let (mut server, mut client) = connected_pair().await;
        for _ in 0..6 {
            client.tick().await;
            let _ = server.recv().await;
        }
        assert!(client.in_fallback());

        for _ in 0..RECOVERY_PONGS {
            client.tick().await;
            let _ = server.echo_ping().await;
            client.receive().await;
        }
        assert!(client.liveness.verified, "UDP works again but the client stays on TCP");
        assert!(!client.in_fallback());
        assert_eq!(client.stats.udp_recoveries.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn voice_from_others_does_not_hide_a_dead_uplink() {
        let (mut server, mut client) = connected_pair().await;
        let voice = UdpMessage::Audio(crate::proto::mumble_udp::Audio {
            sender_session: 7,
            opus_data: vec![1, 2, 3],
            ..Default::default()
        });
        for _ in 0..6 {
            client.tick().await;
            // Our packets no longer reach the server, its packets still reach us.
            server.send(&voice).await;
            client.receive().await;
        }
        assert!(client.in_fallback(), "I hear them, they do not hear me");
    }

    #[tokio::test]
    async fn switching_force_tcp_on_and_off_returns_to_udp() {
        let (mut server, mut client) = connected_pair().await;
        client.set_force_tcp(true).await;
        assert!(!client.liveness.verified);
        assert!(client.tunnelled() > 0, "the server must be told to stop sending voice over UDP");

        client.set_force_tcp(false).await;
        for _ in 0..3 {
            let _ = server.echo_ping().await;
            client.receive().await;
            client.tick().await;
        }
        assert!(client.liveness.verified, "the server only accepts the address it learned first");
    }

    #[tokio::test]
    async fn udp_starts_later_when_the_socket_cannot_be_opened_at_login() {
        let mut server = FakeServer::bind("127.0.0.1:0".parse().unwrap()).await;
        let reachable = server.socket.local_addr().unwrap();
        // Port 0 is never a valid destination, so opening the path fails.
        let mut client = Client::login("127.0.0.1:0".parse().unwrap()).await;
        assert!(client.udp_sender.is_none());
        client.tick().await;
        assert!(client.in_fallback(), "the user must see that audio runs over TCP");

        client.server_addr = reachable;
        client.udp_config.server_port = reachable.port();
        client.tick().await;
        assert!(server.echo_ping().await);
        client.receive().await;
        assert!(client.liveness.verified);
        assert!(!client.in_fallback());
    }

    #[tokio::test]
    async fn icmp_errors_do_not_end_the_udp_path() {
        // Reserve a port, then close it so packets are answered with ICMP port unreachable.
        let addr = UdpSocket::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap();
        let mut client = Client::login(addr).await;
        for _ in 0..2 {
            client.tick().await;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(client.udp_reader_task.as_ref().is_some_and(|task| !task.is_finished()));

        // The server comes up on the same port.
        let mut server = FakeServer::bind(addr).await;
        for _ in 0..4 {
            client.tick().await;
            let _ = server.echo_ping().await;
            client.receive().await;
        }
        assert!(client.liveness.verified);
    }
}
