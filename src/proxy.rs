//! In-process `127.0.0.1:<port>` TCP translating proxy bridging Sunrise 26.3 (`777`)
//! clients to NeoForge 1.21.1 (`21.1.248`, protocol `767`) servers.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, OnceLock, RwLock};
use std::thread;
use std::time::Duration;

use crate::api::{global_registry_snapshot, ChannelFlow, ChannelSpec, SessionInfo};
use crate::diag;
use crate::remap::RemapTable;
use crate::target::TargetKind;
use crate::translate::{CompressionUpdate, ConnectionTranslator, ProtocolState, UpstreamTarget};
use crate::wire::{decode_raw_frame, read_raw_frame, write_frame, write_nbt_text, Writer};

const NF_SCHEME_PREFIX: &str = "nf://";
const MAX_PROBED_SERVERS: usize = 64;
const MAX_PROBED_CHANNELS_PER_SERVER: usize = 4096;

#[derive(Debug, Default, Clone, Copy)]
struct CompressionState {
    server_in: Option<i32>,
    server_out: Option<i32>,
    client_in: Option<i32>,
    client_out: Option<i32>,
}

impl CompressionState {
    fn apply(&mut self, update: CompressionUpdate) {
        match update {
            CompressionUpdate::Both(v) => {
                self.server_in = v;
                self.server_out = v;
                self.client_in = v;
                self.client_out = v;
            }
            CompressionUpdate::ServerOnly(v) => {
                self.server_in = v;
                self.server_out = v;
            }
            CompressionUpdate::ClientOutbound(v) => {
                self.client_out = v;
            }
            CompressionUpdate::ClientInbound(v) => {
                self.client_in = v;
            }
        }
    }
}

#[derive(Default)]
struct ProbedChannelStore {
    entries: HashMap<String, Vec<ChannelSpec>>,
    lru: VecDeque<String>,
}

impl ProbedChannelStore {
    fn touch(&mut self, server_addr: &str) {
        if let Some(pos) = self.lru.iter().position(|k| k == server_addr) {
            self.lru.remove(pos);
        }
        self.lru.push_back(server_addr.to_owned());
    }

    fn get(&mut self, server_addr: &str) -> Vec<ChannelSpec> {
        let Some(channels) = self.entries.get(server_addr).cloned() else {
            return Vec::new();
        };
        self.touch(server_addr);
        channels
    }

    fn record(
        &mut self,
        server_addr: &str,
        probed: &[ChannelSpec],
        max_servers: usize,
        max_channels_per_server: usize,
    ) -> (usize, usize, usize, usize) {
        if max_servers == 0 || max_channels_per_server == 0 {
            return (0, 0, 0, 0);
        }
        if !self.entries.contains_key(server_addr) {
            while self.entries.len() >= max_servers {
                if let Some(oldest) = self.lru.pop_front() {
                    self.entries.remove(&oldest);
                } else {
                    break;
                }
            }
            self.entries.insert(server_addr.to_owned(), Vec::new());
        }
        self.touch(server_addr);
        let entry = self.entries.entry(server_addr.to_owned()).or_default();
        let capped = merge_probed_channels_bounded(entry, probed, max_channels_per_server);
        if capped {
            diag::warn_once(
                "probed_channels_cap",
                server_addr,
                &format!(
                    "probed channel cache for '{server_addr}' reached cap ({max_channels_per_server}); ignoring additional new channels"
                ),
            );
        }
        let (mut sb, mut cb, mut bi) = (0usize, 0usize, 0usize);
        for ch in entry.iter() {
            match ch.flow {
                ChannelFlow::Serverbound => sb += 1,
                ChannelFlow::Clientbound => cb += 1,
                _ => bi += 1,
            }
        }
        (entry.len(), sb, cb, bi)
    }
}

static PROXY_CACHE: OnceLock<Mutex<HashMap<String, &'static str>>> = OnceLock::new();
static PROBED_CHANNELS: OnceLock<Mutex<ProbedChannelStore>> = OnceLock::new();
static ACTIVE_SESSIONS: OnceLock<RwLock<ActiveSessions>> = OnceLock::new();

type OutboundServerbound = (i32, Vec<u8>);

#[derive(Clone)]
struct ActiveSessionHandle {
    session: Arc<RwLock<SessionInfo>>,
    in_play: Arc<AtomicBool>,
    remap: Arc<RwLock<Arc<RemapTable>>>,
    oob_tx: mpsc::Sender<OutboundServerbound>,
}

#[derive(Default)]
struct ActiveSessions {
    by_id: HashMap<u64, ActiveSessionHandle>,
    play_order: Vec<u64>,
}

fn active_sessions_store() -> &'static RwLock<ActiveSessions> {
    ACTIVE_SESSIONS.get_or_init(|| RwLock::new(ActiveSessions::default()))
}

fn rw_read<'a, T>(lock: &'a RwLock<T>) -> std::sync::RwLockReadGuard<'a, T> {
    lock.read().unwrap_or_else(|e| e.into_inner())
}

fn rw_write<'a, T>(lock: &'a RwLock<T>) -> std::sync::RwLockWriteGuard<'a, T> {
    lock.write().unwrap_or_else(|e| e.into_inner())
}

fn register_active_session(connection_id: u64, handle: ActiveSessionHandle) {
    let mut store = rw_write(active_sessions_store());
    store.by_id.insert(connection_id, handle);
}

fn mark_session_play(connection_id: u64, info: SessionInfo, remap: Arc<RemapTable>) {
    let handle = {
        let mut store = rw_write(active_sessions_store());
        let Some(handle) = store.by_id.get(&connection_id).cloned() else {
            return;
        };
        store.play_order.retain(|&id| id != connection_id);
        store.play_order.push(connection_id);
        handle
    };
    *rw_write(&handle.session) = info;
    *rw_write(&handle.remap) = remap;
    handle.in_play.store(true, Ordering::Release);
}

fn mark_session_not_play(connection_id: u64) {
    let handle = {
        let mut store = rw_write(active_sessions_store());
        store.play_order.retain(|&id| id != connection_id);
        store.by_id.get(&connection_id).cloned()
    };
    if let Some(handle) = handle {
        handle.in_play.store(false, Ordering::Release);
    }
}

fn unregister_active_session(connection_id: u64) {
    let removed = {
        let mut store = rw_write(active_sessions_store());
        store.play_order.retain(|&id| id != connection_id);
        store.by_id.remove(&connection_id)
    };
    if let Some(handle) = removed {
        handle.in_play.store(false, Ordering::Release);
    }
}

pub(crate) fn active_sessions() -> Vec<SessionInfo> {
    let handles: Vec<ActiveSessionHandle> = {
        let store = rw_read(active_sessions_store());
        store
            .play_order
            .iter()
            .filter_map(|id| store.by_id.get(id).cloned())
            .collect()
    };
    handles
        .into_iter()
        .filter(|h| h.in_play.load(Ordering::Acquire))
        .map(|h| rw_read(&h.session).clone())
        .collect()
}

pub(crate) fn active_connection_id() -> Option<u64> {
    let store = rw_read(active_sessions_store());
    store
        .play_order
        .iter()
        .rev()
        .copied()
        .find(|id| store.by_id.get(id).is_some_and(|h| h.in_play.load(Ordering::Acquire)))
}

pub(crate) fn session_remap_snapshot(connection_id: u64) -> Option<Arc<RemapTable>> {
    let handle = rw_read(active_sessions_store()).by_id.get(&connection_id).cloned()?;
    let snap = Arc::clone(&rw_read(&handle.remap));
    Some(snap)
}

pub(crate) fn send_serverbound_play_raw(
    connection_id: u64,
    packet_id_767: i32,
    payload_767: &[u8],
) -> Result<(), String> {
    if packet_id_767 < 0 {
        return Err(format!("invalid negative 767 packet id {packet_id_767}"));
    }
    if packet_id_767 == crate::translate::play::c2s_767::CONFIGURATION_ACKNOWLEDGED {
        return Err("refusing to send phase-control CONFIGURATION_ACKNOWLEDGED out-of-band".to_owned());
    }
    let handle = rw_read(active_sessions_store())
        .by_id
        .get(&connection_id)
        .cloned()
        .ok_or_else(|| format!("unknown or disconnected connection_id {connection_id}"))?;
    if !handle.in_play.load(Ordering::Acquire) {
        return Err(format!("connection_id {connection_id} is not in Play phase"));
    }
    handle
        .oob_tx
        .send((packet_id_767, payload_767.to_vec()))
        .map_err(|_| format!("connection_id {connection_id} outbound channel closed"))
}

fn lock_or_recover<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn escape_json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

/// Encode a clientbound `DISCONNECT` packet for fatal `Login` or `Configuration` translation errors.
fn encode_error_disconnect(state: ProtocolState, err: &str) -> Option<(i32, Vec<u8>)> {
    let msg = format!("Bridge translation error: {err}");
    match state {
        ProtocolState::Login => {
            let mut w = Writer::new();
            let json = format!("{{\"text\":\"{}\"}}", escape_json_string(&msg));
            w.string(&json);
            Some((crate::translate::login::s2c::DISCONNECT, w.data))
        }
        ProtocolState::Configuration => {
            let mut w = Writer::new();
            write_nbt_text(&mut w, &msg);
            Some((crate::translate::configuration::s2c_777::DISCONNECT, w.data))
        }
        ProtocolState::Handshake | ProtocolState::Status | ProtocolState::Play => None,
    }
}

fn proxy_cache() -> &'static Mutex<HashMap<String, &'static str>> {
    PROXY_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn probed_channels_store() -> &'static Mutex<ProbedChannelStore> {
    PROBED_CHANNELS.get_or_init(|| Mutex::new(ProbedChannelStore::default()))
}

fn merge_probed_channels_bounded(
    entry: &mut Vec<ChannelSpec>,
    probed: &[ChannelSpec],
    max_channels: usize,
) -> bool {
    let mut dropped = false;
    for ch in probed {
        if let Some(existing) = entry.iter_mut().find(|existing| existing.id == ch.id) {
            *existing = ch.clone();
        } else if entry.len() < max_channels {
            entry.push(ch.clone());
        } else {
            dropped = true;
        }
    }
    dropped
}

#[cfg(test)]
fn merge_probed_channels(entry: &mut Vec<ChannelSpec>, probed: &[ChannelSpec]) {
    let _ = merge_probed_channels_bounded(entry, probed, MAX_PROBED_CHANNELS_PER_SERVER);
}

