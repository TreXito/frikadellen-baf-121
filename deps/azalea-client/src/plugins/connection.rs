use std::{
    backtrace::{Backtrace, BacktraceStatus},
    env,
    fmt::Debug,
    io::Cursor,
    mem,
    sync::{
        Arc, LazyLock, OnceLock,
        atomic::{self, AtomicBool},
    },
    task::{Context, Poll, Wake, Waker},
};

use azalea_crypto::Aes128CfbEnc;
use azalea_protocol::{
    connect::{RawReadConnection, RawWriteConnection},
    packets::{
        ConnectionProtocol, Packet, ProtocolPacket, config::ClientboundConfigPacket,
        game::ClientboundGamePacket, login::ClientboundLoginPacket,
    },
    read::{ReadPacketError, deserialize_packet},
    write::serialize_packet,
};
use bevy_app::prelude::*;
use bevy_ecs::prelude::*;
use bevy_tasks::{IoTaskPool, futures_lite::future};
use thiserror::Error;
use tokio::{
    io::AsyncWriteExt,
    net::tcp::OwnedWriteHalf,
    sync::{
        Notify,
        mpsc::{self},
    },
};
use tracing::{debug, error, info, trace, warn};

use super::packet::{
    config::ReceiveConfigPacketEvent, game::ReceiveGamePacketEvent, login::ReceiveLoginPacketEvent,
};
use crate::packet::{config, game, login};

/// Observer for raw packets, for offline protocol analysis.
///
/// Called with `(inbound, state, packet name, raw packet)`. `raw packet` is the
/// uncompressed, decrypted frame body: the VarInt packet id followed by the
/// packet fields, exactly as a vanilla client's codec sees it. Inbound game and
/// configuration packets report their protocol state; outbound packets report
/// `None`. Unset by default, so it costs one atomic load per packet.
pub type PacketTap = fn(bool, Option<ConnectionProtocol>, &'static str, &[u8]);

/// Set once by the embedding application to receive every [`PacketTap`] call.
pub static PACKET_TAP: OnceLock<PacketTap> = OnceLock::new();

/// The name [`PACKET_TAP`] gets for an inbound game or configuration frame
/// azalea could not decode. The frame is still dropped afterwards, as before.
pub const UNDECODABLE: &str = "undecodable";

/// Log target for protocol events an embedding application must see even when
/// it mutes `azalea_client` (BAF does, for harmless decode noise).
pub const PROTOCOL_LOG_TARGET: &str = "baf_protocol";

/// The VarInt packet id at the start of a raw frame.
fn raw_packet_id(raw_packet: &[u8]) -> Option<u32> {
    let mut value = 0u32;
    for (i, byte) in raw_packet.iter().take(5).enumerate() {
        value |= u32::from(byte & 0x7f) << (7 * i);
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

/// A dropped configuration packet can leave a server transfer unfinished, so
/// it is always logged. In game, azalea has known harmless failures (an
/// equipment slot it does not know), so each packet id is logged once.
fn report_undecodable(
    state: ConnectionProtocol,
    raw_packet: &[u8],
    error: &impl std::fmt::Display,
) {
    if let Some(tap) = PACKET_TAP.get() {
        tap(true, Some(state), UNDECODABLE, raw_packet);
    }
    static LOGGED_GAME_IDS: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());
    let id = raw_packet_id(raw_packet);
    let id_text = id.map_or_else(|| "?".to_owned(), |id| format!("0x{id:02x}"));
    if state == ConnectionProtocol::Configuration {
        error!(
            target: PROTOCOL_LOG_TARGET,
            "Dropped an undecodable configuration packet (id {id_text}, {} bytes): {error}",
            raw_packet.len()
        );
        return;
    }
    let first = match (id, LOGGED_GAME_IDS.lock()) {
        (Some(id), Ok(mut logged)) if !logged.contains(&id) => {
            logged.push(id);
            true
        }
        _ => false,
    };
    if first {
        warn!(
            target: PROTOCOL_LOG_TARGET,
            "Dropped an undecodable game packet (id {id_text}, {} bytes, logged once per id): {error}",
            raw_packet.len()
        );
    }
}

/// Wakes the schedule loop the moment the server socket has bytes to read.
///
/// Packets are only read inside [`read_packets`], once per frame, so without
/// this a packet that lands just after a frame waits for the frame timer.
/// When this resource is present, `read_packets` registers [`Self::waker`] on
/// the socket after draining it, and the schedule loop starts the next frame
/// as soon as it fires instead of when its timer runs out.
#[derive(Resource, Clone)]
pub struct PacketWake {
    notify: Arc<Notify>,
    waker: Waker,
}

struct NotifyWaker(Arc<Notify>);
impl Wake for NotifyWaker {
    fn wake(self: Arc<Self>) {
        self.0.notify_one();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.0.notify_one();
    }
}

impl PacketWake {
    pub fn new(notify: Arc<Notify>) -> Self {
        let waker = Waker::from(Arc::new(NotifyWaker(notify.clone())));
        Self { notify, waker }
    }

    /// The notifier the schedule loop waits on.
    pub fn notify(&self) -> &Arc<Notify> {
        &self.notify
    }
}

/// Called right after each clientbound game packet is handled, inside the same
/// [`read_packets`] pass.
///
/// By then the packet's handler has run and every observer it triggered has
/// finished, so the world already reflects the packet. It is the earliest point
/// a bot can act on a packet: a system, an `Event::Packet` handler or a task
/// that takes the ECS lock all wait for the rest of the frame first.
///
/// The hook runs with the world borrowed mutably, so it must not try to lock
/// the ECS (`Client` methods do) and should stay short.
#[derive(Resource, Clone)]
pub struct GamePacketHook(pub Arc<GamePacketHookFn>);

/// The function behind a [`GamePacketHook`].
pub type GamePacketHookFn = dyn Fn(&mut World, Entity, &ClientboundGamePacket) + Send + Sync;

pub struct ConnectionPlugin;
impl Plugin for ConnectionPlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(PreUpdate, (read_packets, poll_all_writer_tasks).chain());
    }
}

