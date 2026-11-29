//! Modbus TCP client.
//!
//! Manages the TCP connection to the inverter, sending requests
//! and reading responses with configurable timeouts and retries.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::OwnedWriteHalf;
use tokio::net::TcpStream;
use tokio::sync::{oneshot, watch, Mutex};

use super::framer::{self, DecodedFrame, RegisterType};
use super::registers::{RegisterBlock, STANDARD_POLL_BLOCKS, STANDARD_POLL_BLOCKS_3PH};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Maximum response frame size we are willing to accept (bytes).
///
/// The largest single-read frame is a 60-register response:
/// `HEADER_SIZE (26) + slave (1) + func (1) + byte-count (1) + 60×2 (120) +
/// CRC (2) = 151 bytes`. 4096 is ~27× that — deliberately generous to
/// absorb any unknown GivEnergy dongle frame-buffer quirks while still
/// rejecting bogus length fields from false 0x5959 markers. If the
/// framer's frame size ever grows, bump this in lockstep.
const MAX_RESPONSE_SIZE: usize = 4096;

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

/// Errors that can occur during Modbus client operations.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("Not connected")]
    NotConnected,

    #[error("Already connected")]
    AlreadyConnected,

    #[error("Connection failed: {0}")]
    ConnectionFailed(String),

    #[error("Send failed: {0}")]
    SendFailed(String),

    #[error("Receive failed: {0}")]
    ReceiveFailed(String),

    #[error("Timeout")]
    Timeout,

    #[error("Frame error: {0}")]
    FrameError(String),

    #[error("Invalid response: {0}")]
    InvalidResponse(String),

    /// The connected model doesn't take this register, so the write was not
    /// sent: a Gateway keeps its own copy and passes nothing to the battery
    /// (issue #428), and HR 31-32 isn't a slot on the one-slot models (#519).
    #[error("Write to HR {0} refused: this model doesn't take it")]
    WriteRefused(u16),
}

impl ClientError {
    /// The TCP session **was** established and is no longer usable.
    ///
    /// Deliberately excludes [`ClientError::NotConnected`]: that is the
    /// pre-connection state, not a lost connection, and a predicate used for
    /// connection-loss semantics (alerting, reconnect decisions) must not
    /// report "lost" before any connection attempt was ever made.
    pub fn is_connection_lost(&self) -> bool {
        matches!(
            self,
            ClientError::SendFailed(_) | ClientError::ReceiveFailed(_)
        )
    }

    /// Hard errors that must abort the current operation instead of being
    /// retried: an established session that died ([`Self::is_connection_lost`])
    /// or a session that does not exist at all ([`ClientError::NotConnected`] —
    /// retrying a read on a client that never connected cannot succeed).
    pub fn is_hard_failure(&self) -> bool {
        self.is_connection_lost() || matches!(self, ClientError::NotConnected)
    }
}

// ---------------------------------------------------------------------------
// Block read result
// ---------------------------------------------------------------------------

/// Entropy for [`jittered_retry_gap`]: wall-clock sub-second nanos mixed with
/// the attempt number (so successive retries differ even within one clock
/// tick) and the process id (so two backends don't jitter identically).
fn retry_entropy(attempt: u8) -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    nanos
        ^ u64::from(attempt).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ ((std::process::id() as u64) << 32)
}

/// Spread a retry gap into `[base, 2*base)` so synchronised retry timers
/// (e.g. several queued batches hammering a slow dongle on the same cadence)
/// de-correlate instead of stacking up. `entropy` is injected so the bounds
/// are deterministically unit-testable; the policy functions stay pure.
pub(crate) fn jittered_retry_gap(base: Duration, entropy: u64) -> Duration {
    let spread = base.as_nanos() as u64;
    base + Duration::from_nanos(entropy % spread.max(1))
}

/// Result of reading a single register block.
#[derive(Debug)]
pub struct BlockRead {
    /// The block descriptor that was read.
    pub block: &'static RegisterBlock,
    /// Raw register values (big-endian u16 words).
    pub data: Vec<u16>,
}

// ---------------------------------------------------------------------------
// Model-aware poll ordering
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatewayPollScope {
    /// Read only the Gateway blocks needed for live dashboard values.
    Fast,
    /// Read every Gateway block, including slow-changing detail/config data.
    Detail,
}

fn model_specific_blocks_in_poll_order(
    device_type: &crate::inverter::model::DeviceType,
    gateway_scope: GatewayPollScope,
) -> Vec<&'static RegisterBlock> {
    let mut blocks = Vec::new();

    // Three-phase telemetry/daily counters are dashboard-critical. Read them
    // before optional holding-register config/schedule blocks so an unsupported
    // or slow optional block cannot starve Status-page data for this cycle.
    if device_type.needs_three_phase_input_blocks() {
        blocks.extend(super::registers::THREE_PHASE_INPUT_BLOCKS.iter());
    }

    // Gateway aggregation telemetry (IR 1600-1859) — all live measurements for
    // the Gateway live here; the standard IR 0-59 / IR 1000-1414 ranges are
    // unmapped on the Gateway. Read before optional config blocks.
    if device_type.needs_gateway_input_blocks() {
        match gateway_scope {
            GatewayPollScope::Fast => {
                blocks.push(&super::registers::GATEWAY_INPUT_BLOCK_1);
                blocks.push(&super::registers::GATEWAY_INPUT_BLOCK_2);
                blocks.push(&super::registers::GATEWAY_INPUT_BLOCK_4);
            }
            GatewayPollScope::Detail => {
                blocks.extend(super::registers::GATEWAY_INPUT_BLOCKS.iter());
            }
        }
    }

    // EMS / Gateway plant-level holding registers (HR 2040-2075) — read on
    // any batteryless device (Gateway, EMS) so the
    // round-trip on the export limit (HR 2071) and other plant-level
    // config (plant enable, discharge/charge/export slots, car-charge
    // mode/boost) actually populates the snapshot. Gateway reads this only
    // on detail polls: live dashboard values come from IR 1600/1660/1780,
    // while plant config changes slowly and repeated reads appear to stress
    // some Gateway dongles.
    if device_type.is_batteryless()
        && (!device_type.needs_gateway_input_blocks()
            || matches!(gateway_scope, GatewayPollScope::Detail))
    {
        blocks.push(&super::registers::EMS_PLANT_HOLDING_BLOCK);
    }

    // The Gateway keeps its charge/discharge limits at HR 313/314 (GivTCP
    // polls HR 300 for family '7'). They change only on user action, so read
    // them on detail polls alone; the sanitizer carries them forward between.
    if device_type.needs_gateway_input_blocks() && matches!(gateway_scope, GatewayPollScope::Detail)
    {
        blocks.push(&super::registers::AC_CONFIG_BLOCK);
        // Its own copy of the 10-slot schedule (HR 240-299), shown while
        // AIOs run in parallel as GivTCP does, never acted on (issue #519).
        // Changes only on user action, so detail polls alone; the sanitizer
        // carries it forward between them.
        blocks.push(&super::registers::EXTENDED_SLOTS_BLOCK);
    }

    blocks.extend(device_type.extra_poll_blocks().iter());
    blocks
}

/// Return the standard block set selected by the next model-aware poll.
///
/// This mirrors the standard-block selection inside
/// [`ModbusClient::read_all_with_extras`], including the optional prefilled
/// device type used before the first successful decode. It returns only the
/// standard blocks; model-specific blocks are added separately by the runtime
/// and can be inspected with [`preview_model_specific_blocks`]. Keeping this
/// helper aligned with the runtime lets startup diagnostics describe the
/// actual standard set instead of listing only `extra_poll_blocks()` (which is
/// empty for the Gateway because its IR 1600+ bank is added separately).
pub fn preview_standard_blocks(
    device_type: Option<&crate::inverter::model::DeviceType>,
    prefilled_device_type: Option<&crate::inverter::model::DeviceType>,
) -> &'static [RegisterBlock] {
    let uses_lean_set = |dt: &crate::inverter::model::DeviceType| {
        dt.needs_three_phase_input_blocks() || dt.needs_gateway_input_blocks()
    };

    if device_type.is_some_and(uses_lean_set) || prefilled_device_type.is_some_and(uses_lean_set) {
        STANDARD_POLL_BLOCKS_3PH
    } else {
        STANDARD_POLL_BLOCKS
    }
}

/// Model-specific block list the runtime will request on the next poll, in
/// poll order. Wraps [`model_specific_blocks_in_poll_order`] so the startup
/// log can name the same blocks the runtime will read; in particular, a
/// freshly-detected Gateway runs its first model-aware poll with
/// [`GatewayPollScope::Detail`] (the countdown starts at 0 and `Detail` fires
/// on the first call), so the log line should show the full IR 1600-1859
/// bank and the EMS plant holding block rather than the lean "fast" subset.
pub fn preview_model_specific_blocks(
    device_type: &crate::inverter::model::DeviceType,
    gateway_scope: GatewayPollScope,
) -> Vec<&'static RegisterBlock> {
    model_specific_blocks_in_poll_order(device_type, gateway_scope)
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

/// Content-based key for matching normal Modbus responses to pending requests.
///
/// Mirrors givenergy-modbus's `shape_hash()` for the request shape: a normal
/// response includes the same (slave, function, base_register, count) data and
/// can be routed exactly. Exception responses omit the base register and
/// count, so the consumer routes those by slave and masked function instead.
#[derive(Debug, Clone, Hash, Eq, PartialEq)]
pub(crate) struct ResponseKey {
    pub(crate) slave: u8,
    pub(crate) function: u8,
    pub(crate) base_register: u16,
    pub(crate) count: u16,
}

impl ResponseKey {
    /// Build the key used when registering a request waiter.
    pub(crate) fn from_request(slave: u8, function: u8, start: u16, count: u16) -> Self {
        Self {
            slave,
            function,
            base_register: start,
            count,
        }
    }

    /// Reconstruct a key from a normal response, if its payload has the
    /// base-register and count fields required for exact matching.
    pub(crate) fn from_response(frame: &DecodedFrame) -> Option<Self> {
        // Read response payload: serial(10) + base_register(2) + count(2) + data(...)
        if frame.payload.len() < 14 {
            return None;
        }
        let base_register = u16::from_be_bytes([frame.payload[10], frame.payload[11]]);
        // For write responses (function 0x06), payload[12..14] is the register
        // value, not a count. Writes always target a single register.
        let count = if (frame.function & 0x7F) == 0x06 {
            1
        } else {
            u16::from_be_bytes([frame.payload[12], frame.payload[13]])
        };
        // Mask off the 0x80 exception bit so exception responses (function |
        // 0x80) match the pending request key created with the bare function
        // code. The exception is detected later in send_and_await_response
        // by checking frame.function >= 0x80 on the decoded frame — which
        // still carries the original (unmasked) function code.
        Some(Self {
            slave: frame.slave,
            function: frame.function & 0x7F,
            base_register,
            count,
        })
    }
}

/// Manages a single TCP connection to a GivEnergy inverter dongle.
pub struct ModbusClient {
    /// Hostname or IP address of the data adapter.
    host: String,
    /// TCP port (typically 8899 for GivEnergy).
    port: u16,
    /// Data adapter serial number (up to 10 Latin-1 characters). May be
    /// empty — GivEnergy dongles accept empty-serial requests. The caller
    /// owns serial provisioning (sourced from persisted settings via the
    /// constructor); the client does not auto-discover it from frames.
    serial: String,
    /// Modbus slave address used for operational inverter reads.
    ///
    /// GivTCP/givenergy-modbus use 0x11 for initial detection/canonical reads,
    /// switching to 0x31 for AC-coupled and Gen1 Hybrid models. Battery BMS
    /// reads still explicitly target 0x32/0x33+ via `read_registers_at_slave`.
    slave: u8,
    /// Write half of the split TCP stream, shared with the consumer task so
    /// it can answer dongle heartbeat requests without a writer of its own.
    /// `None` when disconnected.
    ///
    /// Wrapped in `Arc<Mutex<…>>` because writes to a single TCP stream must
    /// be serialised — the consumer answers heartbeats (~every 3 min) while the
    /// client issues request frames, and concurrent `write_all` calls would
    /// interleave. `tokio::sync::Mutex` is used because `write_all` is awaited
    /// while the lock is held.
    writer: Option<Arc<Mutex<OwnedWriteHalf>>>,
    /// Timeout for individual read/write operations.
    timeout: Duration,
    /// Publishes timeout changes to the already-running consumer task.
    timeout_update: watch::Sender<Duration>,
    /// Inter-request delay between consecutive Modbus reads.
    inter_request_delay: Duration,
    /// Pending response futures, keyed by content hash (slave+func+base+count).
    /// The consumer task resolves these when a matching frame arrives.
    pending: Arc<Mutex<HashMap<ResponseKey, oneshot::Sender<DecodedFrame>>>>,
    /// Set to `true` when connected, `false` on disconnect or consumer error.
    connected: Arc<AtomicBool>,
    /// The detected model, once known: writes it doesn't accept
    /// ([`crate::inverter::model::DeviceType::accepts_write`]) are refused
    /// before anything is sent. `None` until model detection.
    write_device: Option<crate::inverter::model::DeviceType>,
    /// Instant the consumer task last received a complete frame from the
    /// dongle. Drives the inactivity watchdog in the poll loop: a "zombie"
    /// dongle (TCP alive, Modbus hung) keeps the socket open and keepalives
    /// passing but never delivers a frame, so this timestamp goes stale.
    /// `None` until the first frame arrives in a session.
    last_rx_instant: Arc<std::sync::Mutex<Option<std::time::Instant>>>,
    /// Handle to the background consumer task.
    consumer_handle: Option<tokio::task::JoinHandle<()>>,
}

/// What [`ModbusClient::write_register`] should do after receiving a
/// Modbus-exception response. Extracted as a pure decision so every branch
/// — including the code-67 "treat as acknowledged" exhaustion path — can be
/// unit-tested without the real (slow) retry sleeps.
#[derive(Debug, PartialEq, Eq)]
enum WriteExceptionAction {
    /// Retry the write after sleeping for `gap`.
    Retry { gap: Duration },
    /// Code-67 exhaustion: the dongle stayed "busy" through every retry but
    /// may still have applied the write — treat it as acknowledged.
    Acknowledged,
    /// Non-67 exhaustion: surface the rejection to the caller.
    Fail,
}

impl ModbusClient {
    /// Create a new client that will connect to `host:port`.
    ///
    /// `serial` is used verbatim for every request frame and may be empty
    /// (GivEnergy dongles accept empty-serial requests). The client does not
    /// auto-discover the serial — the caller provisions it (typically from
    /// persisted settings, or via the network scan in `discovery.rs`).
    pub fn new(host: &str, port: u16, serial: &str) -> Self {
        let (timeout_update, _) = watch::channel(Self::IO_TIMEOUT);
        Self {
            host: host.to_string(),
            port,
            serial: serial.to_string(),
            slave: 0x11, // canonical GivEnergy inverter address for detection
            writer: None,
            timeout: Self::IO_TIMEOUT,
            timeout_update,
            inter_request_delay: Self::INTER_REQUEST_DELAY_DEFAULT,
            pending: Arc::new(Mutex::new(HashMap::new())),
            connected: Arc::new(AtomicBool::new(false)),
            last_rx_instant: Arc::new(std::sync::Mutex::new(None)),
            consumer_handle: None,
            write_device: None,
        }
    }

    /// Return the current serial (may be empty).
    pub fn serial(&self) -> &str {
        &self.serial
    }

    /// Set the Modbus slave address used for operational inverter reads.
    pub fn set_slave(&mut self, slave: u8) {
        self.slave = slave;
    }

    /// Record the detected model so [`Self::write_register`] refuses the
    /// registers it doesn't accept (issue #428).
    pub fn set_write_device(&mut self, device: crate::inverter::model::DeviceType) {
        self.write_device = Some(device);
    }

    /// Return the current Modbus slave address used for operational reads.
    pub fn slave_address(&self) -> u8 {
        self.slave
    }