/// Resolve whether `address` should be intercepted by the NeoForge bridge.
///
/// Matches `nf://<host>[:port]` (case-insensitive) or any custom matcher registered via
/// [`crate::api::register_server_matcher`]. Returns `None` for all other addresses.
pub fn resolve_upstream_target(address: &str) -> Option<UpstreamTarget> {
    let trimmed = address.trim();
    if trimmed.len() >= NF_SCHEME_PREFIX.len()
        && trimmed[..NF_SCHEME_PREFIX.len()].eq_ignore_ascii_case(NF_SCHEME_PREFIX)
    {
        return UpstreamTarget::parse(&trimmed[NF_SCHEME_PREFIX.len()..]);
    }

    let matched = global_registry_snapshot().match_server(trimmed);
    matched.and_then(|raw| UpstreamTarget::parse(&raw))
}

/// Mixin entrypoint invoked by `Screen::click`.
///
/// Intercepts `nf://...` (and registered server matcher targets), binds an in-process
/// `127.0.0.1:<port>` translating proxy, and returns `"127.0.0.1:<port>"` (`&'static str`).
/// Leaves all other addresses untouched.
pub fn rewrite_join_address(address: &str) -> &str {
    let Some(upstream) = resolve_upstream_target(address) else {
        return address;
    };
    match ensure_proxy_for(upstream) {
        Ok(local_addr) => local_addr,
        Err(_) => address,
    }
}

/// Ensure a local `127.0.0.1:<port>` proxy listener is running for `upstream` and return
/// its static address string.
pub fn ensure_proxy_for(upstream: UpstreamTarget) -> io::Result<&'static str> {
    let key = upstream.socket_addr();
    {
        let cache = lock_or_recover(proxy_cache());
        if let Some(&existing) = cache.get(&key) {
            return Ok(existing);
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0")?;
    let local_port = listener.local_addr()?.port();
    let local_str: &'static str = Box::leak(format!("127.0.0.1:{local_port}").into_boxed_str());

    {
        let mut cache = lock_or_recover(proxy_cache());
        cache.insert(key, local_str);
    }

    thread::Builder::new()
        .name(format!("nf-bridge-accept-{local_port}"))
        .spawn(move || {
            for incoming in listener.incoming() {
                let Ok(client_stream) = incoming else {
                    break;
                };
                let target = upstream.clone();
                let _ = thread::Builder::new()
                    .name("nf-bridge-conn".to_owned())
                    .spawn(move || {
                        let _ = handle_connection(client_stream, target);
                    });
            }
        })?;

    Ok(local_str)
}

#[cfg(test)]
fn spawn_proxy_for_target(upstream: UpstreamTarget, target: TargetKind) -> io::Result<String> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let local_port = listener.local_addr()?.port();
    thread::Builder::new()
        .name(format!("nf-bridge-test-{local_port}"))
        .spawn(move || {
            for incoming in listener.incoming() {
                let Ok(client_stream) = incoming else {
                    break;
                };
                let u = upstream.clone();
                let _ = thread::Builder::new()
                    .name("nf-bridge-test-conn".to_owned())
                    .spawn(move || {
                        let _ = handle_connection_for_target(client_stream, u, target);
                    });
            }
        })?;
    Ok(format!("127.0.0.1:{local_port}"))
}

struct DisconnectGuard {
    connection_id: u64,
    in_play: Arc<AtomicBool>,
    session: Arc<Mutex<Option<SessionInfo>>>,
}

impl Drop for DisconnectGuard {
    fn drop(&mut self) {
        self.in_play.store(false, Ordering::Release);
        unregister_active_session(self.connection_id);
        let info = lock_or_recover(&self.session).take();
        if let Some(info) = info {
            let hooks = global_registry_snapshot().disconnect_hooks();
            for hook in hooks {
                hook(&info);
            }
        }
    }
}

fn handle_connection(client_stream: TcpStream, upstream: UpstreamTarget) -> io::Result<()> {
    handle_connection_for_target(client_stream, upstream, crate::target::TARGET)
}

fn is_server_disconnect_767(state: ProtocolState, packet_id: i32) -> bool {
    match state {
        ProtocolState::Login => packet_id == 0x00,
        ProtocolState::Configuration => packet_id == 0x02,
        ProtocolState::Play => packet_id == crate::translate::play::s2c_767::DISCONNECT,
        ProtocolState::Handshake | ProtocolState::Status => false,
    }
}