pub fn read_packets(ecs: &mut World) {
    let mut entity_and_conn_query = ecs.query::<(Entity, &mut RawConnection)>();
    let mut conn_query = ecs.query::<&mut RawConnection>();

    let mut entities_handling_packets = Vec::new();
    let mut entities_with_injected_packets = Vec::new();
    for (entity, mut raw_conn) in entity_and_conn_query.iter_mut(ecs) {
        if !raw_conn.injected_clientbound_packets.is_empty() {
            entities_with_injected_packets.push((
                entity,
                mem::take(&mut raw_conn.injected_clientbound_packets),
            ));
        }

        if raw_conn.network.is_none() {
            // no network connection, don't bother with the normal packet handling
            continue;
        }

        entities_handling_packets.push(entity);
    }

    let mut queued_packet_events = QueuedPacketEvents::default();
    let packet_waker = ecs
        .get_resource::<PacketWake>()
        .map(|packet_wake| packet_wake.waker.clone());

    // handle injected packets, see the comment on
    // RawConnection::injected_clientbound_packets for more info
    for (entity, raw_packets) in entities_with_injected_packets {
        for raw_packet in raw_packets {
            let conn = conn_query.get(ecs, entity).unwrap();
            let state = conn.state;

            trace!("Received injected packet with bytes: {raw_packet:?}");
            if let Err(e) =
                handle_raw_packet(ecs, &raw_packet, entity, state, &mut queued_packet_events)
            {
                error!("Error reading injected packet: {e}");
            }
        }
    }

    for entity in entities_handling_packets {
        loop {
            let mut conn = conn_query.get_mut(ecs, entity).unwrap();
            let net_conn = conn.net_conn().unwrap();
            let read_res = net_conn.reader.try_read();
            let state = conn.state;
            match read_res {
                Ok(Some(raw_packet)) => {
                    let raw_packet = Arc::<[u8]>::from(raw_packet);
                    if let Err(e) = handle_raw_packet(
                        ecs,
                        &raw_packet,
                        entity,
                        state,
                        &mut queued_packet_events,
                    ) {
                        error!("Error reading packet: {e}");

                        let mut backtrace_logged = false;

                        let dyn_error = &e as &dyn std::error::Error;
                        let backtrace = std::error::request_ref::<Backtrace>(dyn_error);
                        if let Some(backtrace) = backtrace
                            // this check ensures that RUST_BACKTRACE is set
                            && backtrace.status() == BacktraceStatus::Captured
                        {
                            backtrace_logged = true;
                            eprintln!("{}", backtrace);
                        }

                        static PANIC_ON_PACKET_ERROR: LazyLock<bool> = LazyLock::new(|| {
                            // this is also mentioned in azalea's docs, if you rename it, then don't
                            // forget to update that
                            env::var("AZALEA_PANIC_ON_PACKET_ERROR")
                                .map(|s| s == "1" || s == "true")
                                .unwrap_or(false)
                        });

                        if *PANIC_ON_PACKET_ERROR {
                            if backtrace_logged {
                                println!("\n---\n");
                            }
                            panic!();
                        }
                    }
                }
                Ok(None) => {
                    // no packets available. Ask the socket to wake the schedule
                    // loop when the next ones arrive, so they are handled then
                    // instead of on the next frame tick.
                    if let Some(waker) = &packet_waker
                        && let Some(net_conn) = conn.net_conn()
                        && net_conn.register_read_waker(waker)
                    {
                        // bytes landed between the drain and the registration
                        waker.wake_by_ref();
                    }
                    break;
                }
                Err(err) => {
                    log_for_error(&err);

                    if matches!(
                        &*err,
                        ReadPacketError::IoError { .. } | ReadPacketError::ConnectionClosed
                    ) {
                        info!("Server closed connection");
                        // ungraceful disconnect :(
                        conn.network = None;
                        // setting this will make us send a DisconnectEvent
                        conn.is_alive = false;
                    }

                    break;
                }
            }
        }
    }

    queued_packet_events.write_messages(ecs);
}