    /// Set the I/O timeout for individual read/write operations.
    ///
    /// The new value is also sent to the connected consumer task, so a
    /// post-connect change takes effect on its next read attempt.
    pub fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
        let _ = self.timeout_update.send(timeout);
    }

    /// Set the inter-request delay between consecutive Modbus reads.
    ///
    /// Three-phase models read 15+ blocks per cycle and need a longer delay
    /// (250ms, matching the givenergy-modbus reference library) to avoid
    /// overwhelming the dongle's slow processor. Single-phase models use
    /// the default 150ms.
    pub fn set_inter_request_delay(&mut self, delay: Duration) {
        self.inter_request_delay = delay;
    }

    /// Default timeout for a single read/write operation on the TCP socket.
    ///
    /// Matches the 3 s per-request timeout GivTCP ships in production
    /// (`watch_plant(timeout=3)`). A healthy dongle answers in ~50 ms, so this
    /// window is only ever consumed by a *failing* dongle — a shorter ceiling
    /// there means retries, warmup, and the inner-loop 3-strike reconnect all
    /// trigger sooner instead of dragging out 5 s at a time.
    pub const IO_TIMEOUT: Duration = Duration::from_secs(3);

    /// Timeout for the TCP `connect()` handshake.
    ///
    /// GivTCP uses `connect_timeout = 7.0` s (`GivLUT.get_connection`) because a
    /// GivEnergy WiFi/Ethernet dongle under load can take several seconds to
    /// complete the TCP handshake. The 3 s operational [`IO_TIMEOUT`] is too
    /// tight for the connect phase and caused spurious "Connection failed" on
    /// busy networks. Kept distinct from [`IO_TIMEOUT`] so raising the
    /// per-request timeout does not also stretch the connect window.
    pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(7);

    /// Timeout for a single liveness-probe attempt — well inside any healthy
    /// dongle's ~50 ms response time. The probe itself retries (see
    /// [`liveness_probe`]), so a transiently slow dongle that needs a re-prompt
    /// gets a few round-trips rather than being condemned on a single miss.
    ///
    /// Numerically equal to [`IO_TIMEOUT`]; kept as a distinct constant so the
    /// probe's own budget holds even if a caller raises the operational timeout
    /// via [`ModbusClient::set_timeout`].
    ///
    /// [`liveness_probe`]: ModbusClient::liveness_probe
    pub const LIVENESS_TIMEOUT: Duration = Duration::from_secs(3);

    /// Delay inserted between retry attempts after a transient failure
    /// (timeout, stale frame, mismatched write echo, Modbus exception 67 on
    /// reads).
    ///
    /// This is the single global knob for every transient-failure retry gap:
    /// `liveness_probe`, `read_registers_raw`, `read_blocks_resilient`, and
    /// `write_register` all share it, so tuning the dongle recovery cadence is
    /// a one-line change rather than chasing seven scattered magic numbers.
    ///
    /// Note the two things this is *not*. It is not the per-request wait —
    /// that's [`IO_TIMEOUT`] (3 s), which dominates the actual retry cadence
    /// (a "500 ms" retry really means `3 s IO_TIMEOUT + 500 ms gap`). And it
    /// is not the exception-67 write gap, which is deliberately 2 s inside
    /// `write_register` because the dongle explicitly flagged itself busy.
    /// Pacing between *successful* reads is [`INTER_REQUEST_DELAY_DEFAULT`].
    pub const RETRY_DELAY: Duration = Duration::from_millis(500);

    /// Cheap single-register read used to confirm the dongle is actually
    /// answering Modbus before committing to a full multi-block poll.
    ///
    /// Holding register 0 is present on every GivEnergy model and is read in
    /// every standard poll, so *any* response — data or a Modbus exception —
    /// proves liveness. A "zombie" dongle (TCP connected, Modbus processor
    /// hung) times out here. Retries a few times (treating a Modbus exception
    /// as success) because the dongle's Modbus processor is slow to wake right
    /// after a TCP handshake — GivTCP gives its first poll up to 10 retries for
    /// the same reason.
    pub async fn liveness_probe(&mut self) -> Result<(), ClientError> {
        // GivTCP's first poll after connect is deliberately patient
        // (detect_plant: retries=10, refresh_plant: retries=5) because the
        // Modbus processor is sluggish right after a TCP handshake — a single
        // one-shot probe condemns a healthy-but-slow socket. A small retry
        // budget here mirrors that; the warmup read that follows adds more.
        const PROBE_ATTEMPTS: u8 = 3;

        let saved_timeout = self.timeout;
        self.timeout = Self::LIVENESS_TIMEOUT;

        let mut last_err: Option<ClientError> = None;
        for attempt in 0..PROBE_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(Self::RETRY_DELAY).await;
            }
            let request =
                framer::build_read_request(&self.serial, self.slave, RegisterType::Holding, 0, 1);
            let key =
                ResponseKey::from_request(self.slave, RegisterType::Holding.function_code(), 0, 1);
            match self.send_and_await_response(request, key).await {
                // A decoded read response or even a Modbus exception means the
                // dongle is alive and answering — the probe's only goal.
                Ok(_) | Err(ClientError::InvalidResponse(_)) => {
                    self.timeout = saved_timeout;
                    return Ok(());
                }
                Err(e) => last_err = Some(e),
            }
        }

        self.timeout = saved_timeout;
        Err(last_err.unwrap_or(ClientError::Timeout))
    }

    /// Connect to the inverter. Returns `Err(ClientError::AlreadyConnected)` if
    /// a connection is already open.
    pub async fn connect(&mut self) -> Result<(), ClientError> {
        if self.connected.load(Ordering::SeqCst) {
            return Err(ClientError::AlreadyConnected);
        }

        let addr = format!("{}:{}", self.host, self.port);
        tracing::info!("Connecting to {addr} ...",);
        // Use the dedicated connect timeout (7 s, matching GivTCP's
        // connect_timeout) rather than the 3 s operational IO_TIMEOUT — a
        // GivEnergy dongle under load can take several seconds to complete
        // the TCP handshake, and borrowing IO_TIMEOUT here caused spurious
        // connection failures on busy networks.
        let stream = tokio::time::timeout(Self::CONNECT_TIMEOUT, TcpStream::connect(&addr))
            .await
            .map_err(|_| ClientError::Timeout)?
            .map_err(|e| ClientError::ConnectionFailed(e.to_string()))?;

        // Set TCP_NODELAY to minimise latency (disable Nagle's algorithm).
        stream
            .set_nodelay(true)
            .map_err(|e| ClientError::ConnectionFailed(e.to_string()))?;

        // Enable TCP keepalive so that dead connections (dongle power-cycled,
        // network change, etc.) are detected within ~15 seconds rather than
        // hanging until the per-read timeout expires.
        let keepalive = socket2::SockRef::from(&stream);
        // 3 probes × 5 s interval after 10 s idle ⇒ a genuinely dead peer
        // (power-cycled, network gone) is detected in ~25 s rather than the
        // OS default of ~10 s + 9×5 s = 55 s. Note: keepalive CANNOT detect
        // a "zombie" dongle (TCP stack alive, Modbus hung) — the application
        // layer watchdog (`last_rx_instant`) handles that case.
        let ka_conf = socket2::TcpKeepalive::new()
            .with_time(std::time::Duration::from_secs(10))
            .with_interval(std::time::Duration::from_secs(5))
            .with_retries(3);
        if let Err(e) = keepalive.set_tcp_keepalive(&ka_conf) {
            tracing::debug!("Failed to set TCP keepalive: {e} (non-fatal)");
        }

        // Log connection details for diagnostics.
        let local = stream
            .local_addr()
            .map(|a| a.to_string())
            .unwrap_or_default();
        let peer = stream
            .peer_addr()
            .map(|a| a.to_string())
            .unwrap_or_default();
        tracing::info!("TCP connected: local={local}, peer={peer}, nodelay=true, keepalive=10s");

        // Split the stream so the consumer reads and the client writes
        // independently without lock contention on the TCP stream. The writer
        // is shared (via Arc<Mutex>) with the consumer task so it can answer
        // dongle heartbeat requests — without a response the dongle closes the
        // socket after 3 missed heartbeats (~9 min).
        let (reader, writer) = stream.into_split();
        let writer = Arc::new(Mutex::new(writer));
        self.writer = Some(writer.clone());

        // Set connected BEFORE spawning the consumer task so it doesn't
        // see the default `false` and exit immediately.
        self.connected.store(true, Ordering::SeqCst);

        let pending = self.pending.clone();
        let connected = self.connected.clone();
        let last_rx = self.last_rx_instant.clone();
        let timeout_update = self.timeout_update.subscribe();
        self.consumer_handle = Some(tokio::spawn(async move {
            Self::consumer_task(reader, writer, pending, connected, last_rx, timeout_update).await;
        }));

        Ok(())
    }

    /// Disconnect gracefully.
    pub async fn disconnect(&mut self) {
        self.connected.store(false, Ordering::SeqCst);

        // Abort background tasks and await completion so the consumer releases
        // its shared writer clone before we drop our own — guaranteeing the
        // write half is closed and the TCP connection tears down promptly.
        if let Some(h) = self.consumer_handle.take() {
            h.abort();
            // `abort()` cancels the task at its next await point; awaiting the
            // JoinHandle waits for that cancellation to finish so the task's
            // locals (including its writer Arc clone) are dropped first.
            let _ = h.await;
        }

        // Drop our writer clone — the last Arc reference now that the consumer
        // has finished, so the write half closes the TCP connection.
        self.writer = None;

        // Wake and discard callers that were waiting for responses on the
        // closed session. A subsequent connection must be able to reuse the
        // same content keys without colliding with stale requests.
        self.pending.lock().await.clear();
    }

    /// Check if the client is currently connected.
    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    /// Time elapsed since the consumer task last received a complete frame
    /// from the dongle, or `None` if no frame has arrived yet this session.
    ///
    /// Used by the poll loop's inactivity watchdog to detect a "zombie"
    /// dongle whose TCP stack is alive (so `connect()` and keepalives
    /// succeed) but whose Modbus application processor has hung (so no
    /// frame ever arrives). Such a connection is invisible to TCP keepalive.
    pub fn last_activity_age(&self) -> Option<Duration> {
        self.last_rx_instant
            .lock()
            .unwrap()
            .as_ref()
            .map(|t| t.elapsed())
    }

    // -----------------------------------------------------------------------
    // Core I/O helpers
    // -----------------------------------------------------------------------

    /// Background task: reads ALL incoming frames from the TCP stream and
    /// routes them to the correct pending future by content key
    /// (slave + function + base_register + count).
    ///
    /// Responses that don't match any pending future (e.g. battery BMS at
    /// 0x35 responding when the inverter at 0x11 was addressed) are silently
    /// dropped — no caller is waiting for them.
    async fn consumer_task(
        mut reader: tokio::net::tcp::OwnedReadHalf,
        writer: Arc<Mutex<OwnedWriteHalf>>,
        pending: Arc<Mutex<HashMap<ResponseKey, oneshot::Sender<DecodedFrame>>>>,
        connected: Arc<AtomicBool>,
        last_rx: Arc<std::sync::Mutex<Option<std::time::Instant>>>,
        timeout_update: watch::Receiver<Duration>,
    ) {
        // Read buffer that persists across frames so a stray byte or
        // mis-sized frame doesn't permanently desync the stream.
        let mut read_buf = Vec::new();

        loop {
            if !connected.load(Ordering::SeqCst) {
                break;
            }

            let timeout = *timeout_update.borrow();
            let frame = match Self::read_one_frame(&mut reader, &mut read_buf, timeout).await {
                Ok(f) => f,
                Err(ClientError::Timeout) => {
                    // No data arrived yet — loop and try again.
                    continue;
                }
                Err(e) => {
                    // Non-timeout error (RST, EOF, decode failure): the TCP
                    // session is unusable. Log explicitly so a silently-exited
                    // consumer (which previously broke here with no message)
                    // is visible in diagnostics.
                    tracing::warn!(
                        error = %e,
                        "Modbus reader: connection lost, exiting consumer task"
                    );
                    break;
                }
            };

            // A complete frame arrived — the dongle's Modbus layer is alive.
            // Stamp the inactivity watchdog so the poll loop can distinguish a
            // responsive dongle from a "zombie" (TCP up, Modbus hung).
            *last_rx.lock().unwrap() = Some(std::time::Instant::now());

            // Heartbeat — the dongle sends one (~every 3 min) and closes the
            // socket after 3 unanswered ones (~9 min). Echo the request back so
            // the connection stays alive. Best-effort: a send failure means the
            // socket is already tearing down, so we exit the consumer.
            if framer::is_heartbeat_request(&frame) {
                let response = framer::build_heartbeat_response(&frame);
                let mut w = writer.lock().await;
                if let Err(e) = w.write_all(&response).await {
                    tracing::warn!("Failed to send heartbeat response: {e}");
                    break;
                }
                tracing::trace!("Sent heartbeat response ({} bytes)", response.len());
                continue;
            }

            // Decode and route by content key.
            match framer::decode_frame(&frame) {
                Ok(decoded) => {
                    // Modbus exception responses carry the 0x80 bit in the
                    // function code. Normal responses match via exact content
                    // key (slave + function + base_register + count).
                    // Exception responses have a shorter payload (serial(10)
                    // + error_code(1) = 11 bytes vs ≥14 for normal), so
                    // from_response returns None — route them manually by
                    // matching on (slave, function & 0x7F).
                    if let Some(key) = ResponseKey::from_response(&decoded) {
                        let mut map = pending.lock().await;
                        if let Some(tx) = map.remove(&key) {
                            let _ = tx.send(decoded);
                        }
                        // No matching future -> stale frame, silently dropped.
                    } else if (decoded.function >= 0x80 && decoded.payload.len() >= 11)
                        || (decoded.function < 0x80 && decoded.payload.len() < 14)
                    {
                        // Exception frames omit base/count metadata, and a
                        // malformed normal response may be too short to
                        // contain it. Scan pending futures for a same-slave,
                        // same-function match so the request handler can
                        // reject the malformed response instead of timing
                        // out after the consumer silently drops it.
                        //
                        // These frames cannot be routed by the full
                        // ResponseKey: exception payloads carry only the
                        // serial and error code, while short normal payloads
                        // do not carry a complete base/count header. We
                        // therefore fall back to a partial-key
                        // (slave, function) match.
                        //
                        // The pending map is expected to contain at most
                        // ONE entry per (slave, function, base_register,
                        // count) tuple: every read path in this file
                        // (read_registers, read_registers_at_slave,
                        // read_blocks_resilient, liveness_probe, and the
                        // poll loop's BMS/meter/BCU probes) issues one
                        // request at a time and awaits it before issuing
                        // the next. The scan therefore returns at most one
                        // matching future in practice (n ≤ 1).
                        //
                        // If concurrent reads are ever introduced
                        // (e.g. via `tokio::join!` over a batch of blocks,
                        // the same pattern the givenergy-modbus reference
                        // uses in `Client.execute()`), this scan will
                        // over-match and the exception will be delivered to
                        // every future with the matching (slave, function).
                        // The correct fix in that case is to add a request
                        // ID to the frame header and key responses by exact
                        // (slave, function, base, count, request_id) — at
                        // which point exceptions route correctly without
                        // any scan.
                        let masked = decoded.function & 0x7F;
                        let mut map = pending.lock().await;
                        // Collect matching keys to avoid borrow issues.
                        let matching: Vec<ResponseKey> = map
                            .keys()
                            .filter(|k| k.slave == decoded.slave && k.function == masked)
                            .cloned()
                            .collect();
                        for key in &matching {
                            if let Some(tx) = map.remove(key) {
                                let _ = tx.send(decoded.clone());
                            }
                        }
                    } else {
                        tracing::debug!(
                            "Consumer: unrouteable frame (function 0x{:02X}, payload {} bytes)",
                            decoded.function,
                            decoded.payload.len()
                        );
                    }
                }
                Err(e) => {
                    tracing::debug!("Consumer: decode error: {e}");
                }
            }
        }

        Self::finish_consumer(pending, connected).await;
    }

    /// Wake every request waiter when the reader can no longer receive
    /// responses. Dropping each sender makes its corresponding oneshot
    /// receiver resolve immediately, while draining the map also prevents
    /// stale content keys from affecting the next connection.
    async fn finish_consumer(
        pending: Arc<Mutex<HashMap<ResponseKey, oneshot::Sender<DecodedFrame>>>>,
        connected: Arc<AtomicBool>,
    ) {
        pending.lock().await.clear();
        connected.store(false, Ordering::SeqCst);
    }

    /// Read one complete GivEnergy frame (MBAP header + body) from TCP.
    ///
    /// Uses a persistent read buffer (`buf`) so stray bytes or mis-sized
    /// frames don't permanently desync the stream. Scans for the start marker
    /// `0x59590001`, discards leading garbage, validates the length field,
    /// and detects implausibly-close next-frame markers (a sign the current
    /// candidate frame is corrupt/invalid). Mirrors givenergy-modbus's framer
    /// resync logic.
    async fn read_one_frame(
        reader: &mut tokio::net::tcp::OwnedReadHalf,
        buf: &mut Vec<u8>,
        timeout: Duration,
    ) -> Result<Vec<u8>, ClientError> {
        /// Start-of-frame marker: bytes 0-3 of every GivEnergy frame.
        const HEADER_START: [u8; 4] = [0x59, 0x59, 0x00, 0x01];
        loop {
            // --- Scan buffer for the start marker ---
            if let Some(pos) = buf.windows(4).position(|w| w == HEADER_START) {
                if pos > 0 {
                    // Garbage before the marker — discard it.
                    tracing::debug!(
                        "Discarding {} bytes of leading garbage before frame header",
                        pos
                    );
                    buf.drain(..pos);
                }
                // marker at buf[0] (or after drain) — good, proceed
            } else {
                // No marker found. Keep only HEADER_START.len()-1 bytes so a
                // split marker across reads can be recovered (the framer's
                // sliding-window approach). Discard the rest.
                let keep = HEADER_START.len() - 1;
                if buf.len() > keep {
                    let discarded = buf.len() - keep;
                    if discarded > 100 {
                        let prefix_hex = buf[..buf.len().min(16)]
                            .iter()
                            .map(|b| format!("{b:02x}"))
                            .collect::<Vec<_>>()
                            .join(" ");
                        tracing::debug!(
                                "No frame header in {} byte buffer, discarding {} bytes (first bytes: {})",
                                buf.len(),
                                discarded,
                                prefix_hex
                            );
                    } else {
                        tracing::debug!(
                            "No frame header in {} byte buffer, discarding {} bytes",
                            buf.len(),
                            discarded
                        );
                    }
                    buf.drain(..buf.len() - keep);
                }
                // Read more data from the stream.
                Self::fill_read_buf(reader, buf, timeout).await?;
                continue;
            }

            // --- We have the marker at buf[0..4]. Enough for the header? ---
            if buf.len() < 6 {
                Self::fill_read_buf(reader, buf, timeout).await?;
                continue;
            }

            // Read the length from bytes 4-5 and validate.
            let length = u16::from_be_bytes([buf[4], buf[5]]) as usize;
            let total_frame_len = 6 + length;

            if !(2..=MAX_RESPONSE_SIZE).contains(&length) {
                // Bogus length — the current marker is probably a false
                // positive (stray 0x59590001 bytes in garbage). Discard the
                // first byte and re-scan.
                tracing::debug!(
                    "Implausible frame length {length} (max {MAX_RESPONSE_SIZE}) — advancing past false marker"
                );
                buf.drain(..1);
                continue;
            }

            // --- Implausibly-close next-frame check (corruption guard) ---
            // If there's another marker within < total_frame_len (and < 18
            // bytes from the first), the current frame is almost certainly
            // corrupt. Skip forward to the next marker.
            if let Some(next) = buf[1..].windows(4).position(|w| w == HEADER_START) {
                let next_offset = next + 1;
                if next_offset < total_frame_len && next_offset < 18 {
                    tracing::warn!(
                        "Next frame marker only {} bytes in — current frame likely corrupt, skipping ahead",
                        next_offset
                    );
                    buf.drain(..next_offset);
                    continue;
                }
            }

            // --- Do we have the complete frame? ---
            if buf.len() < total_frame_len {
                Self::fill_read_buf_demand(reader, buf, total_frame_len, timeout).await?;
                continue;
            }

            // --- Extract the frame ---
            let frame = buf[..total_frame_len].to_vec();
            buf.drain(..total_frame_len);
            return Ok(frame);
        }
    }

    /// Fill the read buffer with up to 4 KiB of new data from the TCP stream.
    async fn fill_read_buf(
        reader: &mut tokio::net::tcp::OwnedReadHalf,
        buf: &mut Vec<u8>,
        timeout: Duration,
    ) -> Result<(), ClientError> {
        let start = buf.len();
        let chunk = 4096;
        buf.resize(start + chunk, 0);
        // Review H7: the resize fills the tail with zeros before the read.
        // Every error path must truncate back so the padding never lingers —
        // otherwise the next call sees `buf.len() >= total_frame_len` and
        // delivers `real bytes + fabricated zeros` as a complete frame.
        let n = match tokio::time::timeout(timeout, reader.read(&mut buf[start..])).await {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => {
                buf.truncate(start);
                return Err(ClientError::ReceiveFailed(format!("TCP read: {e}")));
            }
            Err(_) => {
                buf.truncate(start);
                return Err(ClientError::Timeout);
            }
        };
        if n == 0 {
            buf.truncate(start);
            return Err(ClientError::NotConnected);
        }
        tracing::trace!("Modbus reader: received {n} bytes");
        buf.truncate(start + n);
        Ok(())
    }

    /// Fill the read buffer until it contains at least `needed` bytes.
    async fn fill_read_buf_demand(
        reader: &mut tokio::net::tcp::OwnedReadHalf,
        buf: &mut Vec<u8>,
        needed: usize,
        timeout: Duration,
    ) -> Result<(), ClientError> {
        let start = buf.len();
        if start >= needed {
            return Ok(());
        }
        let missing = needed - start;
        buf.resize(needed, 0);
        let mut read = 0usize;
        while read < missing {
            // Review H7: on error, keep only the genuinely-received bytes —
            // truncate away both the unread padding and the zero fill.
            let n = match tokio::time::timeout(timeout, reader.read(&mut buf[start + read..])).await
            {
                Ok(Ok(n)) => n,
                Ok(Err(e)) => {
                    buf.truncate(start + read);
                    return Err(ClientError::ReceiveFailed(format!("TCP read: {e}")));
                }
                Err(_) => {
                    buf.truncate(start + read);
                    return Err(ClientError::Timeout);
                }
            };
            if n == 0 {
                buf.truncate(start + read);
                return Err(ClientError::NotConnected);
            }
            read += n;
        }
        buf.truncate(start + read);
        Ok(())
    }

    /// Send a frame via the TCP writer and wait for a matching response via
    /// the consumer task's pending futures.
    async fn send_and_await_response(
        &mut self,
        frame: Vec<u8>,
        key: ResponseKey,
    ) -> Result<DecodedFrame, ClientError> {
        // Check the writer before registering a pending future. Otherwise a
        // disconnected call leaves a stale key behind and blocks the same
        // request after the client reconnects.
        let writer = self
            .writer
            .as_ref()
            .cloned()
            .ok_or(ClientError::NotConnected)?;
        let (tx, rx) = oneshot::channel();

        // Register the pending future under our content key. Use `entry()`
        // rather than `insert()` so a duplicate in-flight request for the
        // same (slave, function, base_register, count) tuple is rejected
        // instead of silently overwriting the previous sender — the previous
        // caller's `rx` would otherwise be dropped, the previous request
        // would receive a phantom `NotConnected`, and the new request would
        // be the only one routed. All current call paths are sequential
        // (read_registers, read_registers_at_slave, read_blocks_resilient,
        // liveness_probe, and the poll loop's BMS/meter/BCU probes each
        // issue one request at a time), so a duplicate key here means
        // either a programming error (concurrent dispatch introduced in a
        // refactor) or a stale entry from a previous timed-out request that
        // the consumer hasn't cleaned up yet. Both are bugs to surface
        // loudly, not swallow.
        //
        // Mirrors the givenergy-modbus reference's "cancel existing and
        // replace" pattern (client.py:1148-1157) — except we reject rather
        // than cancel because Rust's `oneshot::Sender` cannot be cancelled,
        // only dropped. The caller must wait for the previous request to
        // resolve (or time out) before retrying.
        match self.pending.lock().await.entry(key.clone()) {
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(tx);
            }
            std::collections::hash_map::Entry::Occupied(e) => {
                return Err(ClientError::InvalidResponse(format!(
                    "duplicate in-flight request for {:?} (existing sender still pending)",
                    e.key()
                )));
            }
        }

        // Send the frame via the TCP writer.
        let mut writer = writer.lock().await;
        let send_result = tokio::time::timeout(self.timeout, writer.write_all(&frame)).await;
        if let Err(e) = send_result
            .map_err(|_| ClientError::Timeout)
            .and_then(|r| r.map_err(|e| ClientError::SendFailed(e.to_string())))
        {
            drop(writer);
            self.pending.lock().await.remove(&key);
            return Err(e);
        }
        drop(writer); // release the writer lock before awaiting the response

        match tokio::time::timeout(self.timeout, rx).await {
            Ok(Ok(frame)) => {
                if frame.function >= 0x80 {
                    // GivEnergy transparent protocol embeds the 10-byte
                    // inverter serial in ALL inner payloads, including
                    // exception responses. The real exception code follows
                    // the serial at byte offset 10. Fall back to byte 0
                    // for frames that omit the serial (e.g. test mocks).
                    let code = frame
                        .payload
                        .get(10)
                        .copied()
                        .or_else(|| frame.payload.first().copied())
                        .unwrap_or(0);
                    return Err(ClientError::InvalidResponse(format!(
                        "Modbus exception: function 0x{:02X}, code {}",
                        frame.function, code
                    )));
                }
                Ok(frame)
            }
            Ok(Err(_)) => {
                self.pending.lock().await.remove(&key);
                Err(ClientError::NotConnected)
            }
            Err(_) => {
                self.pending.lock().await.remove(&key);
                Err(ClientError::Timeout)
            }
        }
    }

    // -----------------------------------------------------------------------
    // Register operations
    // -----------------------------------------------------------------------

    /// Maximum number of registers to request in a single Modbus read.
    /// The GivEnergy WiFi/Ethernet dongle has a limited frame buffer and will
    /// return fewer registers than requested if this is exceeded.
    const MAX_REGISTERS_PER_READ: u16 = 60;

    /// Inter-request delay to avoid overwhelming the GivEnergy dongle.
    /// The dongle has a very slow processor and limited frame buffer.
    /// GivTCP uses DEFAULT_SLEEP = 0.5s between every register page read;
    /// we match that 500ms to give the dongle breathing room, especially
    /// after firmware updates that can slow Modbus response times.
    pub const INTER_REQUEST_DELAY_DEFAULT: Duration = Duration::from_millis(500);
    /// Inter-request delay for three-phase models (more blocks per cycle).
    /// Matches the single-phase delay — givTCP uses the same 500ms regardless
    /// of model, and three-phase models read 15+ blocks so need the same
    /// per-block spacing.
    pub const INTER_REQUEST_DELAY_3PH: Duration = Duration::from_millis(500);

    /// Read a block of registers (input or holding).
    ///
    /// If `count` exceeds [`MAX_REGISTERS_PER_READ`], the read is split into
    /// multiple sub-requests and the results are concatenated. Every response
    /// must contain the complete requested chunk; missing registers are a
    /// protocol error rather than values that can safely be invented.
    pub async fn read_registers(
        &mut self,
        register_type: RegisterType,
        start: u16,
        count: u16,
    ) -> Result<Vec<u16>, ClientError> {
        let mut all_values = Vec::with_capacity(count as usize);
        let mut offset: u16 = 0;

        while offset < count {
            let remaining = count - offset;
            let chunk_size = remaining.min(Self::MAX_REGISTERS_PER_READ);
            let chunk_start = start + offset;

            // Pause between chunks to let the dongle catch up
            if offset > 0 {
                tokio::time::sleep(self.inter_request_delay).await;
            }

            let chunk_values = self
                .read_registers_raw(register_type, chunk_start, chunk_size)
                .await?;
            all_values.extend_from_slice(&chunk_values);

            offset += chunk_size;
        }

        // Truncate to the originally requested count (safety)
        all_values.truncate(count as usize);
        Ok(all_values)
    }

    /// Probe a single register block at a specific slave address with a
    /// short timeout and no retries.
    ///
    /// Designed for meter/CT discovery where the probed slave likely doesn't
    /// exist — a single attempt with a tight timeout avoids blocking the
    /// startup sequence for tens of seconds per non-existent address.
    ///
    /// Temporarily overrides `self.timeout` for the duration of the call,
    /// then restores it. Uses exactly one attempt (no stale-retry loop).
    pub async fn probe_registers_at_slave(
        &mut self,
        slave: u8,
        register_type: RegisterType,
        start: u16,
        count: u16,
        probe_timeout: Duration,
    ) -> Result<Vec<u16>, ClientError> {
        let original_slave = self.slave;
        let original_timeout = self.timeout;
        self.slave = slave;
        self.timeout = probe_timeout;

        let request =
            framer::build_read_request(&self.serial, self.slave, register_type, start, count);
        let expected_fc = register_type.function_code();
        let key = ResponseKey::from_request(self.slave, expected_fc, start, count);

        let result = match self.send_and_await_response(request, key).await {
            Ok(decoded) => Self::parse_register_response(&decoded, count),
            Err(e) => Err(e),
        };

        self.slave = original_slave;
        self.timeout = original_timeout;
        result
    }

    /// Read registers at a specific slave address, without mutating `self.slave`.
    ///
    /// Used for battery BMS probing where we need to address different
    /// slave addresses (0x32–0x37) without affecting the model-specific slave
    /// used by the main poll cycle.
    pub async fn read_registers_at_slave(
        &mut self,
        slave: u8,
        register_type: RegisterType,
        start: u16,
        count: u16,
    ) -> Result<Vec<u16>, ClientError> {
        let original = self.slave;
        self.slave = slave;
        let result = self.read_registers(register_type, start, count).await;
        self.slave = original;
        result
    }

    /// Maximum number of retries when a stale response is received.
    const MAX_STALE_RETRIES: u8 = 4;

    /// Internal: read a single chunk of registers (no splitting).
    ///
    /// Also tolerates stale responses from the dongle — if the function code
    /// doesn't match, the response is from a previous request that arrived
    /// late. In that case we discard it and retry.
    async fn read_registers_raw(
        &mut self,
        register_type: RegisterType,
        start: u16,
        count: u16,
    ) -> Result<Vec<u16>, ClientError> {
        let expected_fc = register_type.function_code();

        for attempt in 0..=Self::MAX_STALE_RETRIES {
            let request =
                framer::build_read_request(&self.serial, self.slave, register_type, start, count);
            let key = ResponseKey::from_request(self.slave, expected_fc, start, count);

            if attempt == 0 {
                tracing::debug!(
                    "Reading {} {}..{} ({} regs) from slave 0x{:02X}",
                    if matches!(register_type, RegisterType::Input) {
                        "IR"
                    } else {
                        "HR"
                    },
                    start,
                    start + count - 1,
                    count,
                    self.slave,
                );
            }

            match self.send_and_await_response(request, key).await {
                Ok(decoded) => match Self::parse_register_response(&decoded, count) {
                    Ok(values) => return Ok(values),
                    Err(ClientError::InvalidResponse(message))
                        if attempt < Self::MAX_STALE_RETRIES =>
                    {
                        tracing::debug!(
                            attempt = attempt + 1,
                            max_attempts = Self::MAX_STALE_RETRIES + 1,
                            error = %message,
                            "Short or malformed register response, retrying"
                        );
                        tokio::time::sleep(Self::RETRY_DELAY).await;
                        continue;
                    }
                    Err(error) => return Err(error),
                },
                Err(ClientError::Timeout) => {
                    // A pure timeout (no bytes at all within the generous
                    // per-request window). Distinguish two cases:
                    //
                    // 1. Stale frame in buffer: the consumer received a
                    //    wrong-key frame (updating `last_rx_instant`) but
                    //    our real response hasn't arrived yet. Retrying
                    //    gives the dongle a chance to send the correct
                    //    response. Retry up to MAX_STALE_RETRIES times.
                    //
                    // 2. Zombie dongle: no bytes at all (last_rx_instant
                    //    is stale or None). Re-sending identical requests
                    //    only multiplies the wait — fail fast so the poll
                    //    loop's connection-lost / inactivity-watchdog /
                    //    back-off logic can take over.
                    let recently_active = self
                        .last_activity_age()
                        .is_some_and(|age| age < Duration::from_secs(10));
                    if recently_active && attempt < Self::MAX_STALE_RETRIES {
                        tokio::time::sleep(Self::RETRY_DELAY).await;
                        continue;
                    }
                    return Err(ClientError::Timeout);
                }
                Err(ClientError::InvalidResponse(msg))
                    if attempt < Self::MAX_STALE_RETRIES && msg.contains("code 67") =>
                {
                    tokio::time::sleep(Self::RETRY_DELAY).await;
                    continue;
                }
                err @ Err(ClientError::NotConnected) | err @ Err(ClientError::SendFailed(_)) => {
                    // Dead connection — fail fast instead of retrying 4× with 500ms delays.
                    return Err(match err {
                        Err(e) => e,
                        _ => unreachable!(),
                    });
                }
                Err(_) if attempt < Self::MAX_STALE_RETRIES => {
                    tokio::time::sleep(Self::RETRY_DELAY).await;
                    continue;
                }
                Err(e) => return Err(e),
            }
        }

        Err(ClientError::InvalidResponse(
            "exhausted retries".to_string(),
        ))
    }

    /// Extract the base register and returned register count from a decoded
    /// read response frame.
    fn response_register_metadata(decoded: &DecodedFrame) -> Result<(u16, u16), ClientError> {
        let payload = &decoded.payload;
        const MIN_INNER_LEN: usize = framer::SERIAL_LEN + 4;

        if payload.len() < MIN_INNER_LEN {
            return Err(ClientError::InvalidResponse(format!(
                "response payload too short: need at least {} bytes for inner header, got {}",
                MIN_INNER_LEN,
                payload.len()
            )));
        }

        let inner = &payload[framer::SERIAL_LEN..];
        let resp_base_register = u16::from_be_bytes([inner[0], inner[1]]);
        let resp_register_count = u16::from_be_bytes([inner[2], inner[3]]);
        Ok((resp_base_register, resp_register_count))
    }

    /// Parse register values from a decoded read response frame.
    fn parse_register_response(
        decoded: &DecodedFrame,
        count: u16,
    ) -> Result<Vec<u16>, ClientError> {
        let payload = &decoded.payload;
        let (base_register, resp_register_count) = Self::response_register_metadata(decoded)?;

        let inner = &payload[framer::SERIAL_LEN..];
        let resp_register_count = resp_register_count as usize;

        let reg_data = &inner[4..];
        let expected_count = count as usize;
        let available_count = reg_data.len() / 2;
        let actual_count = resp_register_count.min(available_count);

        if actual_count < expected_count {
            tracing::debug!(
                base_register,
                actual_count,
                expected_count,
                advertised_count = resp_register_count,
                payload_bytes = reg_data.len(),
                "Short register response"
            );
            return Err(ClientError::InvalidResponse(format!(
                "short register response at {base_register}: got {actual_count}/{expected_count} registers"
            )));
        }

        let mut values = Vec::with_capacity(expected_count);
        // as_chunks requires a length that is a multiple of N; truncating to
        // the exact byte range we need sidesteps the panic on odd lengths
        // (chunks_exact previously just dropped the trailing byte).
        for chunk in reg_data[..expected_count * 2].as_chunks::<2>().0 {
            values.push(u16::from_be_bytes(*chunk));
        }

        Ok(values)
    }

    /// Decide the retry/exhaustion action for a Modbus exception received on
    /// attempt `attempt` (0-indexed) out of `max_attempts`. `is_busy` is true
    /// for the code-67 "dongle busy" exception, which keeps its longer 2 s
    /// gap and its acknowledge-on-exhaust semantics.
    fn write_exception_action(
        attempt: u8,
        max_attempts: u8,
        is_busy: bool,
    ) -> WriteExceptionAction {
        if attempt + 1 < max_attempts {
            WriteExceptionAction::Retry {
                gap: if is_busy {
                    Duration::from_secs(2)
                } else {
                    Self::RETRY_DELAY
                },
            }
        } else if is_busy {
            WriteExceptionAction::Acknowledged
        } else {
            WriteExceptionAction::Fail
        }
    }

    /// Write a single holding register (transparent function code 6).
    ///
    /// Per the givenergy-modbus reference library, writes use:
    ///   - Transparent function code **6** (Write Single Register), NOT 0x10
    ///   - Device address **0x11** (inverter setup address), NOT 0x32
    ///   - One register per request (no batching)
    ///
    /// The CRC/check field is the normal transparent-frame CRC over
    /// `device_address + function_code + register + value`, appended by
    /// [`framer::encode_frame`]. Do not append a second write-specific CRC:
    /// real dongles silently ignore those malformed 36-byte write frames.
    ///
    /// Handles stale read responses and dongle-busy exceptions (code 67)
    /// with automatic retries.
    pub async fn write_register(&mut self, register: u16, value: u16) -> Result<(), ClientError> {
        if self
            .write_device
            .is_some_and(|device| !device.accepts_write(register))
        {
            tracing::warn!(
                register,
                value,
                "Write refused: this model doesn't take this register (a Gateway passes \
                 nothing to the battery; HR 31-32 isn't a slot on one-slot models)"
            );
            return Err(ClientError::WriteRefused(register));
        }
        let inner_function: u8 = 6;
        let request = Self::build_write_register_request(&self.serial, self.slave, register, value);
        let key = ResponseKey::from_request(self.slave, inner_function, register, 1);

        let max_attempts: u8 = 6;

        for attempt in 0..max_attempts {
            match self
                .send_and_await_response(request.clone(), key.clone())
                .await
            {
                Ok(decoded) => {
                    if decoded.payload.len() < 14 {
                        return Err(ClientError::InvalidResponse(format!(
                            "write response payload too short: need at least 14 bytes, got {}",
                            decoded.payload.len()
                        )));
                    }
                    // FC6 (Write Single Register) echoes back both the
                    // register address AND the value written. We must verify
                    // both: a frame echoing the correct register but a
                    // wrong value indicates the write did not commit (the
                    // dongle has been observed to return such partial acks
                    // during firmware updates or under load). Checking only
                    // the register would silently accept corruption.
                    let inner = &decoded.payload[10..];
                    let resp_register = u16::from_be_bytes([inner[0], inner[1]]);
                    let resp_value = u16::from_be_bytes([inner[2], inner[3]]);
                    if resp_register != register || resp_value != value {
                        if attempt + 1 < max_attempts {
                            tracing::debug!(
                                "Write at {register} got mismatch (reg {resp_register}, val {resp_value}), retrying"
                            );
                            tokio::time::sleep(Self::RETRY_DELAY).await;
                            continue;
                        }
                        return Err(ClientError::InvalidResponse(format!(
                            "write acknowledgment mismatch: register {} vs {}, value {} vs {}",
                            resp_register, register, resp_value, value
                        )));
                    }
                    tracing::debug!("Write ack: register {register} = {value} (0x{value:04X})");
                    return Ok(());
                }
                // Retry on ANY Modbus exception, not just the documented
                // code-67 "dongle busy". GivEnergy dongles also emit
                // spurious non-standard codes (e.g. code 0 observed on Gen3
                // hybrids when writing the SOC reserve, issue #245) that are
                // transient — the next attempt usually lands. Code 67 keeps its
                // longer 2s gap and its "treat as acknowledged" exhaustion
                // behaviour (the dongle may have applied the write); other
                // codes use the standard retry gap and surface a real error
                // if every attempt is rejected. The decision is centralised in
                // [`Self::write_exception_action`] so it can be unit-tested
                // without the real (slow) retry sleeps.
                Err(ClientError::InvalidResponse(msg)) if msg.starts_with("Modbus exception") => {
                    let is_busy = msg.contains("code 67");
                    match Self::write_exception_action(attempt, max_attempts, is_busy) {
                        WriteExceptionAction::Retry { gap } => {
                            tracing::debug!(
                                "Write at {register} got exception ({msg}), retrying ({}/{})",
                                attempt + 1,
                                max_attempts
                            );
                            tokio::time::sleep(jittered_retry_gap(gap, retry_entropy(attempt)))
                                .await;
                            continue;
                        }
                        WriteExceptionAction::Acknowledged => {
                            tracing::warn!(
                                "Write at {register} got exception 67 after {max_attempts} retries — treating as acknowledged"
                            );
                            return Ok(());
                        }
                        WriteExceptionAction::Fail => {
                            tracing::warn!(
                                "Write at {register} rejected after {max_attempts} retries: {msg}"
                            );
                            return Err(ClientError::InvalidResponse(msg));
                        }
                    }
                }
                Err(ClientError::Timeout) if attempt + 1 < max_attempts => {
                    tracing::debug!(
                        "Write at {register} timed out, retrying ({}/{})",
                        attempt + 1,
                        max_attempts
                    );
                    tokio::time::sleep(Self::RETRY_DELAY).await;
                    continue;
                }
                Err(e) => return Err(e),
            }
        }

        Err(ClientError::InvalidResponse(
            "exhausted write retries".to_string(),
        ))
    }

    /// Build a single-register write request frame.
    ///
    /// The payload passed to `encode_frame` is only register + value. The
    /// transparent-protocol CRC/check is appended by `encode_frame` over the
    /// full inner PDU (`0x11 0x06 register value`), matching givenergy-modbus.
    fn build_write_register_request(serial: &str, slave: u8, register: u16, value: u16) -> Vec<u8> {
        let mut payload = Vec::with_capacity(4);
        payload.extend_from_slice(&register.to_be_bytes());
        payload.extend_from_slice(&value.to_be_bytes());
        framer::encode_frame(serial, slave, 0x06, &payload)
    }

    /// Read blocks with per-block retry on timeout.
    ///
    /// Unlike a naive block read (which would fail the entire read on the
    /// first block error), this method retries individual blocks that time
    /// out. Only hard TCP errors (connection lost, send/receive failure)
    /// propagate up immediately — timeouts are retried up to `max_retries`
    /// times per block.
    ///
    /// This matches the GivEnergy dongle's behaviour: it sometimes pauses
    /// between responses but recovers if re-prompted. Tearing down the TCP
    /// connection on a timeout is unnecessary and costly (warmup + model
    /// re-detection + grace period).
    pub async fn read_blocks_resilient(
        &mut self,
        blocks: &'static [RegisterBlock],
        max_retries: u8,
    ) -> Result<Vec<BlockRead>, ClientError> {
        let mut results = Vec::with_capacity(blocks.len());

        for (i, block) in blocks.iter().enumerate() {
            if i > 0 {
                tokio::time::sleep(self.inter_request_delay).await;
            }

            let reg_type = match block.register_type {
                super::registers::RegisterType::Input => RegisterType::Input,
                super::registers::RegisterType::Holding => RegisterType::Holding,
            };

            let mut last_err: Option<ClientError> = None;
            for attempt in 0..=max_retries {
                if attempt > 0 {
                    tracing::debug!(
                        block = block.name,
                        attempt = attempt + 1,
                        max = max_retries + 1,
                        "Retrying block read after timeout"
                    );
                    tokio::time::sleep(Self::RETRY_DELAY).await;
                }

                let t0 = std::time::Instant::now();
                match self
                    .read_registers(reg_type, block.start, block.count)
                    .await
                {
                    Ok(data) => {
                        tracing::debug!(
                            block = block.name,
                            start = block.start,
                            count = block.count,
                            received = data.len(),
                            elapsed_ms = t0.elapsed().as_millis() as u64,
                            "Block read OK"
                        );
                        results.push(BlockRead { block, data });
                        last_err = None;
                        break;
                    }
                    Err(e) => {
                        tracing::debug!(
                            block = block.name,
                            error = %e,
                            attempt = attempt + 1,
                            "Block read attempt failed"
                        );
                        // Hard TCP errors propagate immediately — no point
                        // retrying a dead (or never-established) socket.
                        if e.is_hard_failure() {
                            return Err(e);
                        }
                        last_err = Some(e);
                    }
                }
            }

            // If all retries exhausted, propagate the last error.
            if let Some(e) = last_err {
                return Err(e);
            }
        }

        Ok(results)
    }

    /// Read standard blocks plus any model-specific extended blocks.
    ///
    /// If `device_type` is provided, reads the extra blocks appropriate for
    /// that inverter model (e.g. HR 240-299 for Gen3, HR 300-359 for AC).
    /// If extra blocks fail, they're silently skipped — the standard blocks
    /// are still returned. This is because extended blocks may not be
    /// supported by all firmware versions of a given model.
    ///
    /// Standard blocks are read with per-block retry on timeout
    /// ([`read_blocks_resilient`]) so a single slow block doesn't fail the
    /// entire poll cycle. The three dashboard-critical 1000-range input blocks
    /// are also retried and remain fatal after retry, preventing partial
    /// snapshots with zero PV/grid/battery readings. Other model-specific
    /// blocks use a single non-fatal attempt.
    pub async fn read_all_with_extras(
        &mut self,
        device_type: Option<&crate::inverter::model::DeviceType>,
        prefilled_device_type: Option<&crate::inverter::model::DeviceType>,
        gateway_scope: GatewayPollScope,
    ) -> Result<Vec<BlockRead>, ClientError> {
        // Three-phase models read all real-time telemetry from the
        // IR(1000-1414) range, making input_0_59 and input_180_183
        // redundant. The Gateway likewise reads all telemetry from its own
        // IR(1600-1859) aggregation bank. Both use the lean HR-only standard
        // set to save ~300 ms per cycle and reduce timeout exposure.
        //
        // `device_type` is the *confirmed* model (set by the decoder on the
        // first successful poll). For a *known* Gateway startup — when the
        // persisted serial starts with "GW" — `prefilled_device_type` lets
        // the caller pick the lean standard set on the very first poll too,
        // before the decoder has had a chance to confirm. Model-specific
        // blocks are still gated on the confirmed `device_type` (not the
        // prefill) so a reflash that changes model identity still drives a
        // normal detection re-poll.
        let standard_blocks = preview_standard_blocks(device_type, prefilled_device_type);
        // Use resilient read for standard blocks — a single slow block
        // is retried rather than failing the entire poll cycle.
        let mut results = self.read_blocks_resilient(standard_blocks, 2).await?;

        if let Some(dt) = device_type {
            // The first three 1000-range input blocks provide PV, grid/load and
            // battery readings. Publishing without any one of them would turn
            // core dashboard values into misleading zeros. Retry each once;
            // if one remains unavailable, fail this poll so the caller keeps
            // the previous complete snapshot.
            if dt.needs_three_phase_input_blocks() {
                tokio::time::sleep(self.inter_request_delay).await;
                results.extend(
                    self.read_blocks_resilient(
                        super::registers::THREE_PHASE_CRITICAL_INPUT_BLOCKS,
                        1,
                    )
                    .await?,
                );
            }

            for block in model_specific_blocks_in_poll_order(dt, gateway_scope) {
                if dt.needs_three_phase_input_blocks()
                    && super::registers::THREE_PHASE_CRITICAL_INPUT_BLOCKS
                        .iter()
                        .any(|critical| {
                            critical.register_type == block.register_type
                                && critical.start == block.start
                                && critical.count == block.count
                        })
                {
                    continue;
                }

                // Pause between blocks to let the dongle catch up.
                tokio::time::sleep(self.inter_request_delay).await;

                let reg_type = match block.register_type {
                    super::registers::RegisterType::Input => RegisterType::Input,
                    super::registers::RegisterType::Holding => RegisterType::Holding,
                };

                let t0 = std::time::Instant::now();
                match self
                    .read_registers(reg_type, block.start, block.count)
                    .await
                {
                    Ok(data) => {
                        tracing::debug!(
                            block = block.name,
                            start = block.start,
                            count = block.count,
                            received = data.len(),
                            elapsed_ms = t0.elapsed().as_millis() as u64,
                            "Model-specific block read OK"
                        );
                        results.push(BlockRead { block, data });
                    }
                    Err(e) => {
                        tracing::debug!(
                            block = block.name,
                            error = %e,
                            "Model-specific block read skipped (non-fatal)"
                        );
                        // Continue — model-specific blocks are optional.
                    }
                }
            }
        }

        Ok(results)
    }
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
pub(crate) mod tests {
    #![allow(dead_code)]
    use super::*;