fn handle_connection_for_target(
    client_stream: TcpStream,
    upstream: UpstreamTarget,
    target: TargetKind,
) -> io::Result<()> {
    let _active_session = crate::vanilla_registries::enter_active_session();
    let _ = client_stream.set_nodelay(true);
    let server_addr = upstream.socket_addr();
    let server_stream = TcpStream::connect(&server_addr)?;
    let _ = server_stream.set_nodelay(true);

    let extra_channels = lock_or_recover(probed_channels_store()).get(&server_addr);

    let initial_translator =
        ConnectionTranslator::with_extra_channels_for_target(upstream, extra_channels, target);
    let connection_id = initial_translator.session.connection_id;
    let initial_session = initial_translator.session.clone();
    let initial_remap = Arc::new(initial_translator.remap.clone());

    let translator = Arc::new(Mutex::new(initial_translator));
    let compression: Arc<Mutex<CompressionState>> =
        Arc::new(Mutex::new(CompressionState::default()));
    let connected_session: Arc<Mutex<Option<SessionInfo>>> = Arc::new(Mutex::new(None));
    let clean_disconnect = Arc::new(AtomicBool::new(false));
    let in_play = Arc::new(AtomicBool::new(false));
    let remap_snapshot = Arc::new(RwLock::new(initial_remap));
    let session_snapshot = Arc::new(RwLock::new(initial_session));
    let (oob_tx, oob_rx) = mpsc::channel::<OutboundServerbound>();

    register_active_session(
        connection_id,
        ActiveSessionHandle {
            session: Arc::clone(&session_snapshot),
            in_play: Arc::clone(&in_play),
            remap: Arc::clone(&remap_snapshot),
            oob_tx,
        },
    );

    let _disconnect_guard = DisconnectGuard {
        connection_id,
        in_play: Arc::clone(&in_play),
        session: Arc::clone(&connected_session),
    };

    let client_writer = Arc::new(Mutex::new(client_stream.try_clone()?));
    let server_writer = Arc::new(Mutex::new(server_stream.try_clone()?));

    // OOB serverbound Play sender thread (drains api::send_play_payload / send_serverbound_play_raw)
    let oob_translator = Arc::clone(&translator);
    let oob_compression = Arc::clone(&compression);
    let oob_server_writer = Arc::clone(&server_writer);
    let oob_in_play = Arc::clone(&in_play);
    let oob_handle = thread::Builder::new()
        .name("nf-bridge-oob".to_owned())
        .spawn(move || {
            while let Ok((pkt_id, pkt_payload)) = oob_rx.recv() {
                if !oob_in_play.load(Ordering::Acquire) {
                    continue;
                }
                let allowed = {
                    let mut tr = lock_or_recover(&oob_translator);
                    if tr.c2s_state != ProtocolState::Play {
                        false
                    } else {
                        if pkt_id == crate::translate::play::c2s_767::CONTAINER_CLOSE {
                            if let Some(&window_id) = pkt_payload.first() {
                                tr.containers.close_container(i32::from(window_id));
                            }
                        }
                        true
                    }
                };
                if !allowed {
                    continue;
                }
                let server_out = lock_or_recover(&oob_compression).server_out;
                let mut w = lock_or_recover(&oob_server_writer);
                if let Err(e) = write_frame(&mut *w, pkt_id, &pkt_payload, server_out) {
                    eprintln!(
                        "[nf-bridge] oob write_frame failed (packet_id=0x{pkt_id:02x} ({pkt_id})): {e}"
                    );
                    break;
                }
                let _ = w.flush();
            }
        })?;

    // C2S pump thread (Sunrise 777 / Horizon 779 -> NeoForge 767)
    let c2s_translator = Arc::clone(&translator);
    let c2s_compression = Arc::clone(&compression);
    let c2s_server_writer = Arc::clone(&server_writer);
    let c2s_client_writer = Arc::clone(&client_writer);
    let c2s_connected = Arc::clone(&connected_session);
    let c2s_clean_disconnect = Arc::clone(&clean_disconnect);
    let mut client_reader = client_stream;

    let c2s_handle = thread::spawn(move || {
        'c2s: loop {
            // Read the outer length-prefixed frame BEFORE sampling `client_in`,
            // because the S2C thread may activate SetCompression while this thread is
            // blocked waiting for `LoginAcknowledged`.
            let raw = match read_raw_frame(&mut client_reader) {
                Ok(raw) => raw,
                Err(e) => {
                    let state = lock_or_recover(&c2s_translator).c2s_state;
                    let expected_close = c2s_clean_disconnect.load(Ordering::Acquire)
                        && matches!(
                            e.kind(),
                            io::ErrorKind::UnexpectedEof
                                | io::ErrorKind::ConnectionReset
                                | io::ErrorKind::BrokenPipe
                        );
                    if !expected_close
                        && (e.kind() != io::ErrorKind::UnexpectedEof
                            || matches!(state, ProtocolState::Configuration | ProtocolState::Play))
                    {
                        eprintln!("[nf-bridge] c2s read_raw_frame failed (state={state:?}): {e}");
                    }
                    break;
                }
            };
            let threshold = lock_or_recover(&c2s_compression).client_in;
            let (packet_id, payload) = match decode_raw_frame(&raw, threshold) {
                Ok(frame) => frame,
                Err(e) => {
                    let state = lock_or_recover(&c2s_translator).c2s_state;
                    eprintln!(
                        "[nf-bridge] c2s decode_raw_frame failed (state={state:?}, raw_len={}, threshold={threshold:?}): {e}",
                        raw.len()
                    );
                    break;
                }
            };

            let reg = global_registry_snapshot();
            let step = {
                let mut tr = lock_or_recover(&c2s_translator);
                let prev = tr.c2s_state;
                match tr.translate_c2s(packet_id, &payload, &reg) {
                    Ok(actions) => {
                        let entered = if prev != ProtocolState::Play
                            && tr.c2s_state == ProtocolState::Play
                        {
                            Some((tr.session.clone(), Arc::new(tr.remap.clone())))
                        } else {
                            None
                        };
                        let left_play =
                            prev == ProtocolState::Play && tr.c2s_state != ProtocolState::Play;
                        // Acquire `c2s_client_writer` before releasing `tr` when replying directly to
                        // the client (e.g. `*:payloads` Offer echo) so the S2C thread cannot
                        // overtake it with a subsequent `FinishConfiguration` or `LoginFinished` update.
                        let guard = if !actions.reply_to_sender.is_empty() {
                            Some(lock_or_recover(&c2s_client_writer))
                        } else {
                            None
                        };
                        Ok((actions, entered, left_play, tr.c2s_state, guard))
                    }
                    Err(e) => Err((prev, e)),
                }
            };
            let (actions, entered_play, left_play, state_after, client_guard) = match step {
                Ok(ok) => ok,
                Err((prev, e)) => {
                    eprintln!(
                        "[nf-bridge] c2s translate_c2s failed (state={prev:?}, packet_id=0x{packet_id:02x} ({packet_id}), payload_len={}): {e}",
                        payload.len()
                    );
                    if prev == ProtocolState::Play {
                        continue 'c2s;
                    }
                    if let Some((disc_id, disc_payload)) =
                        encode_error_disconnect(prev, &e.to_string())
                    {
                        c2s_clean_disconnect.store(true, Ordering::Release);
                        let thr = lock_or_recover(&c2s_compression).client_out;
                        {
                            let mut w = lock_or_recover(&c2s_client_writer);
                            let _ = write_frame(&mut *w, disc_id, &disc_payload, thr);
                            let _ = w.flush();
                            let _ = w.shutdown(Shutdown::Write);
                        }
                        let _ = lock_or_recover(&c2s_server_writer).shutdown(Shutdown::Both);
                        thread::sleep(Duration::from_millis(50));
                    }
                    break 'c2s;
                }
            };

            if let Some(mut w) = client_guard {
                let client_out = lock_or_recover(&c2s_compression).client_out;
                for (rep_id, rep_payload) in actions.reply_to_sender {
                    if write_frame(&mut *w, rep_id, &rep_payload, client_out).is_err() {
                        break 'c2s;
                    }
                }
            }
            let server_out = lock_or_recover(&c2s_compression).server_out;
            let entered_info = if let Some((info, remap)) = entered_play {
                let mut w = lock_or_recover(&c2s_server_writer);
                mark_session_play(info.connection_id, info.clone(), remap);
                for (fwd_id, fwd_payload) in actions.forward {
                    if let Err(e) = write_frame(&mut *w, fwd_id, &fwd_payload, server_out) {
                        eprintln!(
                            "[nf-bridge] c2s forward write_frame failed (state={state_after:?}, packet_id=0x{fwd_id:02x} ({fwd_id})): {e}"
                        );
                        break 'c2s;
                    }
                }
                let _ = w.flush();
                drop(w);
                Some(info)
            } else {
                for (fwd_id, fwd_payload) in actions.forward {
                    let mut w = lock_or_recover(&c2s_server_writer);
                    if let Err(e) = write_frame(&mut *w, fwd_id, &fwd_payload, server_out) {
                        eprintln!(
                            "[nf-bridge] c2s forward write_frame failed (state={state_after:?}, packet_id=0x{fwd_id:02x} ({fwd_id})): {e}"
                        );
                        break 'c2s;
                    }
                }
                None
            };

            if left_play {
                mark_session_not_play(connection_id);
            }

            if let Some(upd) = actions.set_compression {
                lock_or_recover(&c2s_compression).apply(upd);
            }

            if let Some(info) = entered_info {
                let mut guard = lock_or_recover(&c2s_connected);
                if guard.is_none() {
                    *guard = Some(info.clone());
                    drop(guard);
                    let hooks = global_registry_snapshot().connect_hooks();
                    for hook in hooks {
                        hook(&info);
                    }
                }
            }
        }
        let _ = lock_or_recover(&c2s_server_writer).shutdown(Shutdown::Both);
        let _ = lock_or_recover(&c2s_client_writer).shutdown(Shutdown::Both);
    });

    // S2C pump on current thread (NeoForge 767 -> Sunrise 777 / Horizon 779)
    let mut server_reader = server_stream;
    's2c: loop {
        let raw = match read_raw_frame(&mut server_reader) {
            Ok(raw) => raw,
            Err(e) => {
                let state = lock_or_recover(&translator).s2c_state;
                let expected_close = clean_disconnect.load(Ordering::Acquire)
                    && matches!(
                        e.kind(),
                        io::ErrorKind::UnexpectedEof
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::BrokenPipe
                    );
                if !expected_close
                    && (e.kind() != io::ErrorKind::UnexpectedEof
                        || matches!(state, ProtocolState::Configuration | ProtocolState::Play))
                {
                    eprintln!("[nf-bridge] s2c read_raw_frame failed (state={state:?}): {e}");
                }
                break;
            }
        };
        let threshold = lock_or_recover(&compression).server_in;
        let (packet_id, payload) = match decode_raw_frame(&raw, threshold) {
            Ok(frame) => frame,
            Err(e) => {
                let state = lock_or_recover(&translator).s2c_state;
                eprintln!(
                    "[nf-bridge] s2c decode_raw_frame failed (state={state:?}, raw_len={}, threshold={threshold:?}): {e}",
                    raw.len()
                );
                break;
            }
        };

        let reg = global_registry_snapshot();
        let step = {
            let mut tr = lock_or_recover(&translator);
            let prev = tr.s2c_state;
            match tr.translate_s2c(packet_id, &payload, &reg) {
                Ok(a) => {
                    let lifecycle_session = if !a.lifecycle_events.is_empty() {
                        Some(tr.session.clone())
                    } else {
                        None
                    };
                    let should_refresh_remap = (prev == ProtocolState::Configuration
                        && matches!(
                            packet_id,
                            crate::translate::configuration::s2c_767::CUSTOM_PAYLOAD
                                | crate::translate::configuration::s2c_767::REGISTRY_DATA
                                | crate::translate::configuration::s2c_767::FINISH_CONFIGURATION
                        ))
                        || (prev == ProtocolState::Play
                            && tr.s2c_state == ProtocolState::Configuration);
                    let updated_remap = should_refresh_remap.then(|| Arc::new(tr.remap.clone()));
                    let left_play = prev == ProtocolState::Play
                        && tr.s2c_state == ProtocolState::Configuration;
                    Ok((a, prev, tr.s2c_state, lifecycle_session, updated_remap, left_play))
                }
                Err(e) => Err((prev, e)),
            }
        };
        let (actions, state_before, state_after, lifecycle_session, updated_remap, left_play) =
            match step {
                Ok(ok) => ok,
                Err((prev, e)) => {
                    eprintln!(
                        "[nf-bridge] s2c translate_s2c failed (state={prev:?}, packet_id=0x{packet_id:02x} ({packet_id}), payload_len={}): {e}",
                        payload.len()
                    );
                    if prev == ProtocolState::Play {
                        continue 's2c;
                    }
                    if let Some((disc_id, disc_payload)) =
                        encode_error_disconnect(prev, &e.to_string())
                    {
                        clean_disconnect.store(true, Ordering::Release);
                        let thr = lock_or_recover(&compression).client_out;
                        {
                            let mut w = lock_or_recover(&client_writer);
                            let _ = write_frame(&mut *w, disc_id, &disc_payload, thr);
                            let _ = w.flush();
                            let _ = w.shutdown(Shutdown::Write);
                        }
                        let _ = lock_or_recover(&server_writer).shutdown(Shutdown::Both);
                        thread::sleep(Duration::from_millis(50));
                    }
                    break 's2c;
                }
            };

        if let Some(new_remap) = updated_remap {
            *rw_write(&remap_snapshot) = new_remap;
        }
        if left_play {
            mark_session_not_play(connection_id);
        }

        if !actions.probed_channels.is_empty() {
            let (total, sb, cb, bi) = lock_or_recover(probed_channels_store()).record(
                &server_addr,
                &actions.probed_channels,
                MAX_PROBED_SERVERS,
                MAX_PROBED_CHANNELS_PER_SERVER,
            );
            eprintln!(
                "[nf-bridge] cached {total} probed channel(s) for {server_addr} (serverbound={sb}, clientbound={cb}, bidirectional={bi})"
            );
        }

        if !actions.reply_to_sender.is_empty() {
            let server_out = lock_or_recover(&compression).server_out;
            for (rep_id, rep_payload) in actions.reply_to_sender {
                let mut w = lock_or_recover(&server_writer);
                if let Err(e) = write_frame(&mut *w, rep_id, &rep_payload, server_out) {
                    eprintln!(
                        "[nf-bridge] s2c reply write_frame failed (state={state_after:?}, packet_id=0x{rep_id:02x} ({rep_id})): {e}"
                    );
                    break 's2c;
                }
            }
        }

        if actions.disconnect_reason.is_some() || is_server_disconnect_767(state_before, packet_id) {
            clean_disconnect.store(true, Ordering::Release);
        }

        // Hold `client_writer` across forwarding AND updating `compression` so the C2S thread
        // cannot overtake `LoginFinished` with an uncompressed `*:payloads` Query.
        if !actions.forward.is_empty() || actions.set_compression.is_some() {
            let mut w = lock_or_recover(&client_writer);
            let client_out = lock_or_recover(&compression).client_out;
            for (fwd_id, fwd_payload) in actions.forward {
                if let Err(e) = write_frame(&mut *w, fwd_id, &fwd_payload, client_out) {
                    eprintln!(
                        "[nf-bridge] s2c forward write_frame failed (state={state_after:?}, packet_id=0x{fwd_id:02x} ({fwd_id})): {e}"
                    );
                    break 's2c;
                }
            }
            if let Some(upd) = actions.set_compression {
                lock_or_recover(&compression).apply(upd);
            }
        }

        if let Some(session_info) = lifecycle_session {
            let reg_snap = global_registry_snapshot();
            for event in actions.lifecycle_events {
                let hooks = match event {
                    crate::translate::LifecycleEvent::Respawn => reg_snap.respawn_hooks(),
                    crate::translate::LifecycleEvent::StartConfiguration => {
                        reg_snap.start_configuration_hooks()
                    }
                };
                for hook in hooks {
                    hook(&session_info);
                }
            }
        }

        if actions.disconnect_reason.is_some() {
            clean_disconnect.store(true, Ordering::Release);
            {
                let mut w = lock_or_recover(&client_writer);
                let _ = w.flush();
                let _ = w.shutdown(Shutdown::Write);
            }
            let _ = lock_or_recover(&server_writer).shutdown(Shutdown::Both);
            thread::sleep(Duration::from_millis(50));
            break;
        }
    }

    unregister_active_session(connection_id);
    let _ = lock_or_recover(&client_writer).shutdown(Shutdown::Both);
    let _ = lock_or_recover(&server_writer).shutdown(Shutdown::Both);
    let _ = c2s_handle.join();
    let _ = oob_handle.join();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaves_non_nf_addresses_untouched_and_intercepts_nf_scheme() {
        assert_eq!(
            resolve_upstream_target("play.hypixel.net:25565"),
            None
        );
        assert_eq!(
            resolve_upstream_target("nf://example.org:25570"),
            Some(UpstreamTarget {
                host: "example.org".into(),
                port: 25570,
            })
        );
        assert_eq!(
            resolve_upstream_target("NF://neoforge.local"),
            Some(UpstreamTarget {
                host: "neoforge.local".into(),
                port: 25565,
            })
        );
        assert_eq!(
            rewrite_join_address("vanilla.example.com:25565"),
            "vanilla.example.com:25565"
        );
    }

    #[test]
    fn rewrites_nf_address_to_loopback_proxy_and_reuses_binding() {
        let first = rewrite_join_address("nf://127.0.0.1:25999");
        let second = rewrite_join_address("nf://127.0.0.1:25999");
        assert!(first.starts_with("127.0.0.1:"));
        assert_eq!(first, second);
    }

    #[test]
    fn end_to_end_tcp_proxy_bridges_777_client_to_767_server_with_config_reply() {
        use crate::api::{self, ChannelFlow, ChannelSpec, PayloadAction};
        use crate::wire::{self, Reader, Writer};

        let chan = "e2e_proxy_test:auth";
        api::register_config_channel(
            ChannelSpec::new(chan, "1", ChannelFlow::Bidirectional, false),
            |_session, data, reply| {
                let mut out = b"ok:".to_vec();
                out.extend_from_slice(data);
                reply.send(chan, &out);
                PayloadAction::Handled
            },
        );

        let server_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server_port = server_listener.local_addr().unwrap().port();
        let server_thread = thread::spawn(move || {
            let (mut sock, _) = server_listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();

            // 1. Expect rewritten 767 Handshake.
            let (id, hs) = wire::read_frame(&mut sock, None).unwrap();
            assert_eq!(id, 0x00);
            let mut r = Reader::new(&hs);
            assert_eq!(r.varint().unwrap(), 767);
            assert_eq!(r.string(255).unwrap(), "127.0.0.1");
            assert_eq!(r.u16().unwrap(), server_port);
            assert_eq!(r.varint().unwrap(), 2); // Login

            // 2. Expect LoginHello.
            let (id, hello) = wire::read_frame(&mut sock, None).unwrap();
            assert_eq!(id, 0x00);
            let mut r = Reader::new(&hello);
            assert_eq!(r.string(16).unwrap(), "BridgeTester");

            // 3. Send 767 LoginFinished (trailing strict_error_handling: bool).
            let mut lf = Writer::new();
            lf.bytes(&[0x11; 16]);
            lf.string("BridgeTester");
            lf.varint(0);
            lf.bool(true);
            wire::write_frame(&mut sock, 0x02, &lf.data, None).unwrap();

            // 4. Expect LoginAcknowledged (0x03).
            let (id, _ack) = wire::read_frame(&mut sock, None).unwrap();
            assert_eq!(id, 0x03);

            // 5. Send S2C custom config payload on e2e_proxy_test:auth.
            let mut cfg = Writer::new();
            cfg.string(chan);
            cfg.bytes(b"nonce42");
            wire::write_frame(&mut sock, 0x01, &cfg.data, None).unwrap();

            // 6. Expect C2S PayloadReply from the registered addon handler.
            let (id, reply_pkt) = wire::read_frame(&mut sock, None).unwrap();
            assert_eq!(id, 0x02);
            let mut r = Reader::new(&reply_pkt);
            assert_eq!(r.string(32767).unwrap(), chan);
            assert_eq!(r.rest(), b"ok:nonce42");

            // 7. Send FinishConfiguration (0x03) and wait for client ack before closing socket.
            wire::write_frame(&mut sock, 0x03, &[], None).unwrap();
            let (id, _) = wire::read_frame(&mut sock, None).unwrap();
            assert_eq!(id, 0x03);
        });

        let proxy_addr = spawn_proxy_for_target(
            UpstreamTarget::parse(&format!("127.0.0.1:{server_port}")).unwrap(),
            TargetKind::Sunrise777,
        )
        .unwrap();
        let mut client = TcpStream::connect(&proxy_addr).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();

        // Client sends 777 Handshake.
        let mut hs = Writer::new();
        hs.varint(777);
        hs.string("127.0.0.1");
        hs.u16(25565);
        hs.varint(2);
        wire::write_frame(&mut client, 0x00, &hs.data, None).unwrap();

        // Client sends LoginHello.
        let mut hello = Writer::new();
        hello.string("BridgeTester");
        hello.bytes(&[0x11; 16]);
        wire::write_frame(&mut client, 0x00, &hello.data, None).unwrap();

        // Client receives translated 777 LoginFinished (trailing u128 session = 0).
        let (id, lf) = wire::read_frame(&mut client, None).unwrap();
        assert_eq!(id, 0x02);
        let mut r = Reader::new(&lf);
        assert_eq!(r.bytes(16).unwrap(), &[0x11; 16]);
        assert_eq!(r.string(16).unwrap(), "BridgeTester");
        assert_eq!(r.varint().unwrap(), 0);
        assert_eq!(r.bytes(16).unwrap(), &[0u8; 16]);

        // Client sends LoginAcknowledged.
        wire::write_frame(&mut client, 0x03, &[], None).unwrap();

        // Proxy sends proactive sunrise:payloads Query and sunrise:menu_extra Query; client answers Offer.
        let (id, _q) = wire::read_frame(&mut client, None).unwrap();
        assert_eq!(id, 0x01);
        let (id, _mq) = wire::read_frame(&mut client, None).unwrap();
        assert_eq!(id, 0x01);
        let mut offer = Writer::new();
        offer.string("sunrise:payloads");
        offer.bytes(&[0x01, 0x01, 0x00]); // Offer, RAW_PROTOCOL=1, 0 entries
        wire::write_frame(&mut client, 0x02, &offer.data, None).unwrap();

        // Client receives echoed Offer (0x01), then FinishConfiguration (0x03).
        let (id, _o) = wire::read_frame(&mut client, None).unwrap();
        assert_eq!(id, 0x01);
        let (id, _fin) = wire::read_frame(&mut client, None).unwrap();
        assert_eq!(id, 0x03);
        wire::write_frame(&mut client, 0x03, &[], None).unwrap();

        drop(client);
        server_thread.join().unwrap();
    }

    #[test]
    fn end_to_end_tcp_proxy_handles_compression_activated_before_login_acknowledged() {
        use crate::wire::{self, Reader, Writer};

        let server_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server_port = server_listener.local_addr().unwrap().port();
        let server_thread = thread::spawn(move || {
            let (mut sock, _) = server_listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();

            let (id, _) = wire::read_frame(&mut sock, None).unwrap();
            assert_eq!(id, 0x00); // Handshake
            let (id, _) = wire::read_frame(&mut sock, None).unwrap();
            assert_eq!(id, 0x00); // LoginHello

            // Enable compression (threshold 256) before LoginFinished, like NeoForge/vanilla.
            let mut comp = Writer::new();
            comp.varint(256);
            wire::write_frame(&mut sock, 0x03, &comp.data, None).unwrap();

            let mut lf = Writer::new();
            lf.bytes(&[0x22; 16]);
            lf.string("CompTester");
            lf.varint(0);
            lf.bool(true);
            wire::write_frame(&mut sock, 0x02, &lf.data, Some(256)).unwrap();

            // Expect compressed LoginAcknowledged (0x03).
            let (id, ack) = wire::read_frame(&mut sock, Some(256)).unwrap();
            assert_eq!(id, 0x03);
            assert!(ack.is_empty());

            // Send compressed FinishConfiguration (0x03) and wait for client ack before closing socket.
            wire::write_frame(&mut sock, 0x03, &[], Some(256)).unwrap();
            let (id, _) = wire::read_frame(&mut sock, Some(256)).unwrap();
            assert_eq!(id, 0x03);
        });

        let proxy_addr = spawn_proxy_for_target(
            UpstreamTarget::parse(&format!("127.0.0.1:{server_port}")).unwrap(),
            TargetKind::Sunrise777,
        )
        .unwrap();
        let mut client = TcpStream::connect(&proxy_addr).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();

        let mut hs = Writer::new();
        hs.varint(777);
        hs.string("127.0.0.1");
        hs.u16(25565);
        hs.varint(2);
        wire::write_frame(&mut client, 0x00, &hs.data, None).unwrap();

        let mut hello = Writer::new();
        hello.string("CompTester");
        hello.bytes(&[0x22; 16]);
        wire::write_frame(&mut client, 0x00, &hello.data, None).unwrap();

        let (id, comp) = wire::read_frame(&mut client, None).unwrap();
        assert_eq!(id, 0x03);
        let mut r = Reader::new(&comp);
        assert_eq!(r.varint().unwrap(), 256);

        let (id, _lf) = wire::read_frame(&mut client, Some(256)).unwrap();
        assert_eq!(id, 0x02);

        // Client now sends compressed LoginAcknowledged.
        wire::write_frame(&mut client, 0x03, &[], Some(256)).unwrap();

        // Proxy sends proactive sunrise:payloads Query and sunrise:menu_extra Query; client answers Offer.
        let (id, _q) = wire::read_frame(&mut client, Some(256)).unwrap();
        assert_eq!(id, 0x01);
        let (id, _mq) = wire::read_frame(&mut client, Some(256)).unwrap();
        assert_eq!(id, 0x01);
        let mut offer = Writer::new();
        offer.string("sunrise:payloads");
        offer.bytes(&[0x01, 0x01, 0x00]);
        wire::write_frame(&mut client, 0x02, &offer.data, Some(256)).unwrap();

        let (id, _o) = wire::read_frame(&mut client, Some(256)).unwrap();
        assert_eq!(id, 0x01);
        let (id, _fin) = wire::read_frame(&mut client, Some(256)).unwrap();
        assert_eq!(id, 0x03);
        wire::write_frame(&mut client, 0x03, &[], Some(256)).unwrap();

        drop(client);
        server_thread.join().unwrap();
    }

    #[test]
    fn merge_probed_channels_updates_existing_flow_and_version() {
        use crate::api::ChannelFlow;

        let mut cache = vec![ChannelSpec::new(
            "create:toolbox_dispose_all",
            "1",
            ChannelFlow::Bidirectional,
            true,
        )];

        let refined = vec![
            ChannelSpec::new(
                "create:toolbox_dispose_all",
                "6.0.10",
                ChannelFlow::Serverbound,
                true,
            ),
            ChannelSpec::new(
                "sable:stop_tracking_sub_level",
                "1",
                ChannelFlow::Clientbound,
                true,
            ),
        ];

        merge_probed_channels(&mut cache, &refined);

        assert_eq!(cache.len(), 2);
        assert_eq!(cache[0].id, "create:toolbox_dispose_all");
        assert_eq!(cache[0].version, "6.0.10");
        assert_eq!(cache[0].flow, ChannelFlow::Serverbound);
        assert_eq!(cache[1].id, "sable:stop_tracking_sub_level");
        assert_eq!(cache[1].flow, ChannelFlow::Clientbound);
    }

    #[test]
    fn probed_channel_store_bounds_servers_and_channels_per_server() {
        diag::reset_key("probed_channels_cap", "srv-a:25565");
        let mut store = ProbedChannelStore::default();
        let mk = |id: &str, ver: &str| ChannelSpec::new(id, ver, ChannelFlow::Bidirectional, true);

        // Per-server cap allows updates to existing IDs while rejecting excess new IDs.
        let (total, _, _, bi) = store.record(
            "srv-a:25565",
            &[mk("mod:a", "1"), mk("mod:b", "1"), mk("mod:c", "1")],
            2,
            2,
        );
        assert_eq!((total, bi), (2, 2));
        assert!(diag::count("probed_channels_cap", "srv-a:25565") >= 1);
        let (total_u, _, _, _) = store.record("srv-a:25565", &[mk("mod:a", "2")], 2, 2);
        assert_eq!(total_u, 2);
        assert_eq!(store.get("srv-a:25565")[0].version, "2");

        // Touching srv-a keeps it alive while srv-b is evicted when srv-c arrives.
        let _ = store.record("srv-b:25565", &[mk("mod:x", "1")], 2, 2);
        assert_eq!(store.get("srv-a:25565").len(), 2);
        let _ = store.record("srv-c:25565", &[mk("mod:y", "1")], 2, 2);
        assert!(store.get("srv-b:25565").is_empty());
        assert_eq!(store.get("srv-a:25565").len(), 2);
        assert_eq!(store.get("srv-c:25565").len(), 1);
    }

    #[test]
    fn end_to_end_tcp_proxy_mirrors_sunrise_payloads_and_orders_finish_configuration() {
        use crate::translate::configuration::SUNRISE_PAYLOADS_CHANNEL;
        use crate::wire::{self, Reader, Writer};

        let server_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server_port = server_listener.local_addr().unwrap().port();
        let server_thread = thread::spawn(move || {
            let (mut sock, _) = server_listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();

            // 1. Handshake + LoginHello
            let (id, _) = wire::read_frame(&mut sock, None).unwrap();
            assert_eq!(id, 0x00);
            let (id, _) = wire::read_frame(&mut sock, None).unwrap();
            assert_eq!(id, 0x00);

            // 2. Send 767 LoginFinished
            let mut lf = Writer::new();
            lf.bytes(&[0x33; 16]);
            lf.string("PayloadTester");
            lf.varint(0);
            lf.bool(true);
            wire::write_frame(&mut sock, 0x02, &lf.data, None).unwrap();

            // 3. Expect LoginAcknowledged (0x03)
            let (id, _) = wire::read_frame(&mut sock, None).unwrap();
            assert_eq!(id, 0x03);

            // 4. Send FinishConfiguration immediately (before client completes sunrise:payloads).
            // Give the client thread a tiny moment to send its Query first so FinishConfiguration
            // exercises the hold-and-release path.
            thread::sleep(Duration::from_millis(50));
            wire::write_frame(&mut sock, 0x03, &[], None).unwrap();

            // 5. Server must NEVER receive sunrise:payloads; next packet from client is FinishConfiguration ack (0x03).
            let (id, _) = wire::read_frame(&mut sock, None).unwrap();
            assert_eq!(id, 0x03);
        });

        let proxy_addr = spawn_proxy_for_target(
            UpstreamTarget::parse(&format!("127.0.0.1:{server_port}")).unwrap(),
            TargetKind::Sunrise777,
        )
        .unwrap();
        let mut client = TcpStream::connect(&proxy_addr).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();

        let mut hs = Writer::new();
        hs.varint(777);
        hs.string("127.0.0.1");
        hs.u16(25565);
        hs.varint(2);
        wire::write_frame(&mut client, 0x00, &hs.data, None).unwrap();

        let mut hello = Writer::new();
        hello.string("PayloadTester");
        hello.bytes(&[0x33; 16]);
        wire::write_frame(&mut client, 0x00, &hello.data, None).unwrap();

        let (id, _) = wire::read_frame(&mut client, None).unwrap();
        assert_eq!(id, 0x02); // LoginFinished

        wire::write_frame(&mut client, 0x03, &[], None).unwrap(); // LoginAcknowledged

        // Proxy proactively sends server-initiated sunrise:payloads Query ([0x00, 0x01])
        // immediately upon entering Configuration (Sunrise 26.3 never speaks first).
        let (id, q_reply) = wire::read_frame(&mut client, None).unwrap();
        assert_eq!(id, 0x01);
        let mut qr = Reader::new(&q_reply);
        assert_eq!(qr.string(256).unwrap(), SUNRISE_PAYLOADS_CHANNEL);
        assert_eq!(qr.rest(), &[0x00, 0x01]);
        let (id, mq_reply) = wire::read_frame(&mut client, None).unwrap();
        assert_eq!(id, 0x01);
        let mut mqr = Reader::new(&mq_reply);
        assert_eq!(mqr.string(256).unwrap(), crate::translate::configuration::SUNRISE_MENU_EXTRA_CHANNEL);
        assert_eq!(mqr.rest(), &[0x00, crate::translate::configuration::SUNRISE_MENU_EXTRA_REVISION]);

        // Sleep briefly so server's FinishConfiguration arrives while Offer is still pending.
        thread::sleep(Duration::from_millis(100));

        // Client sends Offer with a required Play payload.
        let mut offer_body = Writer::new();
        offer_body.u8(1); // Control::Offer
        offer_body.u8(1); // RAW_PROTOCOL
        offer_body.varint(1);
        offer_body.u8(1); // Phase::Play
        offer_body.string("geckolib:block_entity_anim_trigger");
        offer_body.u8(0); // Flow::ToClient
        offer_body.string("1+payload-schema.64ddc052391554bd");
        offer_body.bool(false);
        let mut offer_pkt = Writer::new();
        offer_pkt.string(SUNRISE_PAYLOADS_CHANNEL);
        offer_pkt.bytes(&offer_body.data);
        wire::write_frame(&mut client, 0x02, &offer_pkt.data, None).unwrap();

        // Client must receive echoed Offer BEFORE FinishConfiguration.
        let (id, o_reply) = wire::read_frame(&mut client, None).unwrap();
        assert_eq!(id, 0x01);
        let mut or = Reader::new(&o_reply);
        assert_eq!(or.string(256).unwrap(), SUNRISE_PAYLOADS_CHANNEL);
        assert_eq!(or.rest(), offer_body.data.as_slice());

        let (id, _fin) = wire::read_frame(&mut client, None).unwrap();
        assert_eq!(id, 0x03); // FinishConfiguration

        // Client acknowledges FinishConfiguration.
        wire::write_frame(&mut client, 0x03, &[], None).unwrap();

        drop(client);
        server_thread.join().unwrap();
    }

    #[test]
    fn lock_or_recover_survives_poisoned_mutex() {
        let mutex = Arc::new(Mutex::new(42i32));
        let poisoned = Arc::clone(&mutex);
        let _ = thread::spawn(move || {
            let mut guard = poisoned.lock().unwrap();
            *guard = 99;
            panic!("intentional poison");
        })
        .join();
        assert!(mutex.is_poisoned());
        assert_eq!(*lock_or_recover(&mutex), 99);
    }

    #[test]
    fn encode_error_disconnect_formats_login_json_and_config_nbt() {
        use crate::wire::{read_nbt_value, Reader};

        let (login_id, login_body) =
            encode_error_disconnect(ProtocolState::Login, "bad \"pkt\" \\ line\nbreak").unwrap();
        assert_eq!(login_id, crate::translate::login::s2c::DISCONNECT);
        let mut r = Reader::new(&login_body);
        let json = r.string(32767).unwrap();
        assert_eq!(
            json,
            r#"{"text":"Bridge translation error: bad \"pkt\" \\ line\nbreak"}"#
        );
        assert_eq!(r.remaining(), 0);

        let (cfg_id, cfg_body) =
            encode_error_disconnect(ProtocolState::Configuration, "bad registry").unwrap();
        assert_eq!(cfg_id, crate::translate::configuration::s2c_777::DISCONNECT);
        let mut r = Reader::new(&cfg_body);
        let val = read_nbt_value(&mut r).unwrap();
        assert_eq!(
            val.to_plain_text(),
            "Bridge translation error: bad registry"
        );
        assert_eq!(r.remaining(), 0);

        assert_eq!(encode_error_disconnect(ProtocolState::Play, "ignored"), None);
        assert_eq!(
            encode_error_disconnect(ProtocolState::Handshake, "ignored"),
            None
        );
        assert_eq!(
            encode_error_disconnect(ProtocolState::Status, "ignored"),
            None
        );
    }

    #[test]
    fn a_play_packet_that_cannot_be_translated_is_dropped_and_the_session_goes_on() {
        use crate::translate::play;
        use crate::wire::{self, Writer};

        let server_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server_port = server_listener.local_addr().unwrap().port();
        let server_thread = thread::spawn(move || {
            let (mut sock, _) = server_listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            for expected in [0x00, 0x00] {
                assert_eq!(wire::read_frame(&mut sock, None).unwrap().0, expected);
            }
            let mut lf = Writer::new();
            lf.bytes(&[0x44; 16]);
            lf.string("DropTester");
            lf.varint(0);
            lf.bool(true);
            wire::write_frame(&mut sock, 0x02, &lf.data, None).unwrap();
            assert_eq!(wire::read_frame(&mut sock, None).unwrap().0, 0x03);
            wire::write_frame(&mut sock, 0x03, &[], None).unwrap();
            assert_eq!(wire::read_frame(&mut sock, None).unwrap().0, 0x03);

            // Both sides are in Play. A cut-off TeleportEntity, then a KeepAlive.
            wire::write_frame(&mut sock, play::s2c_767::TELEPORT_ENTITY, &[1], None).unwrap();
            wire::write_frame(&mut sock, play::s2c_767::KEEP_ALIVE, &[7; 8], None).unwrap();

            // The client's cut-off MovePlayerPos never arrives, but its KeepAlive does.
            let (id, payload) = wire::read_frame(&mut sock, None).unwrap();
            assert_eq!(id, play::c2s_767::KEEP_ALIVE);
            assert_eq!(payload, vec![7; 8]);
        });

        let proxy_addr = spawn_proxy_for_target(
            UpstreamTarget::parse(&format!("127.0.0.1:{server_port}")).unwrap(),
            TargetKind::Sunrise777,
        )
        .unwrap();
        let mut client = TcpStream::connect(proxy_addr).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut hs = Writer::new();
        hs.varint(777);
        hs.string("127.0.0.1");
        hs.u16(25565);
        hs.varint(2);
        wire::write_frame(&mut client, 0x00, &hs.data, None).unwrap();
        let mut hello = Writer::new();
        hello.string("DropTester");
        hello.bytes(&[0x44; 16]);
        wire::write_frame(&mut client, 0x00, &hello.data, None).unwrap();
        assert_eq!(wire::read_frame(&mut client, None).unwrap().0, 0x02);
        wire::write_frame(&mut client, 0x03, &[], None).unwrap();
        assert_eq!(wire::read_frame(&mut client, None).unwrap().0, 0x01); // sunrise:payloads Query
        assert_eq!(wire::read_frame(&mut client, None).unwrap().0, 0x01); // sunrise:menu_extra Query
        let mut offer = Writer::new();
        offer.string("sunrise:payloads");
        offer.bytes(&[0x01, 0x01, 0x00]);
        wire::write_frame(&mut client, 0x02, &offer.data, None).unwrap();
        assert_eq!(wire::read_frame(&mut client, None).unwrap().0, 0x01); // Offer
        assert_eq!(wire::read_frame(&mut client, None).unwrap().0, 0x03); // Finish
        wire::write_frame(&mut client, 0x03, &[], None).unwrap();

        let (id, payload) = wire::read_frame(&mut client, None).unwrap();
        assert_eq!(id, play::s2c_777::KEEP_ALIVE);
        assert_eq!(payload, vec![7; 8]);
        wire::write_frame(&mut client, play::c2s_777::MOVE_PLAYER_POS, &[1], None).unwrap();
        wire::write_frame(&mut client, play::c2s_777::KEEP_ALIVE, &[7; 8], None).unwrap();
        drop(client);
        server_thread.join().unwrap();
    }

    #[test]
    fn end_to_end_tcp_proxy_splits_set_slot_cursor_and_player_inventory() {
        use crate::translate::containers::{S2C_777_SET_CURSOR_ITEM, S2C_777_SET_PLAYER_INVENTORY};
        use crate::translate::play;
        use crate::wire::{self, Reader, Writer};

        let server_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server_port = server_listener.local_addr().unwrap().port();
        let server_thread = thread::spawn(move || {
            let (mut sock, _) = server_listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            for expected in [0x00, 0x00] {
                assert_eq!(wire::read_frame(&mut sock, None).unwrap().0, expected);
            }
            let mut lf = Writer::new();
            lf.bytes(&[0x55; 16]);
            lf.string("SlotTester");
            lf.varint(0);
            lf.bool(true);
            wire::write_frame(&mut sock, 0x02, &lf.data, None).unwrap();
            assert_eq!(wire::read_frame(&mut sock, None).unwrap().0, 0x03);
            wire::write_frame(&mut sock, 0x03, &[], None).unwrap();
            assert_eq!(wire::read_frame(&mut sock, None).unwrap().0, 0x03);

            // Play 0x15 window_id = -1 (cursor item) -> 777 SET_CURSOR_ITEM (98).
            let mut cursor = Writer::new();
            cursor.i8(-1);
            cursor.varint(4);
            cursor.i16(-1);
            cursor.varint(3); // count
            cursor.varint(10); // item_id
            cursor.varint(0);
            cursor.varint(0);
            wire::write_frame(&mut sock, play::s2c_767::CONTAINER_SET_SLOT, &cursor.data, None)
                .unwrap();

            // Play 0x15 window_id = -2 (player inventory) -> 777 SET_PLAYER_INVENTORY (110).
            let mut inv = Writer::new();
            inv.i8(-2);
            inv.varint(5);
            inv.i16(7);
            inv.varint(12); // count
            inv.varint(10); // item_id
            inv.varint(0);
            inv.varint(0);
            wire::write_frame(&mut sock, play::s2c_767::CONTAINER_SET_SLOT, &inv.data, None)
                .unwrap();
        });

        let proxy_addr = spawn_proxy_for_target(
            UpstreamTarget::parse(&format!("127.0.0.1:{server_port}")).unwrap(),
            TargetKind::Sunrise777,
        )
        .unwrap();
        let mut client = TcpStream::connect(proxy_addr).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut hs = Writer::new();
        hs.varint(777);
        hs.string("127.0.0.1");
        hs.u16(25565);
        hs.varint(2);
        wire::write_frame(&mut client, 0x00, &hs.data, None).unwrap();
        let mut hello = Writer::new();
        hello.string("SlotTester");
        hello.bytes(&[0x55; 16]);
        wire::write_frame(&mut client, 0x00, &hello.data, None).unwrap();
        assert_eq!(wire::read_frame(&mut client, None).unwrap().0, 0x02);
        wire::write_frame(&mut client, 0x03, &[], None).unwrap();
        assert_eq!(wire::read_frame(&mut client, None).unwrap().0, 0x01); // sunrise:payloads Query
        assert_eq!(wire::read_frame(&mut client, None).unwrap().0, 0x01); // sunrise:menu_extra Query
        let mut offer = Writer::new();
        offer.string("sunrise:payloads");
        offer.bytes(&[0x01, 0x01, 0x00]);
        wire::write_frame(&mut client, 0x02, &offer.data, None).unwrap();
        assert_eq!(wire::read_frame(&mut client, None).unwrap().0, 0x01); // Offer
        assert_eq!(wire::read_frame(&mut client, None).unwrap().0, 0x03); // Finish
        wire::write_frame(&mut client, 0x03, &[], None).unwrap();

        let (cid, cpayload) = wire::read_frame(&mut client, None).unwrap();
        assert_eq!(cid, S2C_777_SET_CURSOR_ITEM);
        let mut cr = Reader::new(&cpayload);
        assert_eq!(cr.varint().unwrap(), 3);
        assert_eq!(cr.varint().unwrap(), 10);

        let (iid, ipayload) = wire::read_frame(&mut client, None).unwrap();
        assert_eq!(iid, S2C_777_SET_PLAYER_INVENTORY);
        let mut ir = Reader::new(&ipayload);
        assert_eq!(ir.varint().unwrap(), 7);
        assert_eq!(ir.varint().unwrap(), 12);
        assert_eq!(ir.varint().unwrap(), 10);

        drop(client);
        server_thread.join().unwrap();
    }

    #[test]
    fn lifecycle_hooks_can_register_channels_without_deadlocking_over_loopback() {
        use crate::translate::play;
        use crate::wire::{self, Writer};
        use std::sync::atomic::{AtomicUsize, Ordering};

        const PLAYER: &str = "LockFreeHookTester";
        let on_connect = Arc::new(AtomicUsize::new(0));
        let on_respawn = Arc::new(AtomicUsize::new(0));
        let on_reconfig = Arc::new(AtomicUsize::new(0));
        let on_disconnect = Arc::new(AtomicUsize::new(0));

        let c_cnt = Arc::clone(&on_connect);
        let r_cnt = Arc::clone(&on_respawn);
        let s_cnt = Arc::clone(&on_reconfig);
        let d_cnt = Arc::clone(&on_disconnect);

        let reg_chan = |tag: &'static str| {
            crate::api::register_play_channel(
                ChannelSpec::new(
                    format!("locktest:{tag}"),
                    "1",
                    ChannelFlow::Bidirectional,
                    true,
                ),
                |_, _, _| crate::api::PayloadAction::Handled,
            );
        };

        let mut hooks = crate::api::SessionLifecycleHooks::default();
        hooks.on_connect = Some(Arc::new(move |s| {
            if s.player_name == PLAYER {
                reg_chan("connect");
                c_cnt.fetch_add(1, Ordering::SeqCst);
            }
        }));
        hooks.on_respawn = Some(Arc::new(move |s| {
            if s.player_name == PLAYER {
                reg_chan("respawn");
                r_cnt.fetch_add(1, Ordering::SeqCst);
            }
        }));
        hooks.on_start_configuration = Some(Arc::new(move |s| {
            if s.player_name == PLAYER {
                reg_chan("reconfig");
                s_cnt.fetch_add(1, Ordering::SeqCst);
            }
        }));
        hooks.on_disconnect = Some(Arc::new(move |s| {
            if s.player_name == PLAYER {
                reg_chan("disconnect");
                d_cnt.fetch_add(1, Ordering::SeqCst);
            }
        }));
        crate::api::register_session_lifecycle_hooks(hooks);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server_port = listener.local_addr().unwrap().port();
        let server_thread = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let _ = wire::read_frame(&mut sock, None).unwrap(); // Handshake
            let _ = wire::read_frame(&mut sock, None).unwrap(); // Hello
            let mut login_ok = Writer::new();
            login_ok.bytes(&[0x42; 16]);
            login_ok.string(PLAYER);
            login_ok.varint(0);
            login_ok.bool(false);
            wire::write_frame(&mut sock, 0x02, &login_ok.data, None).unwrap();
            let _ = wire::read_frame(&mut sock, None).unwrap(); // LoginAck
            wire::write_frame(&mut sock, 0x03, &[], None).unwrap(); // FinishConfiguration
            let _ = wire::read_frame(&mut sock, None).unwrap(); // FinishConfiguration Ack

            // Send RESPAWN in Play.
            let mut respawn = Writer::new();
            respawn.varint(0); // dim_type
            respawn.string("minecraft:overworld");
            respawn.i64(0); // seed
            respawn.u8(0); // game_type
            respawn.i8(-1); // prev_game_type
            respawn.bool(false); // is_debug
            respawn.bool(false); // is_flat
            respawn.bool(false); // has_death
            respawn.varint(0); // portal_cooldown
            respawn.u8(0); // data_to_keep
            wire::write_frame(&mut sock, play::s2c_767::RESPAWN, &respawn.data, None).unwrap();

            // Send START_CONFIGURATION in Play.
            wire::write_frame(&mut sock, play::s2c_767::START_CONFIGURATION, &[], None).unwrap();
            thread::sleep(Duration::from_millis(50));
        });

        let proxy_addr = spawn_proxy_for_target(
            UpstreamTarget::parse(&format!("127.0.0.1:{server_port}")).unwrap(),
            TargetKind::Sunrise777,
        )
        .unwrap();
        let mut client = TcpStream::connect(proxy_addr).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut hs = Writer::new();
        hs.varint(777);
        hs.string("127.0.0.1");
        hs.u16(25565);
        hs.varint(2);
        wire::write_frame(&mut client, 0x00, &hs.data, None).unwrap();
        let mut hello = Writer::new();
        hello.string(PLAYER);
        hello.bytes(&[0x42; 16]);
        wire::write_frame(&mut client, 0x00, &hello.data, None).unwrap();
        assert_eq!(wire::read_frame(&mut client, None).unwrap().0, 0x02); // LoginSuccess
        wire::write_frame(&mut client, 0x03, &[], None).unwrap(); // LoginAck
        assert_eq!(wire::read_frame(&mut client, None).unwrap().0, 0x01); // sunrise:payloads Query
        assert_eq!(wire::read_frame(&mut client, None).unwrap().0, 0x01); // sunrise:menu_extra Query
        let mut offer = Writer::new();
        offer.string("sunrise:payloads");
        offer.bytes(&[0x01, 0x01, 0x00]);
        wire::write_frame(&mut client, 0x02, &offer.data, None).unwrap();
        assert_eq!(wire::read_frame(&mut client, None).unwrap().0, 0x01); // Offer
        assert_eq!(wire::read_frame(&mut client, None).unwrap().0, 0x03); // Finish
        wire::write_frame(&mut client, 0x03, &[], None).unwrap(); // FinishAck -> enters Play

        assert_eq!(wire::read_frame(&mut client, None).unwrap().0, play::s2c_777::RESPAWN);
        assert_eq!(
            wire::read_frame(&mut client, None).unwrap().0,
            play::s2c_777::START_CONFIGURATION
        );
        // Drain the two proactive reconfiguration queries.
        assert_eq!(wire::read_frame(&mut client, None).unwrap().0, 0x01);
        assert_eq!(wire::read_frame(&mut client, None).unwrap().0, 0x01);
        drop(client);
        server_thread.join().unwrap();

        // Wait briefly for DisconnectGuard::drop on the proxy connection thread.
        for _ in 0..50 {
            if on_disconnect.load(Ordering::SeqCst) >= 1 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }

        assert_eq!(on_connect.load(Ordering::SeqCst), 1);
        assert_eq!(on_respawn.load(Ordering::SeqCst), 1);
        assert_eq!(on_reconfig.load(Ordering::SeqCst), 1);
        assert_eq!(on_disconnect.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn end_to_end_tcp_proxy_horizon_779_split_compression_and_explode() {
        use crate::translate::{audio_fx, login, play};
        use crate::wire::{self, Reader, Writer};

        // 1. Status ping rewrites protocol 767 -> 779.
        let status_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let status_port = status_listener.local_addr().unwrap().port();
        let status_server = thread::spawn(move || {
            let (mut sock, _) = status_listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let (id, hs) = wire::read_frame(&mut sock, None).unwrap();
            assert_eq!(id, 0x00);
            assert_eq!(Reader::new(&hs).varint().unwrap(), 767);
            assert_eq!(wire::read_frame(&mut sock, None).unwrap().0, 0x00);
            let mut resp = Writer::new();
            resp.string(r#"{"version":{"name":"NeoForge 1.21.1","protocol":767}}"#);
            wire::write_frame(&mut sock, 0x00, &resp.data, None).unwrap();
        });
        let status_proxy = spawn_proxy_for_target(
            UpstreamTarget::parse(&format!("127.0.0.1:{status_port}")).unwrap(),
            TargetKind::Horizon779,
        )
        .unwrap();
        let mut sc = TcpStream::connect(&status_proxy).unwrap();
        sc.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut shs = Writer::new();
        shs.varint(779);
        shs.string("127.0.0.1");
        shs.u16(25565);
        shs.varint(1); // status
        wire::write_frame(&mut sc, 0x00, &shs.data, None).unwrap();
        wire::write_frame(&mut sc, 0x00, &[], None).unwrap();
        let (sid, spayload) = wire::read_frame(&mut sc, None).unwrap();
        assert_eq!(sid, 0x00);
        assert!(Reader::new(&spayload)
            .string(4096)
            .unwrap()
            .contains("\"protocol\":779"));
        drop(sc);
        status_server.join().unwrap();

        // 2. Full Login (split compression) -> Configuration (horizon:payloads) -> Play (Login + Explode + AddEntityMotion).
        let server_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server_port = server_listener.local_addr().unwrap().port();
        let server_thread = thread::spawn(move || {
            let (mut sock, _) = server_listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();

            let (id, hs) = wire::read_frame(&mut sock, None).unwrap();
            assert_eq!(id, 0x00);
            assert_eq!(Reader::new(&hs).varint().unwrap(), 767);
            assert_eq!(wire::read_frame(&mut sock, None).unwrap().0, 0x00); // Hello

            // NeoForge activates compression immediately upon SetupCompression (threshold 256).
            let mut comp = Writer::new();
            comp.varint(256);
            wire::write_frame(&mut sock, 0x03, &comp.data, None).unwrap();

            // Server sends LoginFinished compressed.
            let mut lf = Writer::new();
            lf.bytes(&[0x77; 16]);
            lf.string("HorizonTester");
            lf.varint(0);
            lf.bool(true);
            wire::write_frame(&mut sock, 0x02, &lf.data, Some(256)).unwrap();

            // Expect server-compressed LoginAcknowledged.
            assert_eq!(wire::read_frame(&mut sock, Some(256)).unwrap().0, 0x03);
            wire::write_frame(&mut sock, 0x03, &[], Some(256)).unwrap(); // FinishConfiguration
            assert_eq!(wire::read_frame(&mut sock, Some(256)).unwrap().0, 0x03); // FinishAck

            // Send Play Login (entity_id = 42).
            let mut lw = Writer::new();
            lw.i32(42);
            lw.bool(false);
            lw.varint(1);
            lw.string("minecraft:overworld");
            lw.varint(20);
            lw.varint(10);
            lw.varint(10);
            lw.bool(false);
            lw.bool(true);
            lw.bool(false);
            lw.varint(0);
            lw.string("minecraft:overworld");
            lw.i64(0);
            lw.u8(0);
            lw.i8(-1);
            lw.bool(false);
            lw.bool(false);
            lw.bool(false);
            lw.varint(0);
            lw.bool(false);
            wire::write_frame(&mut sock, play::s2c_767::LOGIN, &lw.data, Some(256)).unwrap();

            // Send Play Explode with non-zero knockback.
            let mut ew = Writer::new();
            ew.f64(1.0);
            ew.f64(64.0);
            ew.f64(2.0);
            ew.f32(3.0);
            ew.varint(0);
            ew.f32(0.5);
            ew.f32(0.75);
            ew.f32(-0.5);
            ew.varint(0); // KEEP
            ew.varint(22); // explosion
            ew.varint(21); // explosion_emitter
            ew.varint(0);
            ew.string("minecraft:entity.generic.explode");
            ew.bool(false);
            wire::write_frame(&mut sock, audio_fx::ids_767::EXPLODE, &ew.data, Some(256)).unwrap();
            thread::sleep(Duration::from_millis(50));
        });

        let proxy_addr = spawn_proxy_for_target(
            UpstreamTarget::parse(&format!("127.0.0.1:{server_port}")).unwrap(),
            TargetKind::Horizon779,
        )
        .unwrap();
        let mut client = TcpStream::connect(&proxy_addr).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();

        let mut hs = Writer::new();
        hs.varint(779);
        hs.string("127.0.0.1");
        hs.u16(25565);
        hs.varint(2);
        wire::write_frame(&mut client, 0x00, &hs.data, None).unwrap();

        let mut hello = Writer::new();
        hello.string("HorizonTester");
        hello.bytes(&[0x77; 16]);
        wire::write_frame(&mut client, 0x00, &hello.data, None).unwrap();

        // SetupCompression arrives uncompressed; Horizon does NOT enable compression yet!
        let (cid, cp) = wire::read_frame(&mut client, None).unwrap();
        assert_eq!(cid, 0x03);
        assert_eq!(Reader::new(&cp).varint().unwrap(), 256);

        // LoginFinished also arrives uncompressed with trailing options = OPTION_COMPRESSION (2)!
        let (lf_id, lf_payload) = wire::read_frame(&mut client, None).unwrap();
        assert_eq!(lf_id, 0x02);
        let mut lfr = Reader::new(&lf_payload);
        assert_eq!(lfr.bytes(16).unwrap(), &[0x77; 16]);
        assert_eq!(lfr.string(16).unwrap(), "HorizonTester");
        assert_eq!(lfr.varint().unwrap(), 0);
        assert_eq!(lfr.uuid().unwrap(), 0u128);
        assert_eq!(lfr.u8().unwrap(), login::OPTION_COMPRESSION);
        assert_eq!(lfr.remaining(), 0);

        // Horizon now enables inbound compression, sends LoginAcknowledged UNCOMPRESSED,
        // and then enables outbound compression.
        wire::write_frame(&mut client, 0x03, &[], None).unwrap();

        // Proactive horizon:payloads and horizon:menu_extra queries arrive COMPRESSED.
        let (q_id, q_payload) = wire::read_frame(&mut client, Some(256)).unwrap();
        assert_eq!(q_id, 0x01);
        assert_eq!(
            Reader::new(&q_payload).string(64).unwrap(),
            "horizon:payloads"
        );
        let (mq_id, mq_payload) = wire::read_frame(&mut client, Some(256)).unwrap();
        assert_eq!(mq_id, 0x01);
        assert_eq!(
            Reader::new(&mq_payload).string(64).unwrap(),
            "horizon:menu_extra"
        );

        let mut offer = Writer::new();
        offer.string("horizon:payloads");
        offer.bytes(&[0x01, 0x01, 0x00]);
        wire::write_frame(&mut client, 0x02, &offer.data, Some(256)).unwrap();

        assert_eq!(wire::read_frame(&mut client, Some(256)).unwrap().0, 0x01); // echoed Offer
        assert_eq!(wire::read_frame(&mut client, Some(256)).unwrap().0, 0x03); // FinishConfiguration
        wire::write_frame(&mut client, 0x03, &[], Some(256)).unwrap(); // FinishAck

        // Play Login arrives as ID 51, Explode as ID 37, AddEntityMotion as ID 2.
        assert_eq!(wire::read_frame(&mut client, Some(256)).unwrap().0, 51);
        assert_eq!(wire::read_frame(&mut client, Some(256)).unwrap().0, 37);
        let (motion_id, motion_payload) = wire::read_frame(&mut client, Some(256)).unwrap();
        assert_eq!(motion_id, 2);
        assert_eq!(Reader::new(&motion_payload).varint().unwrap(), 42);

        drop(client);
        server_thread.join().unwrap();
    }

    #[test]
    fn oob_c2s_send_registry_lookup_and_local_menu_work_without_deadlock() {
        use crate::api::{
            self, ChannelFlow, ChannelSpec, MappedMenu, PayloadAction, RegistryKind,
        };
        use crate::translate::{configuration, play};
        use crate::wire::{self, Reader, Writer};

        let handler_checked = Arc::new(AtomicBool::new(false));
        let handler_checked_clone = Arc::clone(&handler_checked);
        let saw_local_title = Arc::new(AtomicBool::new(false));
        let saw_local_title_clone = Arc::clone(&saw_local_title);
        let saw_conn_id = Arc::new(Mutex::new(None::<u64>));
        let saw_conn_id_clone = Arc::clone(&saw_conn_id);

        api::register_menu_mapper("m3_local", move |ctx| {
            if ctx.resource_id == "m3_local:backpack" {
                saw_local_title_clone.store(ctx.title_nbt.is_some(), Ordering::Release);
                Some(MappedMenu::handle_locally())
            } else {
                None
            }
        });
        api::register_play_channel(
            ChannelSpec::new("m3_local:ping", "1", ChannelFlow::Clientbound, true),
            move |session, data, _reply| {
                // Re-entrant API calls inside a Play payload handler must never deadlock.
                assert_eq!(
                    api::registry_id_767(
                        session.connection_id,
                        RegistryKind::Item,
                        "m3_local:item"
                    ),
                    Some(2_345)
                );
                assert_eq!(
                    api::registry_name(session.connection_id, RegistryKind::JukeboxSong, 0)
                        .as_deref(),
                    Some("minecraft:13")
                );
                let translated =
                    api::translate_slot_767_to_777(session.connection_id, data).unwrap();
                assert!(translated.synced);
                assert_eq!(translated.consumed, data.len());
                *lock_or_recover(&saw_conn_id_clone) = Some(session.connection_id);
                handler_checked_clone.store(true, Ordering::Release);
                PayloadAction::Handled
            },
        );

        let server_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server_port = server_listener.local_addr().unwrap().port();
        let (ready_tx, ready_rx) = mpsc::channel::<()>();
        let server_thread = thread::spawn(move || {
            let (mut sock, _) = server_listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            // Handshake + LoginStart
            assert_eq!(wire::read_frame(&mut sock, None).unwrap().0, 0x00);
            assert_eq!(wire::read_frame(&mut sock, None).unwrap().0, 0x00);
            let mut lf = Writer::new();
            lf.uuid(0xAABB_CCDD_EEFF_0011_2233_4455_6677_8899);
            lf.string("M3Tester");
            lf.varint(0);
            wire::write_frame(&mut sock, 0x02, &lf.data, None).unwrap();
            assert_eq!(wire::read_frame(&mut sock, None).unwrap().0, 0x03); // LoginAck

            // Send frozen menu & item registries + synced jukebox_song during Configuration.
            let write_frozen = |s: &mut TcpStream, reg_name: &str, id: i32, entry: &str| {
                let mut body = Writer::new();
                body.string(reg_name);
                body.varint(1);
                body.varint(id);
                body.string(entry);
                body.varint(0);
                let mut pkt = Writer::new();
                pkt.string("neoforge:frozen_registry");
                pkt.bytes(&body.data);
                wire::write_frame(s, configuration::s2c_767::CUSTOM_PAYLOAD, &pkt.data, None)
                    .unwrap();
            };
            write_frozen(&mut sock, "minecraft:menu", 42, "m3_local:backpack");
            write_frozen(&mut sock, "minecraft:menu", 43, "m3_local:unclaimed");
            write_frozen(&mut sock, "minecraft:item", 2_345, "m3_local:item");

            let mut jukebox_reg = Writer::new();
            jukebox_reg.string("minecraft:jukebox_song");
            jukebox_reg.varint(1);
            jukebox_reg.string("minecraft:13");
            jukebox_reg.bool(false);
            wire::write_frame(&mut sock, configuration::s2c_767::REGISTRY_DATA, &jukebox_reg.data, None)
                .unwrap();

            wire::write_frame(&mut sock, configuration::s2c_767::FINISH_CONFIGURATION, &[], None)
                .unwrap();
            assert_eq!(wire::read_frame(&mut sock, None).unwrap().0, 0x03); // FinishAck

            // Play: trigger m3_local:ping with empty slot [0], then local menu open + slot/data/close,
            // plus unclaimed menu open (must still emit C2S CONTAINER_CLOSE).
            let mut ping = Writer::new();
            ping.string("m3_local:ping");
            ping.u8(0); // empty ItemStack
            wire::write_frame(&mut sock, play::s2c_767::CUSTOM_PAYLOAD, &ping.data, None).unwrap();

            let mut adv = Writer::new();
            adv.varint(7);
            adv.varint(42); // m3_local:backpack
            write_nbt_text(&mut adv, "Local BP");
            adv.byte_array(&[0x01, 0x02]);
            let mut adv_pkt = Writer::new();
            adv_pkt.string("neoforge:advanced_open_screen");
            adv_pkt.bytes(&adv.data);
            wire::write_frame(&mut sock, play::s2c_767::CUSTOM_PAYLOAD, &adv_pkt.data, None)
                .unwrap();

            // Send content + slot + data + close for local window 7 (must be suppressed from client).
            let mut content = Writer::new();
            content.u8(7);
            content.varint(1);
            content.varint(1);
            content.u8(0); // slot 0 empty
            content.u8(0); // carried empty
            wire::write_frame(&mut sock, play::s2c_767::CONTAINER_SET_CONTENT, &content.data, None)
                .unwrap();

            let mut slot = Writer::new();
            slot.i8(7);
            slot.varint(2);
            slot.i16(0);
            slot.u8(0);
            wire::write_frame(&mut sock, play::s2c_767::CONTAINER_SET_SLOT, &slot.data, None)
                .unwrap();

            let mut data = Writer::new();
            data.u8(7);
            data.i16(0);
            data.i16(5);
            wire::write_frame(&mut sock, play::s2c_767::CONTAINER_SET_DATA, &data.data, None)
                .unwrap();

            wire::write_frame(&mut sock, play::s2c_767::CONTAINER_CLOSE, &[7], None).unwrap();

            // Send a sentinel KEEP_ALIVE so the client knows local packets were processed.
            wire::write_frame(&mut sock, play::s2c_767::KEEP_ALIVE, &123i64.to_be_bytes(), None)
                .unwrap();

            // Unclaimed modded menu 8 must still auto-reply CONTAINER_CLOSE(8).
            let mut unclaimed = Writer::new();
            unclaimed.varint(8);
            unclaimed.varint(43);
            write_nbt_text(&mut unclaimed, "Unknown");
            unclaimed.byte_array(&[]);
            let mut unc_pkt = Writer::new();
            unc_pkt.string("neoforge:advanced_open_screen");
            unc_pkt.bytes(&unclaimed.data);
            wire::write_frame(&mut sock, play::s2c_767::CUSTOM_PAYLOAD, &unc_pkt.data, None)
                .unwrap();

            let (c_id, c_payload) = wire::read_frame(&mut sock, None).unwrap();
            assert_eq!(c_id, play::c2s_767::CONTAINER_CLOSE);
            assert_eq!(c_payload, vec![8]);

            ready_tx.send(()).unwrap();

            // Expect our 4 OOB serverbound packets.
            let mut received = Vec::new();
            for _ in 0..4 {
                received.push(wire::read_frame(&mut sock, None).unwrap());
            }
            assert_eq!(received[0].0, play::c2s_767::CUSTOM_PAYLOAD);
            let mut pr = Reader::new(&received[0].1);
            assert_eq!(pr.string(64).unwrap(), "m3_local:oob");
            assert_eq!(pr.rest(), b"hi");
            assert_eq!(received[1], (play::c2s_767::CONTAINER_CLOSE, vec![7]));
            assert_eq!(received[2].0, crate::translate::gameplay::ids_767::serverbound::CONTAINER_BUTTON_CLICK);
            let mut br = Reader::new(&received[2].1);
            assert_eq!(br.varint().unwrap(), 7);
            assert_eq!(br.varint().unwrap(), 3);
            assert_eq!(received[3].0, crate::translate::gameplay::ids_767::serverbound::RENAME_ITEM);
            assert_eq!(Reader::new(&received[3].1).string(64).unwrap(), "Renamed");
        });

        let proxy_addr = spawn_proxy_for_target(
            UpstreamTarget::parse(&format!("127.0.0.1:{server_port}")).unwrap(),
            TargetKind::Sunrise777,
        )
        .unwrap();
        let mut client = TcpStream::connect(&proxy_addr).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();

        let mut hs = Writer::new();
        hs.varint(777);
        hs.string("127.0.0.1");
        hs.u16(25565);
        hs.varint(2);
        wire::write_frame(&mut client, 0x00, &hs.data, None).unwrap();
        let mut hello = Writer::new();
        hello.string("M3Tester");
        hello.bytes(&[0x55; 16]);
        wire::write_frame(&mut client, 0x00, &hello.data, None).unwrap();
        assert_eq!(wire::read_frame(&mut client, None).unwrap().0, 0x02); // LoginFinished
        wire::write_frame(&mut client, 0x03, &[], None).unwrap(); // LoginAck

        // Answer proactive sunrise:payloads & sunrise:menu_extra queries, then wait for FinishConfig.
        loop {
            let (id, payload) = wire::read_frame(&mut client, None).unwrap();
            if id == 0x01 && Reader::new(&payload).string(64).unwrap() == "sunrise:payloads" {
                let mut offer = Writer::new();
                offer.string("sunrise:payloads");
                offer.bytes(&[0x01, 0x01, 0x00]);
                wire::write_frame(&mut client, 0x02, &offer.data, None).unwrap();
            } else if id == 0x03 {
                wire::write_frame(&mut client, 0x03, &[], None).unwrap();
                break;
            }
        }

        // Client must receive KEEP_ALIVE without any OPEN_SCREEN / CONTAINER_SET_* / CONTAINER_CLOSE for window 7.
        loop {
            let (id, payload) = wire::read_frame(&mut client, None).unwrap();
            assert_ne!(id, play::s2c_777::OPEN_SCREEN, "local menu must not forward OPEN_SCREEN");
            assert_ne!(
                id,
                play::s2c_777::CONTAINER_SET_CONTENT,
                "local menu content must be suppressed"
            );
            assert_ne!(
                id,
                play::s2c_777::CONTAINER_SET_SLOT,
                "local menu slot must be suppressed"
            );
            assert_ne!(
                id,
                play::s2c_777::CONTAINER_SET_DATA,
                "local menu data must be suppressed"
            );
            assert_ne!(
                id,
                play::s2c_777::CONTAINER_CLOSE,
                "local menu close must be suppressed"
            );
            if id == play::s2c_777::KEEP_ALIVE {
                assert_eq!(payload, 123i64.to_be_bytes());
                break;
            }
        }

        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(handler_checked.load(Ordering::Acquire));
        assert!(saw_local_title.load(Ordering::Acquire));

        let conn_id = lock_or_recover(&saw_conn_id).expect("session connection_id captured");
        // Verify phase-control packet is refused.
        assert!(api::send_serverbound_play_raw(
            conn_id,
            play::c2s_767::CONFIGURATION_ACKNOWLEDGED,
            &[],
        )
        .is_err());
        api::send_play_payload(conn_id, "m3_local:oob", b"hi").unwrap();
        api::send_container_close(conn_id, 7).unwrap();
        api::send_container_button_click(conn_id, 7, 3).unwrap();
        api::send_rename_item(conn_id, "Renamed").unwrap();

        server_thread.join().unwrap();
        drop(client);

        // Wait briefly for proxy session cleanup and confirm disconnected sends fail.
        for _ in 0..50 {
            if api::send_play_payload(conn_id, "m3_local:after", b"").is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(api::send_play_payload(conn_id, "m3_local:after", b"").is_err());
    }
}