fn poll_all_writer_tasks(mut conn_query: Query<&mut RawConnection>) {
    for mut conn in conn_query.iter_mut() {
        if let Some(net_conn) = &mut conn.network {
            // this needs to be done at some point every update to make sure packets are
            // actually sent to the network

            if net_conn.poll_writer().is_some() {
                // means the writer task ended
                conn.network = None;
                conn.is_alive = false;
            }
        }
    }
}

#[derive(Default)]
pub struct QueuedPacketEvents {
    login: Vec<ReceiveLoginPacketEvent>,
    config: Vec<ReceiveConfigPacketEvent>,
    game: Vec<ReceiveGamePacketEvent>,
}
impl QueuedPacketEvents {
    fn write_messages(&mut self, ecs: &mut World) {
        ecs.write_message_batch(self.login.drain(..));
        ecs.write_message_batch(self.config.drain(..));
        ecs.write_message_batch(self.game.drain(..));
    }
}

fn log_for_error(error: &ReadPacketError) {
    if !matches!(*error, ReadPacketError::ConnectionClosed) {
        error!("Error reading packet from Client: {error:?}");
    }
}

/// The client's connection to the server.
#[derive(Component)]
pub struct RawConnection {
    /// The network connection to the server.
    ///
    /// This isn't guaranteed to be present, for example during the main packet
    /// handlers or at all times during tests.
    ///
    /// You shouldn't rely on this. Instead, use the events for sending packets
    /// like [`SendGamePacketEvent`](crate::packet::game::SendGamePacketEvent) /
    /// [`SendConfigPacketEvent`](crate::packet::config::SendConfigPacketEvent)
    /// / [`SendLoginPacketEvent`](crate::packet::login::SendLoginPacketEvent).
    ///
    /// To check if we haven't disconnected from the server, use
    /// [`Self::is_alive`].
    pub(crate) network: Option<NetworkConnection>,
    pub state: ConnectionProtocol,
    pub(crate) is_alive: bool,