    /// `RETRY_DELAY` is the single knob for every transient-failure retry
    /// gap. Pin its value so a future tweak trips this test and forces the
    /// author to re-read the rationale on the constant itself — mirrors the
    /// `warmup_matches_steady_state_poll_retries` pin in `poll.rs`.
    #[test]
    fn retry_delay_default_is_pinned() {
        assert_eq!(
            ModbusClient::RETRY_DELAY,
            Duration::from_millis(500),
            "RETRY_DELAY changed — confirm the new value is sane across all \
             seven retry sites (liveness_probe, read_registers_raw x3, \
             write_register x2, read_blocks_resilient) and update this pin"
        );
    }

    // -----------------------------------------------------------------------
    // Parsing register data from raw payload bytes
    // -----------------------------------------------------------------------

    /// Helper to simulate the payload-decode logic that `read_registers`
    /// performs: given a byte-count byte followed by big-endian u16 pairs,
    /// extract the register values.
    fn parse_read_payload(payload: &[u8], expected_count: u16) -> Result<Vec<u16>, ClientError> {
        if payload.is_empty() {
            return Err(ClientError::InvalidResponse(
                "read response payload is empty".to_string(),
            ));
        }

        let byte_count = payload[0] as usize;
        let expected_bytes = expected_count as usize * 2;

        if byte_count != expected_bytes {
            return Err(ClientError::InvalidResponse(format!(
                "byte count mismatch: header says {}, expected {}",
                byte_count, expected_bytes
            )));
        }

        if payload.len() < 1 + expected_bytes {
            return Err(ClientError::InvalidResponse(format!(
                "payload too short: got {} bytes, need {}",
                payload.len(),
                1 + expected_bytes
            )));
        }

        let data_bytes = &payload[1..=expected_bytes];
        let mut values = Vec::with_capacity(expected_count as usize);
        for chunk in data_bytes.as_chunks::<2>().0 {
            values.push(u16::from_be_bytes(*chunk));
        }

        Ok(values)
    }