    /// This exists for internal testing purposes and probably shouldn't be used
    /// for normal bots.
    ///
    /// It's basically a way to make our client think it received a packet from
    /// the server without needing to interact with the network.
    pub injected_clientbound_packets: Vec<Box<[u8]>>,
}
impl RawConnection {
    pub fn new(
        reader: RawReadConnection,
        writer: RawWriteConnection,
        state: ConnectionProtocol,
    ) -> Self {
        // Patched by frikadellen-baf: `Connection::new` turns Nagle off, but
        // `Connection::new_with_proxy` never did, so through a SOCKS5 proxy a
        // click written right after another small packet sat in the kernel
        // until the first one was acked. Set it here for both paths.
        if let Err(e) = reader.read_stream.as_ref().set_nodelay(true) {
            warn!("Could not enable TCP_NODELAY on the server connection: {e}");
        }

        let task_pool = IoTaskPool::get();

        let (network_packet_writer_tx, network_packet_writer_rx) =
            mpsc::unbounded_channel::<Box<[u8]>>();

        let writer_task =
            task_pool.spawn(write_task(network_packet_writer_rx, writer.write_stream));

        let mut conn = Self::new_networkless(state);
        conn.network = Some(NetworkConnection {
            reader,
            enc_cipher: writer.enc_cipher,
            network_packet_writer_tx,
            writer_task,
        });

        conn
    }

    pub fn new_networkless(state: ConnectionProtocol) -> Self {
        Self {
            network: None,
            state,
            is_alive: true,
            injected_clientbound_packets: Vec::new(),
        }
    }

    pub fn is_alive(&self) -> bool {
        self.is_alive
    }

    /// Write a packet to the server without emitting any events.
    ///
    /// This is called by the handlers for [`SendGamePacketEvent`],
    /// [`SendConfigPacketEvent`], and [`SendLoginPacketEvent`].
    ///
    /// [`SendGamePacketEvent`]: crate::packet::game::SendGamePacketEvent
    /// [`SendConfigPacketEvent`]: crate::packet::config::SendConfigPacketEvent
    /// [`SendLoginPacketEvent`]: crate::packet::login::SendLoginPacketEvent
    pub fn write<P: ProtocolPacket + Debug>(
        &mut self,
        packet: impl Packet<P>,
    ) -> Result<(), WritePacketError> {
        if let Some(network) = &mut self.network {
            network.write(packet)?;
        } else {
            static WARNED: AtomicBool = AtomicBool::new(false);
            if !WARNED.swap(true, atomic::Ordering::Relaxed) {
                debug!(
                    "tried to write packet to the network but there is no NetworkConnection. if you're trying to send a packet from the handler function, use self.write instead"
                );
            }
        }
        Ok(())
    }

    pub fn net_conn(&mut self) -> Option<&mut NetworkConnection> {
        self.network.as_mut()
    }
}

pub fn handle_raw_packet(
    ecs: &mut World,
    raw_packet: &[u8],
    entity: Entity,
    state: ConnectionProtocol,
    queued_packet_events: &mut QueuedPacketEvents,
) -> Result<(), Box<ReadPacketError>> {
    let stream = &mut Cursor::new(raw_packet);
    match state {
        ConnectionProtocol::Handshake => {
            unreachable!()
        }
        ConnectionProtocol::Game => {
            let packet = match deserialize_packet::<ClientboundGamePacket>(stream) {
                Ok(packet) => Arc::new(packet),
                Err(error) => {
                    report_undecodable(state, raw_packet, &error);
                    return Err(error);
                }
            };
            trace!("Packet: {packet:?}");
            if let Some(tap) = PACKET_TAP.get() {
                tap(true, Some(state), packet.name(), raw_packet);
            }
            game::process_packet(ecs, entity, packet.as_ref());
            if let Some(hook) = ecs
                .get_resource::<GamePacketHook>()
                .map(|hook| hook.0.clone())
            {
                hook(ecs, entity, packet.as_ref());
            }
            queued_packet_events
                .game
                .push(ReceiveGamePacketEvent { entity, packet });
        }
        ConnectionProtocol::Status => {
            unreachable!()
        }
        ConnectionProtocol::Login => {
            let packet = Arc::new(deserialize_packet::<ClientboundLoginPacket>(stream)?);
            trace!("Packet: {packet:?}");
            login::process_packet(ecs, entity, &packet);
            queued_packet_events
                .login
                .push(ReceiveLoginPacketEvent { entity, packet });
        }
        ConnectionProtocol::Configuration => {
            let packet = match deserialize_packet::<ClientboundConfigPacket>(stream) {
                Ok(packet) => Arc::new(packet),
                Err(error) => {
                    report_undecodable(state, raw_packet, &error);
                    return Err(error);
                }
            };
            trace!("Packet: {packet:?}");
            if let Some(tap) = PACKET_TAP.get() {
                tap(true, Some(state), packet.name(), raw_packet);
            }
            config::process_packet(ecs, entity, &packet);
            queued_packet_events
                .config
                .push(ReceiveConfigPacketEvent { entity, packet });
        }
    };

    Ok(())
}