    #[test]
    fn parse_single_register() {
        // byte_count=2, one register: 0x1234
        let payload = vec![0x02, 0x12, 0x34];
        let values = parse_read_payload(&payload, 1).unwrap();
        assert_eq!(values, vec![0x1234]);
    }

    #[test]
    fn parse_multiple_registers() {
        // byte_count=4, two registers: 0xABCD, 0xEF01
        let payload = vec![0x04, 0xAB, 0xCD, 0xEF, 0x01];
        let values = parse_read_payload(&payload, 2).unwrap();
        assert_eq!(values, vec![0xABCD, 0xEF01]);
    }

    #[test]
    fn parse_zero_registers() {
        let payload = vec![0x00];
        let values = parse_read_payload(&payload, 0).unwrap();
        assert!(values.is_empty());
    }

    fn decoded_read_response(slave: u8, function: u8, base: u16, count: u16) -> DecodedFrame {
        let mut payload = Vec::new();
        payload.extend_from_slice(b"INV1234567");
        payload.extend_from_slice(&base.to_be_bytes());
        payload.extend_from_slice(&count.to_be_bytes());
        for i in 0..count {
            payload.extend_from_slice(&(base + i).to_be_bytes());
        }
        DecodedFrame {
            slave,
            function,
            payload,
        }
    }

    #[test]
    fn response_register_metadata_reads_base_and_count() {
        let decoded = decoded_read_response(0x32, 0x03, 80, 20);
        let metadata = ModbusClient::response_register_metadata(&decoded).unwrap();
        assert_eq!(metadata, (80, 20));
    }

    #[test]
    fn response_register_metadata_rejects_short_inner_header() {
        let decoded = DecodedFrame {
            slave: 0x11,
            function: 0x04,
            payload: vec![0; framer::SERIAL_LEN + 3],
        };

        let result = ModbusClient::response_register_metadata(&decoded);

        assert!(
            matches!(&result, Err(ClientError::InvalidResponse(message)) if message.contains("too short")),
            "a response without the complete base/count header must be rejected, got {result:?}"
        );
    }

    #[test]
    fn write_register_request_has_single_transparent_crc() {
        let frame = ModbusClient::build_write_register_request("WG2301G167", 0x11, 27, 1);

        // 6-byte MBAP + 28-byte transparent payload. The earlier malformed
        // implementation appended an extra write-specific CRC and produced a
        // 36-byte frame with MBAP len 30, which real dongles ignored.
        assert_eq!(frame.len(), 34);
        assert_eq!(u16::from_be_bytes([frame[4], frame[5]]), 28);
        assert_eq!(&frame[26..32], &[0x11, 0x06, 0x00, 0x1B, 0x00, 0x01]);

        let expected_crc = framer::crc16_modbus(&frame[26..32]);
        assert_eq!(&frame[32..34], &expected_crc.to_le_bytes());

        let decoded = framer::decode_frame(&frame).unwrap();
        assert_eq!(decoded.slave, 0x11);
        assert_eq!(decoded.function, 0x06);
        assert_eq!(decoded.payload, vec![0x00, 0x1B, 0x00, 0x01]);
    }

    #[test]
    fn parse_register_response_rejects_short_advertised_count() {
        let decoded = decoded_read_response(0x32, 0x03, 80, 2);
        let result = ModbusClient::parse_register_response(&decoded, 20);
        assert!(
            matches!(&result, Err(ClientError::InvalidResponse(message)) if message.contains("short")),
            "a short response must be rejected, got {result:?}"
        );
    }

    #[test]
    fn parse_register_response_rejects_short_payload() {
        let mut payload = Vec::new();
        payload.extend_from_slice(b"INV1234567");
        payload.extend_from_slice(&80u16.to_be_bytes());
        payload.extend_from_slice(&60u16.to_be_bytes());
        for value in 80u16..120 {
            payload.extend_from_slice(&value.to_be_bytes());
        }
        let decoded = DecodedFrame {
            slave: 0x32,
            function: 0x03,
            payload,
        };

        let result = ModbusClient::parse_register_response(&decoded, 60);
        assert!(
            matches!(&result, Err(ClientError::InvalidResponse(message)) if message.contains("short")),
            "a payload shorter than its advertised count must be rejected, got {result:?}"
        );
    }

    #[test]
    fn parse_sixty_registers() {
        let mut payload = vec![120u8]; // byte count = 60 * 2
        for i in 0u16..60 {
            payload.extend_from_slice(&i.to_be_bytes());
        }
        let values = parse_read_payload(&payload, 60).unwrap();
        assert_eq!(values.len(), 60);
        for (i, &v) in values.iter().enumerate() {
            assert_eq!(v, i as u16);
        }
    }