pub struct NetworkConnection {
    reader: RawReadConnection,
    // compression threshold is in the RawReadConnection
    pub enc_cipher: Option<Aes128CfbEnc>,

    pub writer_task: bevy_tasks::Task<()>,
    /// A queue of raw TCP packets to send.
    ///
    /// These will not be modified further, they should already be serialized
    /// and compressed and encrypted before being added here.
    network_packet_writer_tx: mpsc::UnboundedSender<Box<[u8]>>,
}
impl NetworkConnection {
    pub fn write<P: ProtocolPacket + Debug>(
        &mut self,
        packet: impl Packet<P>,
    ) -> Result<(), WritePacketError> {
        let packet = packet.into_variant();
        let raw_packet = serialize_packet(&packet)?;
        if let Some(tap) = PACKET_TAP.get() {
            tap(false, None, packet.name(), &raw_packet);
        }
        self.write_raw(&raw_packet)?;

        Ok(())
    }

    pub fn write_raw(&mut self, raw_packet: &[u8]) -> Result<(), WritePacketError> {
        let network_packet = azalea_protocol::write::encode_to_network_packet(
            raw_packet,
            self.reader.compression_threshold,
            &mut self.enc_cipher,
        );
        self.network_packet_writer_tx
            .send(network_packet.into_boxed_slice())?;
        Ok(())
    }

    /// Register `waker` to be woken when the socket has bytes to read.
    ///
    /// Returns `true` when the socket is already readable (or closed), in
    /// which case the waker is not stored and the caller must not wait.
    ///
    /// Call it only after [`RawReadConnection::try_read`] returned no packet:
    /// every read replaces the socket's registered read waker.
    pub fn register_read_waker(&self, waker: &Waker) -> bool {
        let mut cx = Context::from_waker(waker);
        matches!(
            self.reader.read_stream.as_ref().poll_read_ready(&mut cx),
            Poll::Ready(_)
        )
    }

    /// Makes sure packets get sent and returns Some(()) if the connection has
    /// closed.
    pub fn poll_writer(&mut self) -> Option<()> {
        let poll_once_res = future::poll_once(&mut self.writer_task);
        future::block_on(poll_once_res)
    }

    pub fn set_compression_threshold(&mut self, threshold: Option<u32>) {
        trace!("Set compression threshold to {threshold:?}");
        self.reader.compression_threshold = threshold;
    }
    /// Set the encryption key that is used to encrypt and decrypt packets.
    ///
    /// The same key is used for both reading and writing.
    pub fn set_encryption_key(&mut self, key: [u8; 16]) {
        trace!("Enabled protocol encryption");
        let (enc_cipher, dec_cipher) = azalea_crypto::create_cipher(&key);
        self.reader.dec_cipher = Some(dec_cipher);
        self.enc_cipher = Some(enc_cipher);
    }
}

async fn write_task(
    mut network_packet_writer_rx: mpsc::UnboundedReceiver<Box<[u8]>>,
    mut write_half: OwnedWriteHalf,
) {
    while let Some(network_packet) = network_packet_writer_rx.recv().await {
        if let Err(e) = write_half.write_all(&network_packet).await {
            debug!("Error writing packet to server: {e}");
            break;
        };
    }

    trace!("write task is done");
}

#[derive(Debug, Error)]
pub enum WritePacketError {
    #[error("Wrong protocol state: expected {expected:?}, got {got:?}")]
    WrongState {
        expected: ConnectionProtocol,
        got: ConnectionProtocol,
    },
    #[error(transparent)]
    Encoding(#[from] azalea_protocol::write::PacketEncodeError),
    #[error(transparent)]
    SendError {
        #[from]
        #[backtrace]
        source: mpsc::error::SendError<Box<[u8]>>,
    },
}