    #[test]
    fn parse_empty_payload_is_error() {
        let result = parse_read_payload(&[], 1);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, ClientError::InvalidResponse(_)));
    }

    #[test]
    fn parse_wrong_byte_count_is_error() {
        // byte_count says 4 but we expect 1 register (2 bytes)
        let payload = vec![0x04, 0x12, 0x34];
        let result = parse_read_payload(&payload, 1);
        assert!(result.is_err());
    }

    #[test]
    fn parse_truncated_payload_is_error() {
        // byte_count says 4 but only 3 bytes follow
        let payload = vec![0x04, 0x12, 0x34];
        let result = parse_read_payload(&payload, 2);
        assert!(result.is_err());
    }

    // -----------------------------------------------------------------------
    // Error variant construction
    // -----------------------------------------------------------------------

    #[test]
    fn error_variants_construct_and_format() {
        let e = ClientError::NotConnected;
        assert_eq!(format!("{e}"), "Not connected");

        let e = ClientError::AlreadyConnected;
        assert_eq!(format!("{e}"), "Already connected");

        let e = ClientError::ConnectionFailed("refused".to_string());
        assert!(format!("{e}").contains("refused"));

        let e = ClientError::SendFailed("broken pipe".to_string());
        assert!(format!("{e}").contains("broken pipe"));

        let e = ClientError::ReceiveFailed("eof".to_string());
        assert!(format!("{e}").contains("eof"));

        let e = ClientError::Timeout;
        assert_eq!(format!("{e}"), "Timeout");

        let e = ClientError::FrameError("bad crc".to_string());
        assert!(format!("{e}").contains("bad crc"));

        let e = ClientError::InvalidResponse("unexpected".to_string());
        assert!(format!("{e}").contains("unexpected"));
    }

    #[test]
    fn connection_loss_predicate_excludes_never_connected() {
        // "Lost" means an established session died. `NotConnected` is the
        // pre-connection state — alerting or reconnect logic keyed on
        // `is_connection_lost` must not treat "never connected" as "the
        // connection dropped" (code-review CRITICAL).
        assert!(!ClientError::NotConnected.is_connection_lost());
        assert!(ClientError::SendFailed("broken pipe".to_string()).is_connection_lost());
        assert!(ClientError::ReceiveFailed("eof".to_string()).is_connection_lost());
        // Transient failures are not connection loss either.
        assert!(!ClientError::Timeout.is_connection_lost());
        assert!(!ClientError::FrameError("bad crc".to_string()).is_connection_lost());
    }

    #[test]
    fn hard_failure_predicate_includes_never_connected() {
        // The retry loops must still abort on a client that never connected —
        // retrying a read that cannot succeed just burns attempts.
        assert!(ClientError::NotConnected.is_hard_failure());
        assert!(ClientError::SendFailed("broken pipe".to_string()).is_hard_failure());
        assert!(ClientError::ReceiveFailed("eof".to_string()).is_hard_failure());
        assert!(!ClientError::Timeout.is_hard_failure());
    }

    #[test]
    fn jittered_retry_gap_stays_within_base_to_double_base() {
        // The applied retry sleep must be at least the policy gap (never
        // retry sooner than decided) and strictly less than double it (bounded
        // worst-case wait), for any entropy input.
        let base = Duration::from_millis(2000);
        for entropy in [0u64, 1, 12345, 1_999_999_999, u64::MAX] {
            let gap = jittered_retry_gap(base, entropy);
            assert!(gap >= base, "entropy {entropy} produced {gap:?} < base");
            assert!(
                gap < base * 2,
                "entropy {entropy} produced {gap:?} >= 2x base"
            );
        }
        // Deterministic for a given entropy…
        assert_eq!(jittered_retry_gap(base, 42), jittered_retry_gap(base, 42));
        // …and actually spreads across the interval.
        assert_ne!(jittered_retry_gap(base, 0), jittered_retry_gap(base, 1));
        assert_ne!(
            jittered_retry_gap(base, u64::MAX),
            jittered_retry_gap(base, 0)
        );
    }

    #[test]
    fn jittered_retry_gap_handles_zero_base() {
        // A zero base must not divide by zero when computing the spread.
        assert_eq!(jittered_retry_gap(Duration::ZERO, u64::MAX), Duration::ZERO);
    }

    // -----------------------------------------------------------------------
    // Client construction & state
    // -----------------------------------------------------------------------

    #[test]
    fn new_client_is_disconnected() {
        let client = ModbusClient::new("192.168.1.100", 8899, "SA12345678");
        assert!(!client.is_connected());
        assert_eq!(client.host, "192.168.1.100");
        assert_eq!(client.port, 8899);
        assert_eq!(client.serial, "SA12345678");
    }

    #[test]
    fn set_slave_changes_address() {
        let mut client = ModbusClient::new("10.0.0.1", 8899, "SN0001");
        assert_eq!(client.slave, 0x11);
        assert_eq!(client.slave_address(), 0x11);
        client.set_slave(0x31);
        assert_eq!(client.slave, 0x31);
        assert_eq!(client.slave_address(), 0x31);
    }

    #[test]
    fn set_timeout_changes_duration() {
        let mut client = ModbusClient::new("10.0.0.1", 8899, "SN0001");
        let new_timeout = Duration::from_secs(10);
        let mut consumer_timeout = client.timeout_update.subscribe();
        client.set_timeout(new_timeout);
        assert_eq!(client.timeout, new_timeout);
        assert!(consumer_timeout.has_changed().unwrap());
        assert_eq!(*consumer_timeout.borrow_and_update(), new_timeout);
    }

    // -----------------------------------------------------------------------
    // Register type conversion
    // -----------------------------------------------------------------------

    #[test]
    fn register_type_function_codes_match() {
        assert_eq!(RegisterType::Holding.function_code(), 0x03);
        assert_eq!(RegisterType::Input.function_code(), 0x04);
    }

    #[test]
    fn standard_poll_blocks_are_accessible() {
        assert_eq!(STANDARD_POLL_BLOCKS.len(), 4);
        assert_eq!(STANDARD_POLL_BLOCKS[0].name, "input_0_59");
        // Input 180 block now reads IR(180-183) to include the Gen1-authoritative
        // alternative daily battery energy registers.
        assert_eq!(STANDARD_POLL_BLOCKS[3].start, 180);
        assert_eq!(STANDARD_POLL_BLOCKS[3].count, 4);
    }

    #[test]
    fn three_phase_standard_poll_blocks_omit_redundant_inputs() {
        assert_eq!(STANDARD_POLL_BLOCKS_3PH.len(), 2);
        assert_eq!(STANDARD_POLL_BLOCKS_3PH[0].name, "holding_0_59");
        assert_eq!(STANDARD_POLL_BLOCKS_3PH[1].name, "holding_60_119");
        // No input register blocks — telemetry comes from IR 1000+
        assert!(STANDARD_POLL_BLOCKS_3PH
            .iter()
            .all(|b| b.register_type != super::super::registers::RegisterType::Input));
    }

    #[test]
    fn inter_request_delay_is_adjustable() {
        let mut client = ModbusClient::new("10.0.0.1", 8899, "SN0001");
        assert_eq!(
            client.inter_request_delay,
            ModbusClient::INTER_REQUEST_DELAY_DEFAULT
        );
        client.set_inter_request_delay(ModbusClient::INTER_REQUEST_DELAY_3PH);
        assert_eq!(
            client.inter_request_delay,
            ModbusClient::INTER_REQUEST_DELAY_3PH
        );
    }

    #[test]
    fn three_phase_model_specific_poll_order_reads_dashboard_inputs_first() {
        use crate::inverter::model::DeviceType;

        let blocks =
            model_specific_blocks_in_poll_order(&DeviceType::ThreePhase, GatewayPollScope::Fast);
        let names: Vec<&str> = blocks.iter().map(|b| b.name).collect();

        assert!(names.starts_with(&[
            "input_1000_1059",
            "input_1060_1119",
            "input_1120_1179",
            "input_1180_1239",
            "input_1240_1299",
            "input_1300_1359",
            "input_1360_1413",
        ]));
        assert!(names.contains(&"holding_240_299"));
        assert!(names.contains(&"holding_1080_1124"));
    }

    /// Both reference libraries read HR 1000-1119 for AC three-phase
    /// (givenergy-modbus `caps.is_three_phase`, GivTCP `add_regs` family '6'),
    /// and HEM decodes HR 1002/1063/1078 from it, so the block must stay in
    /// the poll set — ahead of the HR 1080-1124 bank — for every
    /// 1000-range-layout family.
    #[test]
    fn ac_three_phase_polls_the_hr1000_high_config_block() {
        use crate::inverter::model::DeviceType;

        for dt in [DeviceType::ThreePhase, DeviceType::ACThreePhase] {
            let blocks = model_specific_blocks_in_poll_order(&dt, GatewayPollScope::Detail);
            let names: Vec<&str> = blocks.iter().map(|b| b.name).collect();
            let high = names.iter().position(|n| *n == "holding_1000_1079");
            let config = names.iter().position(|n| *n == "holding_1080_1124");
            assert!(
                high.is_some() && config.is_some() && high < config,
                "{dt:?} must poll holding_1000_1079 before holding_1080_1124; got {names:?}"
            );
        }
        let ac3: Vec<&str> =
            model_specific_blocks_in_poll_order(&DeviceType::ACThreePhase, GatewayPollScope::Fast)
                .iter()
                .map(|b| b.name)
                .collect();
        assert!(ac3.contains(&"holding_300_359"), "AC config stays polled");
    }

    #[test]
    fn gateway_fast_poll_order_reads_only_live_gateway_blocks() {
        use crate::inverter::model::DeviceType;

        let blocks =
            model_specific_blocks_in_poll_order(&DeviceType::Gateway, GatewayPollScope::Fast);
        let names: Vec<&str> = blocks.iter().map(|b| b.name).collect();

        // Fast Gateway polls keep the live Status/Power/Battery fields fresh:
        // block 1 has solar/load/grid/fault/daily totals, block 2 has AIO
        // count + aggregate battery power, and block 4 has SOC/per-AIO power.
        assert_eq!(
            names,
            vec!["input_1600_1659", "input_1660_1719", "input_1780_1830"]
        );
        assert!(
            !names.contains(&"holding_2040_2075"),
            "Gateway fast polls must skip slow plant config read-back"
        );
    }

    #[test]
    fn gateway_detail_poll_order_reads_full_gateway_blocks_first() {
        use crate::inverter::model::DeviceType;

        let blocks =
            model_specific_blocks_in_poll_order(&DeviceType::Gateway, GatewayPollScope::Detail);
        let names: Vec<&str> = blocks.iter().map(|b| b.name).collect();

        // Detail polls still read the full Gateway aggregation bank and plant
        // holding block so serials, per-AIO energy detail and export-limit
        // read-back stay populated, just not on every poll.
        assert!(names.starts_with(&[
            "input_1600_1659",
            "input_1660_1719",
            "input_1720_1779",
            "input_1780_1830",
            "input_1831_1859",
        ]));
        // The Gateway keeps the single-phase schedule map (issue #149) and has
        // no registers in the three-phase control bank (HR 1080-1124). It
        // does answer HR 240-299, its own copy of the 10-slot schedule: the
        // fork's gateway_gaaa0014 captures read it 35 times without an
        // exception (charge targets 100, discharge targets 4), and GivTCP
        // shows it in parallel (issue #519). Detail polls read it.
        assert!(
            names.contains(&"holding_240_299"),
            "Gateway detail polls read its 10-slot schedule copy (HR 240-299)"
        );
        assert!(
            !names.contains(&"holding_1080_1124"),
            "Gateway must NOT poll the three-phase config block (HR 1080-1124)"
        );
        assert!(
            names.contains(&"holding_2040_2075"),
            "Gateway detail polls must read EMS/Gateway plant holding block"
        );
    }

    #[test]
    fn gateway_read_all_with_extras_uses_lean_standard_blocks() {
        use crate::inverter::model::DeviceType;

        // For Gateway, read_all_with_extras should use STANDARD_POLL_BLOCKS_3PH
        // (HR-only) rather than the full set, because IR 0-59 and IR 180-239
        // are unmapped on the Gateway.
        // We can't easily test the runtime switch, but we can verify the
        // condition function produces the right result.
        assert!(DeviceType::Gateway.needs_gateway_input_blocks());
        assert!(!DeviceType::Gateway.needs_three_phase_input_blocks());

        // Both three-phase and gateway should trigger the lean block selection
        // via the condition in read_all_with_extras.
        let condition_3ph = DeviceType::ThreePhase.needs_three_phase_input_blocks()
            || DeviceType::ThreePhase.needs_gateway_input_blocks();
        assert!(condition_3ph);

        let condition_gw = DeviceType::Gateway.needs_three_phase_input_blocks()
            || DeviceType::Gateway.needs_gateway_input_blocks();
        assert!(condition_gw);
    }

    /// `preview_standard_blocks` is the function the startup-log line uses to
    /// name the standard blocks the runtime will read on the next cycle. The
    /// lean-set selection must respect *either* the confirmed device type
    /// (post-detection) *or* the prefilled device type (pre-detection, when
    /// the serial prefix identifies the device as a Gateway) — otherwise the
    /// "Device model identified" log line for a freshly-detected Gateway
    /// would show the full IR 0-59 / IR 180-183 set even though the runtime
    /// would actually use the lean HR-only set on the very next cycle.
    #[test]
    fn preview_standard_blocks_uses_prefill_when_device_type_unconfirmed() {
        use crate::inverter::model::DeviceType;
        use crate::modbus::registers::{
            RegisterType, STANDARD_POLL_BLOCKS, STANDARD_POLL_BLOCKS_3PH,
        };

        // Compare two static slices by their block names + register type.
        // `RegisterBlock` doesn't derive `PartialEq` and the fat-pointer
        // addresses can differ between function-return and const-reference
        // views of the same underlying data, so a content-based comparison
        // is the reliable check.
        fn summarise(blocks: &[RegisterBlock]) -> Vec<(&'static str, &'static str)> {
            blocks
                .iter()
                .map(|b| (b.name, register_type_name(b.register_type)))
                .collect()
        }
        fn register_type_name(rt: RegisterType) -> &'static str {
            match rt {
                RegisterType::Input => "Input",
                RegisterType::Holding => "Holding",
            }
        }
        fn eq_set(a: &[RegisterBlock], b: &[RegisterBlock]) -> bool {
            summarise(a) == summarise(b)
        }

        // No device type, no prefill → full single-phase set.
        assert!(eq_set(
            preview_standard_blocks(None, None),
            STANDARD_POLL_BLOCKS
        ));

        // Confirmed device type is enough on its own to trigger lean.
        assert!(eq_set(
            preview_standard_blocks(Some(&DeviceType::Gateway), None),
            STANDARD_POLL_BLOCKS_3PH
        ));
        assert!(eq_set(
            preview_standard_blocks(Some(&DeviceType::ThreePhase), None),
            STANDARD_POLL_BLOCKS_3PH
        ));
        // Single-phase-layout models keep the full set when confirmed. Hybrid
        // HV Gen3 is included defensively because field firmware may expose
        // live telemetry in IR(0-59) while returning zeros from IR(1000+).
        assert!(eq_set(
            preview_standard_blocks(Some(&DeviceType::Gen2Hybrid), None),
            STANDARD_POLL_BLOCKS
        ));
        assert!(eq_set(
            preview_standard_blocks(Some(&DeviceType::HybridHvGen3), None),
            STANDARD_POLL_BLOCKS
        ));

        // The prefill-only case is the new behaviour: a known-Gateway serial
        // lets the runtime skip the wide IR 0-59 / IR 180-183 standard blocks
        // on the very first poll, before the decoder has confirmed anything.
        assert!(eq_set(
            preview_standard_blocks(None, Some(&DeviceType::Gateway)),
            STANDARD_POLL_BLOCKS_3PH
        ));
        // The lean-set trigger is the *union* of confirmed and prefilled
        // (whichever says "this is a Gateway or 3PH" wins). A reflash that
        // changes the confirmed type to a single-phase model still keeps
        // the lean set as long as the serial prefix still says Gateway —
        // both confirmed and prefill can independently drive the
        // standard-set selection. The trade-off: a non-Gateway firmware on
        // a Gateway serial would skip IR 0-59 reads and lose those
        // registers; the decoder still has `holding_0_59` for model
        // detection, so it's a graceful degradation rather than a failure.
        assert!(eq_set(
            preview_standard_blocks(Some(&DeviceType::Gen2Hybrid), Some(&DeviceType::Gateway)),
            STANDARD_POLL_BLOCKS_3PH
        ));
        // A non-Gateway, non-3PH prefill keeps the full set. (Doesn't
        // currently happen via the serial prefix, but pins the contract.)
        assert!(eq_set(
            preview_standard_blocks(None, Some(&DeviceType::Gen2Hybrid)),
            STANDARD_POLL_BLOCKS
        ));

        // Belt-and-braces: the lean set must not request any input registers.
        for dt in [
            DeviceType::Gateway,
            DeviceType::ThreePhase,
            DeviceType::ACThreePhase,
        ] {
            let lean = preview_standard_blocks(Some(&dt), None);
            assert!(
                lean.iter().all(|b| b.register_type != RegisterType::Input),
                "{dt:?} should use the lean HR-only standard set, got {lean:?}"
            );
        }
    }

    /// `preview_model_specific_blocks` drives the new
    /// `model_specific_blocks = ?…` field in the "Device model identified" log
    /// line. For a freshly-detected Gateway the runtime runs its first
    /// model-aware poll with `Detail` scope (the `gateway_detail_poll_countdown`
    /// starts at 0, which maps to `Detail`), so the log must show the full
    /// IR 1600-1859 bank plus the EMS plant holding block — not the lean "fast"
    /// subset. The old log line emitted `extra_blocks=[]` for the Gateway
    /// because `extra_poll_blocks()` is empty; this test pins the fix.
    #[test]
    fn preview_model_specific_blocks_for_gateway_logs_full_detail_set() {
        use crate::inverter::model::DeviceType;
        use crate::modbus::registers::RegisterType;

        let names: Vec<&str> =
            preview_model_specific_blocks(&DeviceType::Gateway, GatewayPollScope::Detail)
                .iter()
                .map(|b| b.name)
                .collect();

        // The full IR 1600-1859 bank, in ascending order.
        assert!(
            names.contains(&"input_1600_1659"),
            "first model-aware Gateway poll should read the live input_1600_1659 block; got {names:?}"
        );
        assert!(names.contains(&"input_1660_1719"));
        assert!(names.contains(&"input_1720_1779"));
        assert!(names.contains(&"input_1780_1830"));
        assert!(names.contains(&"input_1831_1859"));
        // Plant config block is part of the detail scope.
        assert!(
            names.contains(&"holding_2040_2075"),
            "Gateway detail polls must read the EMS plant holding block; got {names:?}"
        );
        // The charge/discharge limits live at HR 313/314 on the Gateway.
        assert!(
            names.contains(&"holding_300_359"),
            "Gateway detail polls must read the HR 313/314 limits; got {names:?}"
        );
        // The Gateway keeps its own copy of the 10-slot schedule at HR
        // 240-299, which GivTCP reads (issue #519). It changes only on user
        // action, so it is read on detail polls alone.
        assert!(
            names.contains(&"holding_240_299"),
            "Gateway detail polls must read its 10-slot schedule; got {names:?}"
        );
        // No three-phase extras for a Gateway.
        assert!(!names.contains(&"holding_1080_1124"));

        // Belt-and-braces: every block should be a register type the runtime
        // can actually request.
        for b in preview_model_specific_blocks(&DeviceType::Gateway, GatewayPollScope::Detail) {
            assert!(
                matches!(b.register_type, RegisterType::Input | RegisterType::Holding),
                "unexpected register type on Gateway model-specific block {b:?}"
            );
        }
    }

    /// The fast (non-detail) Gateway scope intentionally drops two of the
    /// five IR 1600-1859 blocks and skips the EMS plant holding block, to
    /// reduce steady-state dongle load (the slow fields are carried forward
    /// from the last detail poll). The startup log uses `Detail` scope
    /// because that's the very first model-aware poll's actual scope, but
    /// `preview_model_specific_blocks` should still produce the correct
    /// fast set for callers that ask.
    #[test]
    fn preview_model_specific_blocks_for_gateway_fast_scope_omits_slow_blocks() {
        use crate::inverter::model::DeviceType;

        let names: Vec<&str> =
            preview_model_specific_blocks(&DeviceType::Gateway, GatewayPollScope::Fast)
                .iter()
                .map(|b| b.name)
                .collect();

        // Fast scope keeps only the three live IR blocks.
        assert!(names.contains(&"input_1600_1659"));
        assert!(names.contains(&"input_1660_1719"));
        assert!(names.contains(&"input_1780_1830"));
        // Slow detail blocks are NOT in the fast set.
        assert!(
            !names.contains(&"holding_240_299"),
            "fast scope must skip the Gateway's schedule copy"
        );
        assert!(
            !names.contains(&"input_1720_1779"),
            "fast scope must skip per-AIO discharge detail"
        );
        assert!(
            !names.contains(&"input_1831_1859"),
            "fast scope must skip per-AIO serials"
        );
        assert!(
            !names.contains(&"holding_2040_2075"),
            "fast scope must skip EMS plant holding"
        );
    }

    /// For non-Gateway models the model-specific block list comes from
    /// `extra_poll_blocks()`. The helper should surface those unchanged.
    #[test]
    fn preview_model_specific_blocks_for_gen3_returns_extended_slots() {
        use crate::inverter::model::DeviceType;

        let names: Vec<&str> =
            preview_model_specific_blocks(&DeviceType::Gen3Hybrid, GatewayPollScope::Fast)
                .iter()
                .map(|b| b.name)
                .collect();

        assert_eq!(names, vec!["holding_240_299"]);
    }
    #[test]
    fn ac_coupled_model_specific_poll_order_still_reads_ac_config() {
        use crate::inverter::model::DeviceType;

        let blocks =
            model_specific_blocks_in_poll_order(&DeviceType::ACCoupled, GatewayPollScope::Fast);
        let names: Vec<&str> = blocks.iter().map(|b| b.name).collect();

        assert_eq!(names, vec!["holding_300_359"]);
    }

    // =======================================================================
    // Mock GivEnergy dongle server
    // =======================================================================
    //
    // Simulates the real dongle's behavior over TCP — returns configurable
    // response sequences per-request so tests can exercise the full retry
    // and stale-frame logic.

    use std::sync::Arc;
    use tokio::net::TcpListener;

    /// Programmed response for a single request.
    #[derive(Clone)]
    pub(crate) enum MockResponse {
        /// Send this frame as-is.
        Raw(Vec<u8>),
        /// Simulate a read response with the given slave/function/base/data.
        ReadResponse {
            slave: u8,
            function: u8,
            base: u16,
            data: Vec<u16>,
        },
        /// Simulate a Modbus exception (function code with high bit set).
        Exception {
            slave: u8,
            function: u8, // will be OR'd with 0x80
            code: u8,
        },
    }

    impl MockResponse {
        fn encode(&self) -> Vec<u8> {
            match self {
                MockResponse::Raw(frame) => frame.clone(),
                MockResponse::ReadResponse {
                    slave,
                    function,
                    base,
                    data,
                } => build_read_response(*slave, *function, *base, data),
                MockResponse::Exception {
                    slave,
                    function,
                    code,
                } => build_exception_response(*slave, *function | 0x80, *code),
            }
        }
    }

    /// Build a GivEnergy-wrapped read response frame.
    ///
    /// Uses the real `encode_frame` from the framer so the format matches
    /// what the client expects exactly.
    fn build_read_response(slave: u8, function: u8, base_register: u16, data: &[u16]) -> Vec<u8> {
        // Build the inner Modbus-style payload: serial(10) + base(2) + count(2) + register_data
        let mut payload = Vec::new();
        payload.extend_from_slice(b"TEST123456"); // 10-byte serial
        payload.extend_from_slice(&base_register.to_be_bytes());
        payload.extend_from_slice(&(data.len() as u16).to_be_bytes());
        for val in data {
            payload.extend_from_slice(&val.to_be_bytes());
        }
        // `encode_frame` wraps with GivEnergy header + CRC
        crate::modbus::framer::encode_frame("TEST123456", slave, function, &payload)
    }

    /// Build a GivEnergy-wrapped Modbus exception response.
    fn build_exception_response(slave: u8, function_with_error: u8, code: u8) -> Vec<u8> {
        // Real GivEnergy dongles embed the 10-byte serial in ALL transparent
        // responses, including exceptions. The exception code follows the
        // serial prefix (byte offset 10 in the inner payload).
        // Note: real exception frames omit base_register and register_count,
        // so from_response() returns None for these — the consumer task
        // has a fallback scan by (slave, function & 0x7F).
        let mut payload = Vec::with_capacity(11);
        payload.extend_from_slice(b"TEST123456"); // 10-byte serial prefix
        payload.push(code);
        crate::modbus::framer::encode_frame("TEST123456", slave, function_with_error, &payload)
    }

    /// Read and discard one complete GivEnergy request frame (6-byte MBAP
    /// header + length-prefixed body) from the mock stream. Used by the
    /// liveness-probe retry tests to simulate a dongle that receives but
    /// ignores a request (so the client times out and retries).
    async fn read_and_discard_one_request(stream: &mut tokio::net::TcpStream) {
        let mut header = [0u8; 6];
        if tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut header))
            .await
            .is_err()
        {
            return;
        }
        let length = u16::from_be_bytes([header[4], header[5]]) as usize;
        let mut rest = vec![0u8; length];
        let mut read = 0usize;
        while read < length {
            match tokio::time::timeout(Duration::from_secs(5), stream.read(&mut rest[read..])).await
            {
                Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                Ok(Ok(n)) => read += n,
            }
        }
    }

    /// Run a mock server that replies to each request with the next response
    /// from `responses` (cycling if there are fewer responses than requests).
    async fn run_mock_server(listener: TcpListener, responses: Arc<Vec<MockResponse>>) {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut idx = 0usize;

        loop {
            // Read the 6-byte MBAP header.
            let mut header = [0u8; 6];
            if tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut header))
                .await
                .is_err()
            {
                break;
            }
            let length = u16::from_be_bytes([header[4], header[5]]) as usize;

            // Read the body (may need multiple reads).
            let mut rest = vec![0u8; length];
            let mut read = 0usize;
            while read < length {
                match tokio::time::timeout(Duration::from_secs(5), stream.read(&mut rest[read..]))
                    .await
                {
                    Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                    Ok(Ok(n)) => read += n,
                }
            }
            if read < length {
                break; // incomplete frame
            }

            // Respond
            let response = &responses[idx % responses.len()];
            idx += 1;

            let frame = response.encode();
            if stream.write_all(&frame).await.is_err() {
                break;
            }
        }
    }

    // =======================================================================
    // Integration tests — simulate real dongle behavior over TCP
    // =======================================================================

    /// Helper: start a mock server and connect a client to it.
    /// Returns (port, server_handle, client).
    pub(crate) async fn setup_client_with_server(
        responses: Vec<MockResponse>,
    ) -> (u16, tokio::task::JoinHandle<()>, ModbusClient) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let responses = Arc::new(responses);
        let server_handle = tokio::spawn(async move {
            run_mock_server(listener, responses).await;
        });

        let mut client = ModbusClient::new("127.0.0.1", port, "TEST123456");
        client.set_timeout(Duration::from_millis(500));
        client.connect().await.unwrap();

        (port, server_handle, client)
    }

    // -------------------------------------------------------------------
    // End-to-end pipeline (Gap 2, Layer B): real wire-format TCP responses
    // → read_all_with_extras → decode_snapshot → sanitize_snapshot.
    //
    // Every other test in this module stops at `read_blocks_resilient`
    // returning `Vec<BlockRead>`, and the decoder tests synthesize BlockRead
    // directly. Nothing connects the framer/MBAP/CRC transport to decode to
    // sanitize. These do — over a scripted multi-block server sequence — and
    // catch composition bugs (wire-format mismatch, base-register pairing,
    // sign-convention loss) that per-layer tests cannot.
    // -------------------------------------------------------------------

    /// Build the input_0_59 (60-register) response with realistic grid-connected
    /// baseline values plus the supplied per-string solar totals (IR(17) tenths)
    /// and pv1 power (IR(18) W). Holding blocks are zero (decode to defaults).
    fn input_response_0_59(pv1_today_tenths: u16, pv1_power_w: u16) -> MockResponse {
        let mut data = vec![0u16; 60];
        data[5] = 2300; // 230.0 V grid
        data[13] = 5000; // 50.0 Hz
        data[17] = pv1_today_tenths; // today_solar source (tenths)
        data[18] = pv1_power_w; // p_pv1 (W)
                                // A live string carries current (P = V×I); the decode-time dormant-
                                // string guard keys off current, so non-zero PV power must be paired
                                // with non-zero current to survive decode (issue #261).
        data[8] = if pv1_power_w > 0 { 100 } else { 0 }; // i_pv1 (/10 A)
        data[59] = 50; // soc 50%
        MockResponse::ReadResponse {
            slave: 0x11,
            function: 0x04,
            base: 0,
            data,
        }
    }

    fn holding_response(function: u8, base: u16, count: u16) -> MockResponse {
        MockResponse::ReadResponse {
            slave: 0x11,
            function,
            base,
            data: vec![0u16; count as usize],
        }
    }

    /// Two full poll cycles over the wire: a baseline (today_solar 5.0 kWh)
    /// followed by a spiked cycle (80.0 kWh). The spike must be held at the
    /// baseline by the sanitizer, proving TCP → decode → sanitize composition.
    #[tokio::test]
    async fn end_to_end_wire_decode_then_sanitize_holds_rate_spike() {
        use crate::inverter::decoder::decode_snapshot;
        use crate::inverter::sanitizer::{
            sanitize_snapshot, ConsecutiveSuspectCounts, DeltaCorrectionCounts, RateReleaseCounts,
        };

        // Cycle 1 (baseline): today_solar 5.0 kWh, 3 kW PV.
        let baseline = vec![
            input_response_0_59(50, 3000), // IR(17)=50 tenths → 5.0 kWh
            holding_response(0x03, 0, 60),
            holding_response(0x03, 60, 60),
            MockResponse::ReadResponse {
                slave: 0x11,
                function: 0x04,
                base: 180,
                data: vec![0u16; 4],
            },
        ];
        // Cycle 2 (spike): today_solar 80.0 kWh, same PV power.
        let spike = vec![
            input_response_0_59(800, 3000), // IR(17)=800 tenths → 80.0 kWh
            holding_response(0x03, 0, 60),
            holding_response(0x03, 60, 60),
            MockResponse::ReadResponse {
                slave: 0x11,
                function: 0x04,
                base: 180,
                data: vec![0u16; 4],
            },
        ];

        let mut all = baseline;
        all.extend(spike);
        let (_port, _server, mut client) = setup_client_with_server(all).await;

        // --- Cycle 1: decode the baseline over the wire ---
        let blocks1 = client
            .read_all_with_extras(None, None, GatewayPollScope::Fast)
            .await
            .unwrap();
        assert_eq!(blocks1.len(), 4, "all four standard blocks read");
        let prev = decode_snapshot(&blocks1);
        assert_eq!(prev.soc, 50, "soc decodes from IR(59) over the wire");
        assert_eq!(
            prev.solar_power, 3000,
            "solar_power decodes from IR(18) over the wire"
        );
        assert_eq!(
            prev.today_solar_kwh, 5.0,
            "today_solar decodes from IR(17) over the wire"
        );

        // --- Cycle 2: decode the spike, then sanitize against cycle 1 ---
        let blocks2 = client
            .read_all_with_extras(None, None, GatewayPollScope::Fast)
            .await
            .unwrap();
        let mut snap = decode_snapshot(&blocks2);
        assert_eq!(
            snap.today_solar_kwh, 80.0,
            "fixture: the spiked cycle must decode to 80.0"
        );

        let mut pending_mode = None;
        let mut delta_corrections = DeltaCorrectionCounts::default();
        let mut suspect_counts = ConsecutiveSuspectCounts::default();
        let mut rate_release = RateReleaseCounts::default();
        let sanitized = sanitize_snapshot(
            &mut snap,
            Some(&prev),
            false,
            &mut pending_mode,
            &mut delta_corrections,
            &mut suspect_counts,
            &mut rate_release,
        );

        assert!(
            sanitized,
            "a 5 → 80 kWh single-poll jump (read over the wire) must trip the delta check"
        );
        assert_eq!(
            snap.today_solar_kwh, 5.0,
            "the wire-decoded spike must be held at the previous value"
        );
        // `_server` detaches when the test ends; awaiting it would block on
        // the mock's 5 s read-timeout after the client drops.
    }

    #[tokio::test]
    async fn happy_path_single_read() {
        // Server returns correct IR 0-19 response
        let data: Vec<u16> = (0..20).collect();
        let responses = vec![MockResponse::ReadResponse {
            slave: 0x11,
            function: 0x04,
            base: 0,
            data,
        }];

        let (_port, server, mut client) = setup_client_with_server(responses).await;

        let result = client
            .read_registers(RegisterType::Input, 0, 20)
            .await
            .unwrap();

        assert_eq!(result.len(), 20);
        assert_eq!(result[0], 0);
        assert_eq!(result[19], 19);

        server.await.unwrap();
    }

    #[tokio::test]
    async fn wrong_slave_response_triggers_retry_and_succeeds() {
        // First response: wrong slave (battery 0x35 instead of inverter 0x11)
        // Second response: correct
        let wrong_data: Vec<u16> = (100..120).collect(); // data, but from wrong device
        let correct_data: Vec<u16> = (0..20).collect();

        let responses = vec![
            MockResponse::ReadResponse {
                slave: 0x35,
                function: 0x04,
                base: 200,
                data: wrong_data,
            },
            MockResponse::ReadResponse {
                slave: 0x11,
                function: 0x04,
                base: 0,
                data: correct_data,
            },
        ];

        let (_port, server, mut client) = setup_client_with_server(responses).await;

        let result = client
            .read_registers(RegisterType::Input, 0, 20)
            .await
            .unwrap();

        assert_eq!(result.len(), 20);
        assert_eq!(result[0], 0);
        assert_eq!(result[19], 19);

        server.await.unwrap();
    }

    #[tokio::test]
    async fn wrong_slave_all_retries_exhausted_returns_error() {
        // All 5 responses (4 stale retries + 1 initial) have wrong slave
        let wrong_data: Vec<u16> = (100..120).collect();
        let responses = vec![MockResponse::ReadResponse {
            slave: 0x35,
            function: 0x04,
            base: 200,
            data: wrong_data,
        }];

        let (_port, server, mut client) = setup_client_with_server(responses).await;

        let err = client
            .read_registers(RegisterType::Input, 0, 20)
            .await
            .unwrap_err();

        assert!(
            matches!(&err, ClientError::Timeout),
            "Expected timeout after all retries exhausted, got: {}",
            err
        );

        server.await.unwrap();
    }

    #[tokio::test]
    async fn code_67_busy_triggers_retry_and_succeeds() {
        let data: Vec<u16> = (0..20).collect();
        let responses = vec![
            MockResponse::Exception {
                slave: 0x11,
                function: 0x04,
                code: 67,
            },
            MockResponse::ReadResponse {
                slave: 0x11,
                function: 0x04,
                base: 0,
                data,
            },
        ];

        let (_port, server, mut client) = setup_client_with_server(responses).await;

        // With the producer/consumer pattern, code 67 is caught in
        // read_registers_raw's retry loop. It retries and gets the
        // correct response.
        let result = client.read_registers(RegisterType::Input, 0, 20).await;
        assert!(
            result.is_ok(),
            "Expected success after code 67 retry, got: {:?}",
            result
        );

        server.await.unwrap();
    }

    #[tokio::test]
    async fn stale_frame_behind_correct_frame_in_buffer() {
        // The dongle has TWO responses buffered: a stale response from a
        // previous request (wrong register range) and the correct response.
        // The correct response is behind the stale one.
        //
        // With sequential read: first read gets the stale frame, retries
        // and drains → second read gets the correct one.

        let correct_data: Vec<u16> = (0..20).collect();
        // Stale response for a DIFFERENT request (base 200 instead of 0)
        let stale_data: Vec<u16> = (200..220).collect();

        let responses = vec![
            MockResponse::ReadResponse {
                slave: 0x11,
                function: 0x04,
                base: 200,
                data: stale_data,
            },
            MockResponse::ReadResponse {
                slave: 0x11,
                function: 0x04,
                base: 0,
                data: correct_data,
            },
        ];

        let (_port, server, mut client) = setup_client_with_server(responses).await;

        let result = client
            .read_registers(RegisterType::Input, 0, 20)
            .await
            .unwrap();

        // Should get the correct data after the stale frame is consumed
        assert_eq!(result.len(), 20);
        assert_eq!(result[0], 0);

        server.await.unwrap();
    }

    #[tokio::test]
    async fn multiple_wrong_slave_frames_in_buffer_then_correct() {
        // Battery modules at 0x34, 0x35 respond before inverter at 0x11.
        // All three responses are buffered in the dongle's TCP output.
        let correct_data: Vec<u16> = (0..20).collect();

        let responses = vec![
            MockResponse::ReadResponse {
                slave: 0x34,
                function: 0x04,
                base: 100,
                data: (100..120).collect(),
            },
            MockResponse::ReadResponse {
                slave: 0x35,
                function: 0x04,
                base: 200,
                data: (200..220).collect(),
            },
            MockResponse::ReadResponse {
                slave: 0x11,
                function: 0x04,
                base: 0,
                data: correct_data,
            },
        ];

        let (_port, server, mut client) = setup_client_with_server(responses).await;

        let result = client
            .read_registers(RegisterType::Input, 0, 20)
            .await
            .unwrap();

        assert_eq!(result.len(), 20);
        assert_eq!(result[0], 0);

        server.await.unwrap();
    }

    #[tokio::test]
    async fn code_67_followed_by_multiple_wrong_slave_then_correct() {
        // The worst case: dongle busy, then battery module responses,
        // then finally the correct inverter response.
        let correct_data: Vec<u16> = (0..20).collect();

        let responses = vec![
            MockResponse::Exception {
                slave: 0x11,
                function: 0x04,
                code: 67,
            },
            MockResponse::ReadResponse {
                slave: 0x34,
                function: 0x04,
                base: 100,
                data: (100..120).collect(),
            },
            MockResponse::ReadResponse {
                slave: 0x35,
                function: 0x04,
                base: 200,
                data: (200..220).collect(),
            },
            MockResponse::ReadResponse {
                slave: 0x11,
                function: 0x04,
                base: 0,
                data: correct_data,
            },
        ];

        let (_port, server, mut client) = setup_client_with_server(responses).await;

        // Producer/consumer: code 67 triggers retry, wrong-slave frames are
        // dropped, correct response is received.
        let result = client.read_registers(RegisterType::Input, 0, 20).await;
        assert!(
            result.is_ok(),
            "Expected success after code 67 + wrong-slave + correct, got: {:?}",
            result
        );

        server.await.unwrap();
    }

    #[tokio::test]
    async fn heartbeat_is_absorbed_by_consumer() {
        // The dongle sends a heartbeat before the response. The consumer must
        // answer it (echo) so the connection stays alive, and transparently
        // route the subsequent read response to the caller.

        // Build a minimal heartbeat frame.
        let mut heartbeat = vec![0x59, 0x59, 0x00, 0x01, 0x00, 0x00, 0x01, 0x01];
        let len = 2u16; // minimum: unit(1) + function(1)
        heartbeat[4..6].copy_from_slice(&len.to_be_bytes());

        let correct_data: Vec<u16> = (0..20).collect();

        let responses = vec![
            // Heartbeat request from dongle — consumer echoes it back.
            MockResponse::Raw(heartbeat.clone()),
            // Correct read response (sent after the mock reads our echo).
            MockResponse::ReadResponse {
                slave: 0x11,
                function: 0x04,
                base: 0,
                data: correct_data,
            },
        ];

        let (_port, server, mut client) = setup_client_with_server(responses).await;

        let result = client.read_registers(RegisterType::Input, 0, 20).await;

        // The consumer echoed the heartbeat, so the mock advanced to the read
        // response and the call succeeds. Without the echo, this would time
        // out (the mock would block waiting for the client's second frame).
        assert!(
            result.is_ok(),
            "heartbeat not answered — read failed: {result:?}"
        );
        assert_eq!(result.unwrap().len(), 20);

        server.await.unwrap();
    }

    #[tokio::test]
    async fn consumer_answers_heartbeat_with_echo() {
        // Regression test for the dropped-heartbeat bug: the consumer must
        // echo each heartbeat request back to the dongle, otherwise the
        // socket is torn down after 3 missed heartbeats (~9 min). This uses
        // a raw server (not the response-driven mock) to capture the exact
        // bytes the client sends in response to an unsolicited heartbeat.
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        // Heartbeat request frame the dongle sends (0x5959 MBAP + function 0x01).
        let mut heartbeat = vec![0x59, 0x59, 0x00, 0x01, 0x00, 0x00, 0x01, 0x01];
        let len = 2u16; // minimum: unit(1) + function(1)
        heartbeat[4..6].copy_from_slice(&len.to_be_bytes());
        let expected_echo = heartbeat.clone();

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            // Dongle sends the heartbeat request.
            stream.write_all(&heartbeat).await.unwrap();
            // Read back whatever the client sends in response.
            let mut echo = vec![0u8; heartbeat.len()];
            stream.read_exact(&mut echo).await.unwrap();
            echo
        });

        let mut client = ModbusClient::new("127.0.0.1", port, "TEST123456");
        client.set_timeout(Duration::from_millis(500));
        client.connect().await.unwrap();

        // The consumer runs in the background and should echo the heartbeat.
        // No read is issued from the client, so the only outbound bytes are the
        // heartbeat response. Bound the wait so a missing echo fails fast
        // instead of hanging.
        let echo = tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("server timed out — consumer did not echo the heartbeat")
            .expect("server task panicked");
        assert_eq!(
            echo, expected_echo,
            "consumer must echo the heartbeat back byte-for-byte"
        );

        client.disconnect().await;
    }

    #[tokio::test]
    async fn finish_consumer_drops_pending_responders_immediately() {
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let connected = Arc::new(AtomicBool::new(true));
        let (tx, rx) = oneshot::channel();
        let key =
            super::ResponseKey::from_request(0x11, RegisterType::Input.function_code(), 0, 20);
        pending.lock().await.insert(key, tx);

        ModbusClient::finish_consumer(pending.clone(), connected.clone()).await;
        assert!(
            rx.await.is_err(),
            "consumer must wake pending callers on exit"
        );
        assert!(pending.lock().await.is_empty());
        assert!(!connected.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn disconnected_request_does_not_leave_pending_key() {
        let mut client = ModbusClient::new("127.0.0.1", 8899, "TEST123456");
        let key =
            super::ResponseKey::from_request(0x11, RegisterType::Input.function_code(), 0, 20);

        let result = client.send_and_await_response(Vec::new(), key).await;

        assert!(matches!(result, Err(ClientError::NotConnected)));
        assert!(
            client.pending.lock().await.is_empty(),
            "a rejected disconnected request must not poison its response key"
        );
    }

    /// Regression test for the duplicate-in-flight-request guard added to
    /// `send_and_await_response`. The guard uses `HashMap::entry()` to
    /// reject a second `insert` under an already-occupied key, rather than
    /// silently overwriting the previous sender (which would cause the
    /// first caller's `rx` to drop and the first request to fail with a
    /// phantom `NotConnected`).
    ///
    /// All current call paths are sequential, so the guard is a defensive
    /// check — a duplicate key here means either a programming error
    /// (concurrent dispatch introduced in a refactor) or a stale entry
    /// from a previous timed-out request. Both should be surfaced, not
    /// swallowed.
    #[tokio::test]
    async fn duplicate_in_flight_request_is_rejected() {
        let correct_data: Vec<u16> = (0..20).collect();
        let responses = vec![MockResponse::ReadResponse {
            slave: 0x11,
            function: 0x04,
            base: 0,
            data: correct_data,
        }];

        let (_port, server, mut client) = setup_client_with_server(responses).await;

        // Use the production ResponseKey (the local one in this test module
        // has different method names — it pre-dates the refactor that added
        // the production type at the top of the file).
        let key =
            super::ResponseKey::from_request(0x11, RegisterType::Input.function_code(), 0, 20);

        // Manually occupy the pending map with a sender under the key we
        // will use. This simulates an in-flight request from a concurrent
        // caller (the scenario the guard is defending against).
        let (occupied_tx, _occupied_rx) = oneshot::channel::<DecodedFrame>();
        client.pending.lock().await.insert(key.clone(), occupied_tx);

        // A second send_and_await_response for the same key must be rejected
        // with a clear "duplicate in-flight" error.
        let frame = framer::build_read_request("TEST123456", 0x11, RegisterType::Input, 0, 20);
        let result = client.send_and_await_response(frame, key.clone()).await;
        match result {
            Err(ClientError::InvalidResponse(msg)) => {
                assert!(
                    msg.contains("duplicate in-flight"),
                    "guard error must mention 'duplicate in-flight', got: {msg}"
                );
            }
            other => panic!("expected duplicate-in-flight error, got: {other:?}"),
        }

        // Once the occupied entry is removed (simulating the original
        // request resolving or timing out), a fresh send_and_await_response
        // for the same key must succeed normally.
        client.pending.lock().await.remove(&key);
        let frame2 = framer::build_read_request("TEST123456", 0x11, RegisterType::Input, 0, 20);
        let result2 = client.send_and_await_response(frame2, key).await;
        assert!(
            result2.is_ok(),
            "after the occupied entry is cleared, a fresh request must succeed, got: {:?}",
            result2
        );

        server.await.unwrap();
    }

    #[tokio::test]
    async fn split_register_read_reassembles_correctly() {
        // Reading 60 registers as a single request.
        let data: Vec<u16> = (0..60).collect();

        let responses = vec![MockResponse::ReadResponse {
            slave: 0x11,
            function: 0x04,
            base: 0,
            data,
        }];

        let (_port, server, mut client) = setup_client_with_server(responses).await;

        let result = client
            .read_registers(RegisterType::Input, 0, 60)
            .await
            .unwrap();

        assert_eq!(result.len(), 60);
        assert_eq!(result[0], 0);
        assert_eq!(result[30], 30);
        assert_eq!(result[59], 59);

        server.await.unwrap();
    }

    // =======================================================================
    // read_blocks_resilient tests (read_blocks / read_all_standard were removed:
    // both were dead production code; every poll path — warmup and the main
    // loop — goes through read_blocks_resilient via read_all_with_extras.)
    // =======================================================================

    #[tokio::test]
    async fn read_blocks_resilient_succeeds_when_all_blocks_respond() {
        // All standard blocks respond on first attempt.
        let responses = vec![
            MockResponse::ReadResponse {
                slave: 0x11,
                function: 0x04,
                base: 0,
                data: (0..60).collect(),
            },
            MockResponse::ReadResponse {
                slave: 0x11,
                function: 0x03,
                base: 0,
                data: (100..160).collect(),
            },
            MockResponse::ReadResponse {
                slave: 0x11,
                function: 0x03,
                base: 60,
                data: (200..260).collect(),
            },
            MockResponse::ReadResponse {
                slave: 0x11,
                function: 0x04,
                base: 180,
                data: (500..504).collect(),
            },
        ];

        let (_port, server, mut client) = setup_client_with_server(responses).await;

        let blocks = client
            .read_blocks_resilient(STANDARD_POLL_BLOCKS, 2)
            .await
            .unwrap();
        assert_eq!(blocks.len(), 4);
        assert_eq!(blocks[0].data[0], 0);
        assert_eq!(blocks[1].data[0], 100);
        assert_eq!(blocks[3].data.len(), 4);

        server.await.unwrap();
    }

    #[tokio::test]
    async fn read_blocks_resilient_retries_on_timeout_then_succeeds() {
        // First block times out once, then succeeds on retry.
        // The mock server needs to handle the retry: it sees two requests
        // for the same block and responds to the second.

        // Use a custom server that delays the first response.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server_handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();

            // Read first request, delay, then respond.
            let mut header = [0u8; 6];
            tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut header))
                .await
                .unwrap()
                .unwrap();
            let length = u16::from_be_bytes([header[4], header[5]]) as usize;
            let mut rest = vec![0u8; length];
            let mut read = 0usize;
            while read < length {
                let n =
                    tokio::time::timeout(Duration::from_secs(5), stream.read(&mut rest[read..]))
                        .await
                        .unwrap()
                        .unwrap();
                read += n;
            }

            // Delay long enough to trigger a timeout on the first attempt
            // (client timeout is 500ms, so delay 600ms).
            tokio::time::sleep(Duration::from_millis(600)).await;

            // Now respond to the first block (input_0_59).
            let resp = build_read_response(0x11, 0x04, 0, &(0..60).collect::<Vec<_>>());
            stream.write_all(&resp).await.unwrap();

            // Read second request (retry of input_0_59) and respond immediately.
            tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut header))
                .await
                .unwrap()
                .unwrap();
            let length = u16::from_be_bytes([header[4], header[5]]) as usize;
            let mut rest = vec![0u8; length];
            let mut read = 0usize;
            while read < length {
                let n =
                    tokio::time::timeout(Duration::from_secs(5), stream.read(&mut rest[read..]))
                        .await
                        .unwrap()
                        .unwrap();
                read += n;
            }

            // Respond to the retry.
            let resp = build_read_response(0x11, 0x04, 0, &(0..60).collect::<Vec<_>>());
            stream.write_all(&resp).await.unwrap();

            // Read and respond to remaining standard blocks.
            for (func, base, _count) in &[(0x03u8, 0u16, 60u16), (0x03, 60, 60), (0x04, 180, 4)] {
                tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut header))
                    .await
                    .unwrap()
                    .unwrap();
                let length = u16::from_be_bytes([header[4], header[5]]) as usize;
                let mut rest = vec![0u8; length];
                let mut read = 0usize;
                while read < length {
                    let n = tokio::time::timeout(
                        Duration::from_secs(5),
                        stream.read(&mut rest[read..]),
                    )
                    .await
                    .unwrap()
                    .unwrap();
                    read += n;
                }
                let data: Vec<u16> = match *base {
                    0 => (100..160).collect(),
                    60 => (200..260).collect(),
                    180 => (500..504).collect(),
                    _ => vec![],
                };
                let resp = build_read_response(0x11, *func, *base, &data);
                stream.write_all(&resp).await.unwrap();
            }
        });

        let mut client = ModbusClient::new("127.0.0.1", port, "TEST123456");
        client.set_timeout(Duration::from_millis(500));
        client.connect().await.unwrap();

        let blocks = client
            .read_blocks_resilient(STANDARD_POLL_BLOCKS, 2)
            .await
            .unwrap();
        assert_eq!(blocks.len(), 4);
        assert_eq!(blocks[0].data[0], 0);

        server_handle.await.unwrap();
    }

    #[tokio::test]
    async fn read_blocks_resilient_propagates_hard_errors_immediately() {
        // A hard TCP error (NotConnected) should propagate immediately
        // without retrying.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let _server_handle = tokio::spawn(async move {
            // Accept but immediately drop — simulates connection refused
            let _ = listener.accept().await;
        });

        let mut client = ModbusClient::new("127.0.0.1", port, "TEST123456");
        client.set_timeout(Duration::from_millis(100));
        // Don't connect — client is in NotConnected state

        let result = client.read_blocks_resilient(STANDARD_POLL_BLOCKS, 2).await;
        assert!(
            result.is_err(),
            "read_blocks_resilient should fail with NotConnected when not connected"
        );
        match result {
            Err(ClientError::NotConnected) => {} // expected
            _ => panic!("Expected NotConnected error, got: {:?}", result),
        }
    }

    #[tokio::test]
    async fn read_blocks_resilient_exhausts_retries_on_persistent_timeout() {
        // A completely silent server — all retries should be exhausted
        // and the method should return Timeout.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server_handle = tokio::spawn(async move {
            let (mut _stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            loop {
                match tokio::time::timeout(Duration::from_secs(3), _stream.read(&mut buf)).await {
                    Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                    Ok(Ok(_)) => {}
                }
            }
        });

        let mut client = ModbusClient::new("127.0.0.1", port, "TEST123456");
        client.set_timeout(Duration::from_millis(100));
        client.connect().await.unwrap();

        let start = std::time::Instant::now();
        let result = client.read_blocks_resilient(STANDARD_POLL_BLOCKS, 2).await;
        let elapsed = start.elapsed();

        assert!(
            result.is_err(),
            "read_blocks_resilient should fail when server never responds"
        );
        // With max_retries=2, we should have 3 attempts × 100ms timeout +
        // 2 × 500ms retry delay = ~1300ms. Allow some margin.
        assert!(
            elapsed < Duration::from_secs(5),
            "read_blocks_resilient took too long ({elapsed:?}) — may have retried more than expected"
        );

        server_handle.await.unwrap();
    }

    #[tokio::test]
    async fn write_register_refuses_gateway_battery_registers_before_sending() {
        // Issue #428: a Gateway keeps its own copy of the battery settings.
        // The refusal comes before the connection check, so nothing is sent.
        let mut client = ModbusClient::new("127.0.0.1", 1, "");
        client.set_write_device(crate::inverter::model::DeviceType::Gateway);
        for reg in [94u16, 96, 110, 313, 318] {
            let err = client.write_register(reg, 1).await.unwrap_err();
            assert!(
                matches!(err, ClientError::WriteRefused(r) if r == reg),
                "HR {reg}: {err:?}"
            );
            assert!(!err.is_hard_failure(), "a refusal isn't a lost connection");
        }
        // Allowed Gateway registers reach the (absent) connection.
        for reg in [35u16, 163, 2071] {
            let err = client.write_register(reg, 1).await.unwrap_err();
            assert!(
                matches!(err, ClientError::NotConnected),
                "HR {reg}: {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn write_register_is_unrestricted_before_detection_and_on_an_aio() {
        let mut client = ModbusClient::new("127.0.0.1", 1, "");
        let err = client.write_register(96, 1).await.unwrap_err();
        assert!(matches!(err, ClientError::NotConnected), "{err:?}");
        client.set_write_device(crate::inverter::model::DeviceType::AllInOne6kW);
        let err = client.write_register(96, 1).await.unwrap_err();
        assert!(matches!(err, ClientError::NotConnected), "{err:?}");
    }

    #[tokio::test]
    async fn write_register_sends_correct_frame() {
        // Write response: serial(10) + register(2) + value(2) = 14 bytes
        let mut payload = Vec::with_capacity(14);
        payload.extend_from_slice(b"TEST123456"); // 10-byte serial
        payload.extend_from_slice(&[0x00u8, 0x1B]); // register 27
        payload.extend_from_slice(&[0x00u8, 0x01]); // value 1
        let response = crate::modbus::framer::encode_frame("TEST123456", 0x11, 0x06, &payload);

        let responses = vec![MockResponse::Raw(response)];

        let (_port, server, mut client) = setup_client_with_server(responses).await;

        let result = client.write_register(27, 1).await;
        assert!(result.is_ok(), "Write register failed: {:?}", result);

        server.await.unwrap();
    }

    #[tokio::test]
    async fn write_register_rejects_short_ack_payload() {
        // A write response must echo both the register and value. A truncated
        // echo must be rejected before either field is indexed.
        let mut payload = Vec::with_capacity(13);
        payload.extend_from_slice(b"TEST123456");
        payload.extend_from_slice(&[0x00u8, 0x1B]); // register 27
        payload.push(0x00); // missing the low byte of the echoed value
        let response = crate::modbus::framer::encode_frame("TEST123456", 0x11, 0x06, &payload);

        let responses = vec![MockResponse::Raw(response)];
        let (_port, server, mut client) = setup_client_with_server(responses).await;

        let result = client.write_register(27, 1).await;

        assert!(
            matches!(&result, Err(ClientError::InvalidResponse(message)) if message.contains("too short")),
            "a truncated write ack must be rejected, got {result:?}"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn write_register_rejects_value_mismatch() {
        // Regression: a write ack echoing the CORRECT register but a WRONG
        // value must not be accepted as success. The dongle has been seen to
        // return such partial acks under load; previously only the register
        // address was checked, so this silent corruption returned Ok.
        //
        // The mock cycles its single response across all 6 attempts.
        let mut payload = Vec::with_capacity(14);
        payload.extend_from_slice(b"TEST123456"); // 10-byte serial
        payload.extend_from_slice(&[0x00u8, 0x1B]); // register 27 (correct)
        payload.extend_from_slice(&[0x00u8, 0x02]); // value 2 (WRONG — wrote 1)
        let response = crate::modbus::framer::encode_frame("TEST123456", 0x11, 0x06, &payload);

        let responses = vec![MockResponse::Raw(response)];

        let (_port, server, mut client) = setup_client_with_server(responses).await;

        let result = client.write_register(27, 1).await;
        assert!(
            result.is_err(),
            "Write with a wrong-value ack must fail, got: {:?}",
            result
        );

        server.await.unwrap();
    }

    #[tokio::test]
    async fn write_register_retries_value_mismatch_then_succeeds() {
        // A first wrong-value ack should trigger a retry; a subsequent
        // correct-value ack should succeed. Responses cycle wrong, correct.
        let mut wrong = Vec::with_capacity(14);
        wrong.extend_from_slice(b"TEST123456");
        wrong.extend_from_slice(&[0x00u8, 0x1B]); // register 27
        wrong.extend_from_slice(&[0x00u8, 0x02]); // value 2 (wrong)
        let wrong_resp = crate::modbus::framer::encode_frame("TEST123456", 0x11, 0x06, &wrong);

        let mut correct = Vec::with_capacity(14);
        correct.extend_from_slice(b"TEST123456");
        correct.extend_from_slice(&[0x00u8, 0x1B]); // register 27
        correct.extend_from_slice(&[0x00u8, 0x01]); // value 1 (correct)
        let correct_resp = crate::modbus::framer::encode_frame("TEST123456", 0x11, 0x06, &correct);

        let responses = vec![
            MockResponse::Raw(wrong_resp),
            MockResponse::Raw(correct_resp),
        ];

        let (_port, server, mut client) = setup_client_with_server(responses).await;

        let result = client.write_register(27, 1).await;
        assert!(
            result.is_ok(),
            "Write should succeed after retry, got: {:?}",
            result
        );

        server.await.unwrap();
    }

    #[tokio::test]
    async fn write_register_retries_non_67_exception_then_succeeds() {
        // Regression for issue #245: GivEnergy dongles sometimes reject a
        // write with a spurious non-standard exception code (code 0 observed
        // on a Gen3 hybrid when writing the SOC reserve, HR 110). Such
        // exceptions are transient — the write lands on a retry. Previously
        // only code 67 was retried, so a code-0 rejection failed the write
        // immediately. Responses: exception (code 0), then a valid ack.
        let exception = MockResponse::Exception {
            slave: 0x11,
            function: 0x06,
            code: 0,
        };

        let mut payload = Vec::with_capacity(14);
        payload.extend_from_slice(b"TEST123456");
        payload.extend_from_slice(&[0x00u8, 0x6E]); // register 110 (HR_BATTERY_SOC_RESERVE)
        payload.extend_from_slice(&[0x00u8, 0x64]); // value 100
        let ack = crate::modbus::framer::encode_frame("TEST123456", 0x11, 0x06, &payload);

        let responses = vec![exception, MockResponse::Raw(ack)];

        let (_port, server, mut client) = setup_client_with_server(responses).await;

        let result = client.write_register(110, 100).await;
        assert!(
            result.is_ok(),
            "Write rejected with a non-67 exception must be retried, got: {:?}",
            result
        );

        server.await.unwrap();
    }

    #[tokio::test]
    async fn write_register_fails_after_exhausting_non_67_exception_retries() {
        // A register that the dongle keeps rejecting with a non-67 exception
        // (even after the full retry set) must surface a real error — unlike
        // code 67, which is treated as acknowledged once exhausted. The mock
        // cycles a single code-0 exception across all 6 attempts.
        let responses = vec![MockResponse::Exception {
            slave: 0x11,
            function: 0x06,
            code: 0,
        }];

        let (_port, _server, mut client) = setup_client_with_server(responses).await;

        let result = client.write_register(110, 100).await;
        let err = result.expect_err(
            "A persistently-rejected non-67 exception must fail the write, not return Ok",
        );
        let msg = err.to_string();
        assert!(
            msg.contains("code 0"),
            "Error must name the exception code, got: {msg}"
        );
    }

    #[tokio::test]
    async fn write_register_retries_code_67_then_succeeds() {
        // The code-67 "dongle busy" path keeps its retry behaviour even after
        // the retry match was broadened to all Modbus exceptions (issue #245):
        // a busy dongle is retried (using the longer 2s gap) and the write
        // succeeds once the dongle recovers. Responses: code 67, then a valid
        // ack. (Exhaustion of code 67 is still treated as acknowledged —
        // that 2-line branch is preserved but not exercised here to avoid a
        // ~10 s test; the read-path code_67_busy_triggers_retry_and_succeeds
        // test covers the same semantics for reads.)
        let exception = MockResponse::Exception {
            slave: 0x11,
            function: 0x06,
            code: 67,
        };

        let mut payload = Vec::with_capacity(14);
        payload.extend_from_slice(b"TEST123456");
        payload.extend_from_slice(&[0x00u8, 0x6E]); // register 110
        payload.extend_from_slice(&[0x00u8, 0x64]); // value 100
        let ack = crate::modbus::framer::encode_frame("TEST123456", 0x11, 0x06, &payload);

        let responses = vec![exception, MockResponse::Raw(ack)];

        let (_port, server, mut client) = setup_client_with_server(responses).await;

        let result = client.write_register(110, 100).await;
        assert!(
            result.is_ok(),
            "A code-67 busy write must be retried and succeed, got: {:?}",
            result
        );

        server.await.unwrap();
    }

    // -----------------------------------------------------------------------
    // write_exception_action: pure decision logic (no sleeps, instant tests).
    // Covers every branch of the Modbus-exception retry/exhaustion table,
    // including the code-67 "treat as acknowledged" path that would otherwise
    // need a ~10 s exhaustion test.
    // -----------------------------------------------------------------------

    #[test]
    fn write_exception_action_retries_busy_with_2s_gap() {
        // A code-67 (busy) exception with retries remaining uses the longer
        // 2 s gap.
        assert_eq!(
            ModbusClient::write_exception_action(0, 6, true),
            WriteExceptionAction::Retry {
                gap: Duration::from_secs(2)
            }
        );
    }

    #[test]
    fn write_exception_action_retries_non_busy_with_retry_delay() {
        // A non-67 exception (e.g. code 0) with retries remaining uses the
        // standard retry gap.
        assert_eq!(
            ModbusClient::write_exception_action(2, 6, false),
            WriteExceptionAction::Retry {
                gap: ModbusClient::RETRY_DELAY
            }
        );
    }

    #[test]
    fn write_exception_action_acknowledges_on_busy_exhaustion() {
        // When every retry has been consumed, a code-67 exception is treated
        // as acknowledged (the dongle may have applied the write) — NOT as a
        // failure. This is the distinctive behaviour preserved by the
        // broadened retry match (issue #245).
        assert_eq!(
            ModbusClient::write_exception_action(5, 6, true),
            WriteExceptionAction::Acknowledged
        );
    }

    #[test]
    fn write_exception_action_fails_on_non_busy_exhaustion() {
        // When every retry has been consumed, a non-67 exception surfaces a
        // real failure so the caller can report the rejected register.
        assert_eq!(
            ModbusClient::write_exception_action(5, 6, false),
            WriteExceptionAction::Fail
        );
    }

    // =======================================================================
    // probe_registers_at_slave tests
    // =======================================================================

    #[tokio::test]
    async fn probe_finds_meter_at_responding_slave() {
        // A meter at slave 0x03 responds with valid data.
        // probe_registers_at_slave should return the data with a single attempt.
        let meter_data: Vec<u16> = vec![
            2300, // V_phase_1 = 230.0V (>100V → valid)
            0, 0, 0, 0, 0, 0, 0,   // rest of IR 60-66
            100, // p_active_total (IR 68)
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ]; // 30 values
        assert_eq!(meter_data.len(), 30);

        let responses = vec![MockResponse::ReadResponse {
            slave: 0x03,
            function: 0x04,
            base: 60,
            data: meter_data.clone(),
        }];

        let (_port, _server, mut client) = setup_client_with_server(responses).await;

        let result = client
            .probe_registers_at_slave(0x03, RegisterType::Input, 60, 30, Duration::from_secs(3))
            .await;

        assert!(
            result.is_ok(),
            "probe should succeed when meter responds: {:?}",
            result
        );
        assert_eq!(result.unwrap()[0], 2300);
    }

    #[tokio::test]
    async fn probe_returns_error_for_non_responding_slave() {
        // No mock response configured for slave 0x05.
        // The probe should time out after the short probe_timeout (no retries).
        // We use a very short timeout to keep the test fast.
        let _responses: Vec<MockResponse> = vec![];

        // We need a server that accepts the connection but never responds.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server_handle = tokio::spawn(async move {
            let (mut _stream, _) = listener.accept().await.unwrap();
            // Read incoming frames but never respond — simulates a non-existent slave.
            let mut buf = [0u8; 1024];
            loop {
                match tokio::time::timeout(Duration::from_secs(2), _stream.read(&mut buf)).await {
                    Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                    Ok(Ok(_)) => {}
                }
            }
        });

        let mut client = ModbusClient::new("127.0.0.1", port, "TEST123456");
        client.set_timeout(Duration::from_secs(5)); // explicit non-default value (must survive probe)
        client.connect().await.unwrap();

        let start = std::time::Instant::now();
        let result = client
            .probe_registers_at_slave(
                0x05,
                RegisterType::Input,
                60,
                30,
                Duration::from_millis(200), // very short for test speed
            )
            .await;

        let elapsed = start.elapsed();

        assert!(
            result.is_err(),
            "probe should fail when slave doesn't respond"
        );
        // Single attempt: should be close to the probe_timeout, NOT 5× longer
        assert!(
            elapsed < Duration::from_secs(2),
            "probe should not retry — elapsed {elapsed:?} suggests retries occurred"
        );

        // Verify the original timeout was restored
        assert_eq!(client.timeout, Duration::from_secs(5));

        server_handle.await.unwrap();
    }

    #[tokio::test]
    async fn probe_restores_original_slave_address() {
        // Verify that probe_registers_at_slave restores the original slave
        // address even when the probe fails (timeout).
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server_handle = tokio::spawn(async move {
            let (mut _stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            loop {
                match tokio::time::timeout(Duration::from_secs(2), _stream.read(&mut buf)).await {
                    Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                    Ok(Ok(_)) => {}
                }
            }
        });

        let mut client = ModbusClient::new("127.0.0.1", port, "TEST123456");
        client.set_timeout(Duration::from_millis(100));
        client.connect().await.unwrap();

        assert_eq!(client.slave, 0x11); // default

        let _ = client
            .probe_registers_at_slave(0x05, RegisterType::Input, 60, 30, Duration::from_millis(50))
            .await;

        assert_eq!(
            client.slave, 0x11,
            "slave address must be restored after probe"
        );

        server_handle.await.unwrap();
    }

    #[tokio::test]
    async fn probe_restores_original_timeout_on_success() {
        // Verify that probe_registers_at_slave restores the original timeout
        // after a successful probe.
        let meter_data: Vec<u16> = vec![2300; 30];
        let responses = vec![MockResponse::ReadResponse {
            slave: 0x03,
            function: 0x04,
            base: 60,
            data: meter_data,
        }];

        let (_port, _server, mut client) = setup_client_with_server(responses).await;
        // setup_client_with_server sets timeout to 500ms
        let expected_timeout = Duration::from_millis(500);
        assert_eq!(client.timeout, expected_timeout);

        let _ = client
            .probe_registers_at_slave(0x03, RegisterType::Input, 60, 30, Duration::from_secs(3))
            .await;

        assert_eq!(
            client.timeout, expected_timeout,
            "timeout must be restored after successful probe"
        );
    }

    #[tokio::test]
    async fn probe_does_not_retry_on_timeout() {
        // Confirms that probe_registers_at_slave makes exactly ONE attempt.
        // The mock server only provides one response slot; if the probe retried
        // it would send a second request that the server can't satisfy.
        // But more importantly: measure elapsed time to prove no retry delay.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server_handle = tokio::spawn(async move {
            let (mut _stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            loop {
                match tokio::time::timeout(Duration::from_secs(2), _stream.read(&mut buf)).await {
                    Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                    Ok(Ok(_)) => {}
                }
            }
        });

        let mut client = ModbusClient::new("127.0.0.1", port, "TEST123456");
        client.set_timeout(Duration::from_secs(15));
        client.connect().await.unwrap();

        let probe_timeout = Duration::from_millis(200);
        let start = std::time::Instant::now();
        let _ = client
            .probe_registers_at_slave(0x07, RegisterType::Input, 60, 30, probe_timeout)
            .await;
        let elapsed = start.elapsed();

        // With retries, 5 attempts × (200ms + 500ms delay) = 3.5s.
        // Without retries: ~200ms.
        assert!(
            elapsed < Duration::from_secs(1),
            "single attempt should complete in ~200ms, got {elapsed:?} — retries likely occurred"
        );

        server_handle.await.unwrap();
    }

    #[tokio::test]
    async fn probe_sequential_8_addresses_fast() {
        // Simulates the real meter-probe scenario: 8 non-responding addresses.
        // Measures total elapsed time to confirm the full scan is fast.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server_handle = tokio::spawn(async move {
            let (mut _stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            loop {
                match tokio::time::timeout(Duration::from_secs(5), _stream.read(&mut buf)).await {
                    Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                    Ok(Ok(_)) => {}
                }
            }
        });

        let mut client = ModbusClient::new("127.0.0.1", port, "TEST123456");
        client.set_timeout(Duration::from_secs(15));
        client.connect().await.unwrap();

        let probe_timeout = Duration::from_millis(200);
        let addresses: &[u8] = &[0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08];

        let start = std::time::Instant::now();
        let mut found = 0usize;
        for &addr in addresses {
            let result = client
                .probe_registers_at_slave(addr, RegisterType::Input, 60, 30, probe_timeout)
                .await;
            if result.is_ok() {
                found += 1;
            }
        }
        let elapsed = start.elapsed();

        assert_eq!(found, 0, "no meters should be detected on a silent server");
        // 8 × 200ms = 1.6s worst case. With old code: 8 × 5 × 15s = 600s.
        assert!(
            elapsed < Duration::from_secs(3),
            "8-address probe should take <3s, got {elapsed:?}"
        );

        server_handle.await.unwrap();
    }

    #[tokio::test]
    async fn probe_detects_meter_among_8_addresses() {
        // Meter at address 0x03 responds; all others time out.
        // Uses a server that only responds to the correct slave.
        let meter_data: Vec<u16> = vec![
            2350, // V_phase_1 = 235.0V
            0, 0, 0, 0, 0, 0, 500, // IR 60-67
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ]; // 30 values
        assert_eq!(meter_data.len(), 30);

        let responses = vec![MockResponse::ReadResponse {
            slave: 0x03,
            function: 0x04,
            base: 60,
            data: meter_data.clone(),
        }];

        let (_port, _server, mut client) = setup_client_with_server(responses).await;

        let addresses: &[u8] = &[0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08];
        let mut found_addrs: Vec<u8> = Vec::new();
        let mut found_data: Vec<Vec<u16>> = Vec::new();

        for &addr in addresses {
            if let Ok(data) = client
                .probe_registers_at_slave(
                    addr,
                    RegisterType::Input,
                    60,
                    30,
                    Duration::from_millis(200),
                )
                .await
            {
                found_addrs.push(addr);
                found_data.push(data);
            }
        }

        assert_eq!(found_addrs, vec![0x03]);
        assert_eq!(found_data[0][0], 2350);
    }

    #[tokio::test]
    async fn meter_discovery_probe_reaches_the_meter_through_the_client() {
        // `probe_meters` goes through `RegisterReader::probe_input`, which
        // must address the probed slave and leave the client's own slave
        // alone (issue #473).
        let responses = vec![MockResponse::ReadResponse {
            slave: 0x03,
            function: 0x04,
            base: 60,
            data: vec![2330; 30],
        }];
        let (_port, _server, mut client) = setup_client_with_server(responses).await;

        let mut detected = Vec::new();
        let mut cached = std::collections::BTreeMap::new();
        let mut failures = std::collections::BTreeMap::new();
        let found = crate::inverter::battery_reads::probe_meters(
            &mut client,
            &[0x03],
            false,
            &mut detected,
            &mut cached,
            &mut failures,
            Duration::ZERO,
        )
        .await;

        assert_eq!(found, vec![0x03]);
        assert!((cached[&0x03].v_phase_1 - 233.0).abs() < 0.01);
        assert_eq!(client.slave, 0x11);
    }

    #[tokio::test]
    async fn probe_restores_original_slave_on_success() {
        // Slave should be restored even when the probe succeeds.
        let meter_data: Vec<u16> = vec![2300; 30];
        let responses = vec![MockResponse::ReadResponse {
            slave: 0x05,
            function: 0x04,
            base: 60,
            data: meter_data,
        }];

        let (_port, _server, mut client) = setup_client_with_server(responses).await;

        assert_eq!(client.slave, 0x11);

        let _ = client
            .probe_registers_at_slave(0x05, RegisterType::Input, 60, 30, Duration::from_secs(3))
            .await;

        assert_eq!(
            client.slave, 0x11,
            "slave address must be restored after successful probe"
        );
    }

    // =======================================================================
    // Liveness probe tests
    // =======================================================================

    #[tokio::test]
    async fn liveness_probe_success() {
        // A responding dongle returns data for HR 0.
        let data: Vec<u16> = vec![0x0001]; // status register
        let responses = vec![MockResponse::ReadResponse {
            slave: 0x11,
            function: 0x03,
            base: 0,
            data,
        }];

        let (_port, _server, mut client) = setup_client_with_server(responses).await;

        let result = client.liveness_probe().await;
        assert!(result.is_ok(), "liveness probe should succeed: {result:?}");
    }

    #[tokio::test]
    async fn liveness_probe_treats_exception_as_alive() {
        // A Modbus exception (e.g. code 67 busy) still proves the dongle
        // is alive — it decoded and answered the request.
        let responses = vec![MockResponse::Exception {
            slave: 0x11,
            function: 0x03,
            code: 67,
        }];

        let (_port, _server, mut client) = setup_client_with_server(responses).await;

        let result = client.liveness_probe().await;
        assert!(
            result.is_ok(),
            "exception should be treated as alive: {result:?}"
        );
    }

    #[tokio::test]
    async fn liveness_probe_retries_then_fails_on_silent_server() {
        // A silent dongle (accepts TCP but never responds) should exhaust the
        // probe's retry budget before failing — a single one-shot attempt
        // previously condemned a healthy-but-slow socket.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server_handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            // Read & discard every request the client sends, never respond.
            let mut buf = [0u8; 1024];
            loop {
                match tokio::time::timeout(Duration::from_secs(15), stream.read(&mut buf)).await {
                    Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                    Ok(Ok(_)) => {}
                }
            }
        });

        let mut client = ModbusClient::new("127.0.0.1", port, "TEST123456");
        client.connect().await.unwrap();

        let start = std::time::Instant::now();
        let result = client.liveness_probe().await;
        let elapsed = start.elapsed();

        assert!(
            result.is_err(),
            "liveness probe should fail on silent dongle"
        );
        // The probe retries: one attempt is ~LIVENESS_TIMEOUT (3 s); with the
        // retry budget it must take well over a single timeout but be bounded.
        assert!(
            elapsed > Duration::from_secs(4),
            "liveness probe should retry — elapsed {elapsed:?} suggests a single attempt"
        );
        assert!(
            elapsed < Duration::from_secs(13),
            "liveness probe retry budget exceeded — elapsed {elapsed:?}"
        );

        server_handle.await.unwrap();
    }

    #[tokio::test]
    async fn liveness_probe_succeeds_on_retry() {
        // A "just woke up" dongle ignores the first probe (no response →
        // timeout) but answers the second. The probe should retry and succeed
        // rather than condemning the socket on the first miss.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server_handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            // Request 1: read & discard, send NO response.
            read_and_discard_one_request(&mut stream).await;
            // Request 2: read & answer with a valid HR0 read response.
            read_and_discard_one_request(&mut stream).await;
            let resp = build_read_response(0x11, 0x03, 0, &[0x0001]);
            let _ = stream.write_all(&resp).await;
            // Hold the socket so the consumer task doesn't error out mid-test.
            tokio::time::sleep(Duration::from_secs(1)).await;
        });

        let mut client = ModbusClient::new("127.0.0.1", port, "TEST123456");
        client.connect().await.unwrap();

        let start = std::time::Instant::now();
        let result = client.liveness_probe().await;
        let elapsed = start.elapsed();

        assert!(result.is_ok(), "probe should succeed on retry: {result:?}");
        // It waited through at least one full LIVENESS_TIMEOUT before retrying.
        assert!(
            elapsed >= Duration::from_secs(3),
            "probe should have waited through one timeout — elapsed {elapsed:?}"
        );

        // Give the server task time to finish its hold sleep.
        let _ = tokio::time::timeout(Duration::from_secs(3), server_handle).await;
    }

    #[test]
    fn connect_timeout_matches_givtcp() {
        // GivTCP uses connect_timeout = 7.0 s (GivLUT.get_connection) because a
        // dongle under load can take several seconds to complete the TCP
        // handshake. Pin the value so an accidental change is caught here.
        assert_eq!(ModbusClient::CONNECT_TIMEOUT, Duration::from_secs(7));
        // It must be distinct from the operational IO_TIMEOUT so the connect
        // window isn't coupled to the per-request timeout.
        assert_ne!(ModbusClient::CONNECT_TIMEOUT, ModbusClient::IO_TIMEOUT);
    }

    // =======================================================================
    // last_activity_age tests
    // =======================================================================

    #[tokio::test]
    async fn last_activity_age_returns_some_after_successful_read() {
        let data: Vec<u16> = (0..20).collect();
        let responses = vec![MockResponse::ReadResponse {
            slave: 0x11,
            function: 0x04,
            base: 0,
            data,
        }];

        let (_port, _server, mut client) = setup_client_with_server(responses).await;

        // Before any read, age should be None (no frame received yet)
        assert!(client.last_activity_age().is_none());

        // Perform a successful read — the consumer receives a frame
        let _ = client
            .read_registers(RegisterType::Input, 0, 20)
            .await
            .unwrap();

        // After a successful read, age should be Some and very small
        let age = client.last_activity_age();
        assert!(
            age.is_some(),
            "last_activity_age should be Some after a successful read"
        );
        assert!(
            age.unwrap() < Duration::from_secs(1),
            "age should be <1s after a recent read, got {:?}",
            age
        );
    }

    // =======================================================================
    // Timeout fail-fast vs retry tests
    // =======================================================================

    #[tokio::test]
    async fn timeout_fails_fast_on_silent_server() {
        // A completely silent server (accepts TCP but never responds).
        // read_registers_raw should fail fast (1 attempt) rather than
        // retrying 5×. The test measures elapsed time to confirm.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server_handle = tokio::spawn(async move {
            let (mut _stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            loop {
                match tokio::time::timeout(Duration::from_secs(3), _stream.read(&mut buf)).await {
                    Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                    Ok(Ok(_)) => {}
                }
            }
        });

        let mut client = ModbusClient::new("127.0.0.1", port, "TEST123456");
        client.set_timeout(Duration::from_millis(500));
        client.connect().await.unwrap();

        let start = std::time::Instant::now();
        let result = client.read_registers(RegisterType::Input, 0, 20).await;
        let elapsed = start.elapsed();

        assert!(result.is_err(), "should fail on silent server");
        // With fail-fast: ~500ms. With old 5× retry: ~2.5s + 4×500ms = ~4.5s.
        // Allow some margin for TCP setup.
        assert!(
            elapsed < Duration::from_secs(2),
            "should fail fast (~500ms), not retry 5× — elapsed {elapsed:?}"
        );

        server_handle.await.unwrap();
    }

    #[tokio::test]
    async fn three_phase_critical_telemetry_retries_then_succeeds() {
        use crate::inverter::model::DeviceType;

        let responses = vec![
            holding_response(0x03, 0, 60),
            holding_response(0x03, 60, 60),
            // First IR(1000) attempt fails, matching a transient dongle error.
            MockResponse::Exception {
                slave: 0x11,
                function: 0x04,
                code: 4,
            },
            MockResponse::ReadResponse {
                slave: 0x11,
                function: 0x04,
                base: 1000,
                data: vec![0; 60],
            },
            MockResponse::ReadResponse {
                slave: 0x11,
                function: 0x04,
                base: 1060,
                data: vec![0; 60],
            },
            MockResponse::ReadResponse {
                slave: 0x11,
                function: 0x04,
                base: 1120,
                data: vec![0; 60],
            },
            MockResponse::ReadResponse {
                slave: 0x11,
                function: 0x04,
                base: 1180,
                data: vec![0; 60],
            },
            MockResponse::ReadResponse {
                slave: 0x11,
                function: 0x04,
                base: 1240,
                data: vec![0; 60],
            },
            MockResponse::ReadResponse {
                slave: 0x11,
                function: 0x04,
                base: 1300,
                data: vec![0; 60],
            },
            MockResponse::ReadResponse {
                slave: 0x11,
                function: 0x04,
                base: 1360,
                data: vec![0; 54],
            },
            holding_response(0x03, 240, 60),
            holding_response(0x03, 1000, 80),
            holding_response(0x03, 1080, 45),
        ];
        let (_port, _server, mut client) = setup_client_with_server(responses).await;
        client.set_timeout(Duration::from_millis(100));
        client.set_inter_request_delay(Duration::ZERO);

        let blocks = client
            .read_all_with_extras(Some(&DeviceType::ThreePhase), None, GatewayPollScope::Fast)
            .await
            .expect("critical telemetry should recover on retry");

        assert!(blocks.iter().any(|b| b.block.name == "input_1000_1059"));
        assert!(blocks.iter().any(|b| b.block.name == "input_1060_1119"));
        assert!(blocks.iter().any(|b| b.block.name == "input_1120_1179"));
    }

    #[tokio::test]
    async fn three_phase_rejects_snapshot_when_critical_telemetry_stays_missing() {
        use crate::inverter::model::DeviceType;

        let responses = vec![
            holding_response(0x03, 0, 60),
            holding_response(0x03, 60, 60),
            MockResponse::Exception {
                slave: 0x11,
                function: 0x04,
                code: 4,
            },
            MockResponse::Exception {
                slave: 0x11,
                function: 0x04,
                code: 4,
            },
        ];
        let (_port, _server, mut client) = setup_client_with_server(responses).await;
        client.set_timeout(Duration::from_millis(100));
        client.set_inter_request_delay(Duration::ZERO);

        let result = client
            .read_all_with_extras(Some(&DeviceType::ThreePhase), None, GatewayPollScope::Fast)
            .await;

        assert!(
            result.is_err(),
            "a snapshot missing critical PV telemetry must not replace the previous snapshot"
        );
    }

    /// Hybrid HV Gen3 (0x81xx) exists with both telemetry layouts in the
    /// field. The runtime must keep IR(0-59) available as a standard block so
    /// the decoder can fall back to single-phase telemetry when the 1000-range
    /// bank answers successfully but contains only zeros.
    #[tokio::test]
    async fn hybrid_hv_gen3_keeps_single_phase_standard_blocks() {
        use crate::inverter::model::DeviceType;
        use crate::modbus::registers::RegisterType;

        // No 3PH-critical block read is forced for the 0x81xx family, and the
        // standard set must include the single-phase input banks.
        assert!(
            preview_standard_blocks(Some(&DeviceType::HybridHvGen3), None)
                .iter()
                .any(|b| b.register_type == RegisterType::Input && b.start == 0),
            "Hybrid HV Gen3 must retain IR(0-59) as a fallback telemetry source"
        );
    }

    #[tokio::test]
    async fn timeout_retries_on_recent_activity() {
        // Server sends a stale (wrong-slave) frame first, then the correct
        // response. The consumer receives the stale frame (updating
        // last_rx_instant), so the timeout should trigger a retry.
        let correct_data: Vec<u16> = (0..20).collect();

        let responses = vec![
            // Stale frame from wrong slave
            MockResponse::ReadResponse {
                slave: 0x35,
                function: 0x04,
                base: 200,
                data: (200..220).collect(),
            },
            // Correct response
            MockResponse::ReadResponse {
                slave: 0x11,
                function: 0x04,
                base: 0,
                data: correct_data,
            },
        ];

        let (_port, _server, mut client) = setup_client_with_server(responses).await;

        // The stale frame arrives first (consumer drops it, updates
        // last_rx_instant). The first send_and_await_response times out
        // because the correct response hasn't arrived yet. With the
        // activity-based retry, the client retries and gets the correct
        // response on the second attempt.
        let result = client.read_registers(RegisterType::Input, 0, 20).await;

        assert!(
            result.is_ok(),
            "should succeed after retry on stale frame: {result:?}"
        );
        assert_eq!(result.unwrap()[0], 0);
    }

    // -----------------------------------------------------------------------
    // Frame-buffer hygiene on read timeout (review H7)
    // -----------------------------------------------------------------------

    /// A stalled dongle response must not leave zero padding in the
    /// persistent frame buffer. `fill_read_buf` / `fill_read_buf_demand`
    /// grow the buffer with zeros *before* awaiting the read; if the read
    /// times out, that padding used to survive, so the next call found
    /// `buf.len() >= total_frame_len` and handed back
    /// `real partial bytes + fabricated zeros` as a complete frame (the
    /// framer's CRC leniency lets it decode). The error paths must
    /// truncate back to the genuinely-received bytes.
    #[tokio::test]
    async fn read_one_frame_timeout_does_not_leave_zero_padding_in_buffer() {
        use tokio::io::AsyncWriteExt;

        // A real loopback connection (TcpStream::pair is not available with
        // the workspace's tokio feature set).
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let client = tokio::net::TcpStream::connect(addr).await.expect("connect");
        let (server, _) = listener.accept().expect("accept");
        server.set_nonblocking(true).expect("nonblocking");
        let mut server = tokio::net::TcpStream::from_std(server).expect("tokio server");
        let (reader, _writer) = client.into_split();
        let mut reader = reader;

        let full = crate::modbus::framer::encode_frame(
            "TEST123456",
            0x11,
            0x03,
            &[0x00, 0x02, 0x00, 0x2A],
        );
        // marker(4) + length(2) + a few body bytes — a genuinely partial frame.
        let split = 10usize;
        assert!(full.len() > split + 4, "test frame too small to split");

        // Send only the head, then stall.
        server.write_all(&full[..split]).await.expect("write head");
        server.flush().await.expect("flush head");

        let mut buf = Vec::new();
        let first =
            ModbusClient::read_one_frame(&mut reader, &mut buf, Duration::from_millis(150)).await;
        assert!(
            matches!(first, Err(ClientError::Timeout)),
            "a stalled frame must time out, got {first:?}"
        );

        // The stall clears: send the remainder of the frame.
        server.write_all(&full[split..]).await.expect("write tail");
        server.flush().await.expect("flush tail");

        let second =
            ModbusClient::read_one_frame(&mut reader, &mut buf, Duration::from_millis(500)).await;
        match second {
            Ok(frame) => assert_eq!(
                frame, full,
                "the reassembled frame must be exactly what the dongle sent — \
                 zero padding in the buffer would fabricate the middle"
            ),
            Err(e) => panic!("second read should complete once the stall clears: {e}"),
        }
    }
}
