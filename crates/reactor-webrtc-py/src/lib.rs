//! PyO3 bindings for `reactor-webrtc`.
//!
//! Imported from Python as `import reactor_webrtc`. `PeerConnection`'s
//! signaling methods (`create_offer`, `create_answer`, `set_local_description`,
//! `set_remote_description`, `add_ice_candidate`, `get_stats`) are natively
//! awaitable, backed by a small tokio runtime (see the `#[pymodule]` init)
//! that runs the blocking libwebrtc round-trip via `spawn_blocking`. Every
//! other blocking operation releases the GIL (`py.allow_threads`) so
//! callbacks that re-acquire it can fire without deadlocking.
//!
//! Build with Maturin:
//!
//! ```sh
//! cd crates/reactor-webrtc-py
//! REACTOR_WEBRTC_PREBUILT_URL=... maturin develop
//! ```

// `#[pymethods]` generates identity `into()` calls on `PyErr` that clippy
// incorrectly flags as useless conversions — they are a macro artifact.
#![allow(clippy::useless_conversion)]

// Alias the external crate to avoid name collision with the #[pymodule]
// function named `reactor_webrtc` that this file also defines.
use ::reactor_webrtc as rw;

mod codec;

use pyo3::exceptions::{PyRuntimeError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyTuple};
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

// Process-wide guard: libwebrtc starts global threads on factory creation and
// joins them on destruction.  Creating a second factory before the first is
// fully destroyed races those threads and reliably segfaults.  One factory at
// a time is the safe contract; enforce it here so callers get a clear error
// instead of a crash.
static FACTORY_LIVE: AtomicBool = AtomicBool::new(false);

fn claim_factory() -> PyResult<()> {
    FACTORY_LIVE
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .map(|_| ())
        .map_err(|_| {
            PyRuntimeError::new_err(
                "a PeerConnectionFactory is already alive in this process; \
                 drop it before creating another",
            )
        })
}

// pyo3's create_exception! expands to a cfg check on its own `gil-refs`
// feature, which this crate does not declare; keep that lint local to it.
#[allow(unexpected_cfgs)]
mod exceptions {
    use pyo3::exceptions::PyRuntimeError;

    pyo3::create_exception!(
        reactor_webrtc,
        DataChannelQueueFull,
        PyRuntimeError,
        "A chunked data channel's send queue cannot take the message yet. Nothing \
         was sent and the channel is still usable: wait for `on_buffered_amount_low` \
         or `drain()`, then send again."
    );
    pyo3::create_exception!(
        reactor_webrtc,
        DataChannelMessageTooLarge,
        PyRuntimeError,
        "The message is larger than the chunked channel's effective limit (the \
         smaller of this side's max_message_size and the peer's). Nothing was sent."
    );
}
use exceptions::{DataChannelMessageTooLarge, DataChannelQueueFull};

// ── Callbacks at interpreter exit ─────────────────────────────────────────────
//
// WebRTC calls back on its own threads, and a peer connection still alive at
// exit keeps doing so: an RTP packet reaches a FrameTransform, an ICE candidate
// arrives. Once Python finalizes, a thread asking for the GIL is ended where it
// stands (PyGILState_Ensure calls pthread_exit, Python < 3.14), and on Linux
// that unwinds through the extern "C" trampoline the callback runs in and
// aborts the process. So callbacks take the GIL through `with_python`, and an
// atexit hook, which runs before finalization, closes that door: later
// callbacks skip Python, and the hook waits, the GIL released, for those
// already inside to return.

/// Set by the atexit hook: callbacks no longer enter Python.
static EXITING: AtomicBool = AtomicBool::new(false);
/// Callbacks between deciding to enter Python and leaving it.
static IN_PYTHON: AtomicUsize = AtomicUsize::new(0);

/// `Python::with_gil` for a callback on a WebRTC thread: runs `f`, or nothing
/// (`None`) once the interpreter is exiting.
fn with_python<R>(f: impl for<'py> FnOnce(Python<'py>) -> R) -> Option<R> {
    // Counted before the check, both SeqCst: either the hook sees this
    // callback and waits for it, or the callback sees the hook's flag.
    IN_PYTHON.fetch_add(1, Ordering::SeqCst);
    let out = if EXITING.load(Ordering::SeqCst) {
        None
    } else {
        Some(Python::with_gil(f))
    };
    IN_PYTHON.fetch_sub(1, Ordering::SeqCst);
    out
}

/// The atexit hook: callbacks stop entering Python, and those already in it
/// (or waiting for the GIL) get it and return before finalization starts. A
/// callback that never returns is given up on after a few seconds.
#[pyfunction]
fn _stop_callbacks(py: Python<'_>) {
    EXITING.store(true, Ordering::SeqCst);
    py.allow_threads(|| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while IN_PYTHON.load(Ordering::SeqCst) > 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    });
}

/// Read a `format=` argument naming a pixel layout: `"bgra"` or `"rgb24"`,
/// in any case.
fn pixel_format(format: &str) -> PyResult<rw::PixelFormat> {
    match format.to_ascii_lowercase().as_str() {
        "bgra" => Ok(rw::PixelFormat::Bgra),
        "rgb24" => Ok(rw::PixelFormat::Rgb24),
        _ => Err(PyValueError::new_err(format!(
            "unknown pixel format {format:?}: expected \"bgra\" or \"rgb24\""
        ))),
    }
}

fn err(e: rw::Error) -> PyErr {
    match &e {
        rw::Error::DataChannel(rw::DcSendError::QueueFull { .. }) => {
            DataChannelQueueFull::new_err(e.to_string())
        }
        rw::Error::DataChannel(rw::DcSendError::TooLarge { .. }) => {
            DataChannelMessageTooLarge::new_err(e.to_string())
        }
        _ => PyRuntimeError::new_err(e.to_string()),
    }
}

/// Maps a `spawn_blocking` `JoinError` (task panic) to a `PyErr`.
fn join_err(e: tokio::task::JoinError) -> PyErr {
    PyRuntimeError::new_err(format!("task join: {e}"))
}

/// Seconds from Python as a timeout: negative waits not at all, `inf` (or
/// anything too large for a `Duration`) waits without limit, NaN is refused.
fn timeout_secs(name: &str, secs: f64) -> PyResult<std::time::Duration> {
    if secs.is_nan() {
        return Err(PyValueError::new_err(format!(
            "{name} must be a number, not NaN"
        )));
    }
    Ok(std::time::Duration::try_from_secs_f64(secs.max(0.0)).unwrap_or(std::time::Duration::MAX))
}

fn sdp_type_to_str(kind: rw::SdpType) -> &'static str {
    match kind {
        rw::SdpType::Offer => "offer",
        rw::SdpType::PrAnswer => "pranswer",
        rw::SdpType::Answer => "answer",
        rw::SdpType::Rollback => "rollback",
    }
}

fn parse_sdp_type(s: &str) -> Option<rw::SdpType> {
    match s {
        "offer" => Some(rw::SdpType::Offer),
        "pranswer" => Some(rw::SdpType::PrAnswer),
        "answer" => Some(rw::SdpType::Answer),
        "rollback" => Some(rw::SdpType::Rollback),
        _ => None,
    }
}

const ICE_TRANSPORT_TYPES: &str = "all, relay, no_host, none";
const GATHERING_POLICIES: &str = "once, continually";

fn ice_transport_type_to_str(t: rw::IceTransportsType) -> &'static str {
    match t {
        rw::IceTransportsType::All => "all",
        rw::IceTransportsType::Relay => "relay",
        rw::IceTransportsType::NoHost => "no_host",
        rw::IceTransportsType::None => "none",
    }
}

fn parse_ice_transport_type(s: &str) -> PyResult<rw::IceTransportsType> {
    match s {
        "all" => Ok(rw::IceTransportsType::All),
        "relay" => Ok(rw::IceTransportsType::Relay),
        "no_host" => Ok(rw::IceTransportsType::NoHost),
        "none" => Ok(rw::IceTransportsType::None),
        other => Err(PyValueError::new_err(format!(
            "unknown ice_transport_type {other:?}; use one of: {ICE_TRANSPORT_TYPES}"
        ))),
    }
}

fn gathering_policy_to_str(p: rw::ContinualGatheringPolicy) -> &'static str {
    match p {
        rw::ContinualGatheringPolicy::GatherOnce => "once",
        rw::ContinualGatheringPolicy::GatherContinually => "continually",
    }
}

fn parse_gathering_policy(s: &str) -> PyResult<rw::ContinualGatheringPolicy> {
    match s {
        "once" => Ok(rw::ContinualGatheringPolicy::GatherOnce),
        "continually" => Ok(rw::ContinualGatheringPolicy::GatherContinually),
        other => Err(PyValueError::new_err(format!(
            "unknown continual_gathering_policy {other:?}; use one of: {GATHERING_POLICIES}"
        ))),
    }
}

// ── Config ────────────────────────────────────────────────────────────────────

/// A single STUN/TURN server entry.
///
/// All URLs in one entry share `username` and `password`. A `turn:` or `turns:`
/// URL needs both credentials: libwebrtc rejects the whole configuration when
/// either one is empty.
#[pyclass(get_all, set_all)]
#[derive(Clone, Default)]
pub struct IceServer {
    pub urls: Vec<String>,
    pub username: String,
    pub password: String,
}

#[pymethods]
impl IceServer {
    #[new]
    #[pyo3(signature = (urls=vec![], username=String::new(), password=String::new()))]
    fn new(urls: Vec<String>, username: String, password: String) -> Self {
        Self {
            urls,
            username,
            password,
        }
    }
    fn __repr__(&self) -> String {
        format!("IceServer(urls={:?})", self.urls)
    }
}

impl From<&IceServer> for rw::IceServer {
    fn from(s: &IceServer) -> Self {
        rw::IceServer {
            urls: s.urls.clone(),
            username: s.username.clone(),
            password: s.password.clone(),
        }
    }
}

/// Peer-connection ICE + transport configuration.
///
/// `ice_transport_type` restricts which candidate types ICE may use
/// (`all`, `relay`, `no_host`, `none`). `continual_gathering_policy` selects
/// whether ICE gathers once or keeps gathering (`once`, `continually`).
/// `min_port` and `max_port` bound the UDP port range ICE may allocate;
/// `0` (the default) leaves the OS-assigned ephemeral range unchanged.
#[pyclass]
#[derive(Clone)]
pub struct RtcConfiguration {
    pub ice_servers: Vec<IceServer>,
    ice_transport_type: rw::IceTransportsType,
    continual_gathering_policy: rw::ContinualGatheringPolicy,
    pub min_port: u16,
    pub max_port: u16,
    bundle_policy: rw::BundlePolicy,
    pub ice_connection_receiving_timeout_ms: i32,
    pub ice_check_interval_strong_connectivity_ms: i32,
    tcp_candidate_policy: rw::TcpCandidatePolicy,
    /// Whether this connection takes part in per-frame metadata. `True` by
    /// default; see the class docstring in the stub.
    pub frame_metadata: bool,
    /// Whether the SCTP handshake is accelerated with SNAP
    /// (draft-hancke-tsvwg-snap). `False` by default; both ends must opt in.
    pub sctp_snap: bool,
    /// Whether this connection takes part in data-channel chunking when its
    /// factory enables it. `True` by default; only an opt-out.
    pub dc_chunking: bool,
}

#[pymethods]
impl RtcConfiguration {
    #[new]
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (
        ice_servers=vec![],
        ice_transport_type="all",
        continual_gathering_policy="once",
        min_port=0,
        max_port=0,
        bundle_policy=BundlePolicy::Balanced,
        ice_connection_receiving_timeout_ms=0,
        ice_check_interval_strong_connectivity_ms=0,
        tcp_candidate_policy=TcpCandidatePolicy::Disabled,
        frame_metadata=true,
        sctp_snap=false,
        dc_chunking=true,
    ))]
    fn new(
        ice_servers: Vec<IceServer>,
        ice_transport_type: &str,
        continual_gathering_policy: &str,
        min_port: u16,
        max_port: u16,
        bundle_policy: BundlePolicy,
        ice_connection_receiving_timeout_ms: i32,
        ice_check_interval_strong_connectivity_ms: i32,
        tcp_candidate_policy: TcpCandidatePolicy,
        frame_metadata: bool,
        sctp_snap: bool,
        dc_chunking: bool,
    ) -> PyResult<Self> {
        Ok(Self {
            ice_servers,
            ice_transport_type: parse_ice_transport_type(ice_transport_type)?,
            continual_gathering_policy: parse_gathering_policy(continual_gathering_policy)?,
            min_port,
            max_port,
            bundle_policy: rw::BundlePolicy::from(bundle_policy),
            ice_connection_receiving_timeout_ms,
            ice_check_interval_strong_connectivity_ms,
            tcp_candidate_policy: rw::TcpCandidatePolicy::from(tcp_candidate_policy),
            frame_metadata,
            sctp_snap,
            dc_chunking,
        })
    }
    #[getter]
    fn ice_servers(&self) -> Vec<IceServer> {
        self.ice_servers.clone()
    }
    #[setter]
    fn set_ice_servers(&mut self, servers: Vec<IceServer>) {
        self.ice_servers = servers;
    }
    #[getter]
    fn ice_transport_type(&self) -> &'static str {
        ice_transport_type_to_str(self.ice_transport_type)
    }
    #[setter]
    fn set_ice_transport_type(&mut self, value: &str) -> PyResult<()> {
        self.ice_transport_type = parse_ice_transport_type(value)?;
        Ok(())
    }
    #[getter]
    fn continual_gathering_policy(&self) -> &'static str {
        gathering_policy_to_str(self.continual_gathering_policy)
    }
    #[setter]
    fn set_continual_gathering_policy(&mut self, value: &str) -> PyResult<()> {
        self.continual_gathering_policy = parse_gathering_policy(value)?;
        Ok(())
    }
    #[getter]
    fn min_port(&self) -> u16 {
        self.min_port
    }
    #[setter]
    fn set_min_port(&mut self, value: u16) {
        self.min_port = value;
    }
    #[getter]
    fn max_port(&self) -> u16 {
        self.max_port
    }
    #[setter]
    fn set_max_port(&mut self, value: u16) {
        self.max_port = value;
    }

    #[getter]
    fn bundle_policy(&self) -> BundlePolicy {
        BundlePolicy::from(self.bundle_policy)
    }
    #[setter]
    fn set_bundle_policy(&mut self, value: BundlePolicy) {
        self.bundle_policy = rw::BundlePolicy::from(value);
    }

    #[getter]
    fn ice_connection_receiving_timeout_ms(&self) -> i32 {
        self.ice_connection_receiving_timeout_ms
    }
    #[setter]
    fn set_ice_connection_receiving_timeout_ms(&mut self, value: i32) {
        self.ice_connection_receiving_timeout_ms = value;
    }

    #[getter]
    fn ice_check_interval_strong_connectivity_ms(&self) -> i32 {
        self.ice_check_interval_strong_connectivity_ms
    }
    #[setter]
    fn set_ice_check_interval_strong_connectivity_ms(&mut self, value: i32) {
        self.ice_check_interval_strong_connectivity_ms = value;
    }

    #[getter]
    fn tcp_candidate_policy(&self) -> TcpCandidatePolicy {
        TcpCandidatePolicy::from(self.tcp_candidate_policy)
    }
    #[setter]
    fn set_tcp_candidate_policy(&mut self, value: TcpCandidatePolicy) {
        self.tcp_candidate_policy = rw::TcpCandidatePolicy::from(value);
    }

    #[getter]
    fn frame_metadata(&self) -> bool {
        self.frame_metadata
    }
    #[setter]
    fn set_frame_metadata(&mut self, value: bool) {
        self.frame_metadata = value;
    }

    #[getter]
    fn sctp_snap(&self) -> bool {
        self.sctp_snap
    }
    #[setter]
    fn set_sctp_snap(&mut self, value: bool) {
        self.sctp_snap = value;
    }

    #[getter]
    fn dc_chunking(&self) -> bool {
        self.dc_chunking
    }
    #[setter]
    fn set_dc_chunking(&mut self, value: bool) {
        self.dc_chunking = value;
    }
}

impl From<&RtcConfiguration> for rw::RtcConfiguration {
    fn from(c: &RtcConfiguration) -> Self {
        rw::RtcConfiguration {
            ice_servers: c.ice_servers.iter().map(Into::into).collect(),
            ice_transport_type: c.ice_transport_type,
            continual_gathering_policy: c.continual_gathering_policy,
            min_port: if c.min_port > 0 {
                Some(c.min_port)
            } else {
                None
            },
            max_port: if c.max_port > 0 {
                Some(c.max_port)
            } else {
                None
            },
            bundle_policy: c.bundle_policy,
            ice_connection_receiving_timeout_ms: if c.ice_connection_receiving_timeout_ms > 0 {
                Some(c.ice_connection_receiving_timeout_ms)
            } else {
                None
            },
            ice_check_interval_strong_connectivity_ms: if c
                .ice_check_interval_strong_connectivity_ms
                > 0
            {
                Some(c.ice_check_interval_strong_connectivity_ms)
            } else {
                None
            },
            tcp_candidate_policy: c.tcp_candidate_policy,
            frame_metadata: c.frame_metadata,
            sctp_snap: c.sctp_snap,
            dc_chunking: c.dc_chunking,
            // Python has no verifier setting: the Mozilla roots of the Rust
            // default check TURN-over-TLS servers.
            ..rw::RtcConfiguration::default()
        }
    }
}

// ── Signaling ─────────────────────────────────────────────────────────────────

/// A trickled ICE candidate received from the remote peer.
#[pyclass(get_all)]
#[derive(Clone)]
pub struct IceCandidate {
    pub candidate: String,
    pub sdp_mid: Option<String>,
    pub sdp_mline_index: Option<u16>,
}

#[pymethods]
impl IceCandidate {
    #[new]
    #[pyo3(signature = (candidate, sdp_mid=None, sdp_mline_index=None))]
    fn new(candidate: String, sdp_mid: Option<String>, sdp_mline_index: Option<u16>) -> Self {
        Self {
            candidate,
            sdp_mid,
            sdp_mline_index,
        }
    }
    fn __repr__(&self) -> String {
        format!("IceCandidate(mid={:?})", self.sdp_mid)
    }
}

impl From<rw::IceCandidate> for IceCandidate {
    fn from(c: rw::IceCandidate) -> Self {
        Self {
            candidate: c.candidate,
            sdp_mid: c.sdp_mid,
            sdp_mline_index: c.sdp_mline_index,
        }
    }
}
impl From<&IceCandidate> for rw::IceCandidate {
    fn from(c: &IceCandidate) -> Self {
        rw::IceCandidate {
            candidate: c.candidate.clone(),
            sdp_mid: c.sdp_mid.clone(),
            sdp_mline_index: c.sdp_mline_index,
        }
    }
}

/// An SDP offer or answer.
#[pyclass(get_all)]
#[derive(Clone)]
pub struct SessionDescription {
    /// `"offer"`, `"answer"`, `"pranswer"`, or `"rollback"`.
    pub kind: String,
    pub sdp: String,
}

#[pymethods]
impl SessionDescription {
    #[new]
    fn new(kind: String, sdp: String) -> Self {
        Self { kind, sdp }
    }
    fn __repr__(&self) -> String {
        format!("SessionDescription(kind={:?})", self.kind)
    }

    /// The `ice-ufrag` values this description carries, in document order.
    ///
    /// One per m-section: bundled sections repeat the same value, while a
    /// non-BUNDLE description has a distinct ufrag per transport.
    fn ice_ufrags(&self) -> Vec<String> {
        self.as_rust_for_reading()
            .ice_ufrags()
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    /// Return a copy with every `ice-ufrag` and `ice-pwd` replaced.
    ///
    /// libwebrtc generates ICE credentials itself and exposes no setter, so an
    /// application that needs to *choose* its ufrag — routing through an edge
    /// relay that demultiplexes on it, for instance — substitutes them in the
    /// description instead. That works because the local description is what
    /// libwebrtc reads the transport's ICE parameters from.
    ///
    /// Call it on the result of `create_offer`/`create_answer` and **before**
    /// `set_local_description`: setting the local description is what creates the
    /// transport and starts gathering, so substituting afterwards acts on nothing.
    ///
    /// Raises if either value is outside RFC 8445's length range (ufrag 4..=256,
    /// password 22..=256) or contains a character outside `ice-char`.
    fn with_ice_credentials(&self, ufrag: &str, pwd: &str) -> PyResult<Self> {
        let out = to_rust_sdp(self)?
            .with_ice_credentials(ufrag, pwd)
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
        Ok(out.into())
    }

    /// Whether this description declares frame-metadata support.
    ///
    /// True when it carries a session-level `a=x-reactor-frame-metadata:<version>`
    /// at a version this build understands. A peer speaking a different trailer
    /// format therefore reads as unsupported rather than as a partial match.
    ///
    /// `set_remote_description` arms the connection's `FrameMetadataGate` from
    /// exactly this.
    fn declares_frame_metadata(&self) -> bool {
        self.as_rust_for_reading().declares_frame_metadata()
    }

    /// Return a copy declaring frame-metadata support, as a session-level attribute.
    ///
    /// `create_offer` already applies this to every offer and `create_answer`
    /// mirrors the offer, so callers using this library's signalling path never need
    /// it. Public for callers that assemble or rewrite SDP themselves. Idempotent.
    fn with_frame_metadata(&self) -> Self {
        // Preserves `kind` verbatim instead of validating it: declaring the
        // capability does not depend on the SDP type, so an unfamiliar `kind` is not
        // a reason to raise here. Same reasoning as `as_rust_for_reading`.
        Self {
            kind: self.kind.clone(),
            sdp: self.as_rust_for_reading().with_frame_metadata().sdp,
        }
    }
}

impl SessionDescription {
    /// The SDP as a Rust description, for read-only queries that do not depend
    /// on `kind`.
    ///
    /// Reading through `to_rust_sdp` instead would turn an unrelated "unknown SDP
    /// kind" into an empty/`None` answer — indistinguishable from a description
    /// that genuinely carries nothing. Python can set `kind` to any string, so
    /// that mistake is one typo away.
    fn as_rust_for_reading(&self) -> rw::SessionDescription {
        rw::SessionDescription {
            kind: rw::SdpType::Offer,
            sdp: self.sdp.clone(),
        }
    }
}

impl From<rw::SessionDescription> for SessionDescription {
    fn from(s: rw::SessionDescription) -> Self {
        Self {
            kind: sdp_type_to_str(s.kind).to_owned(),
            sdp: s.sdp,
        }
    }
}
fn to_rust_sdp(s: &SessionDescription) -> PyResult<rw::SessionDescription> {
    let kind = parse_sdp_type(&s.kind)
        .ok_or_else(|| PyRuntimeError::new_err(format!("unknown SDP kind: {}", s.kind)))?;
    Ok(rw::SessionDescription {
        kind,
        sdp: s.sdp.clone(),
    })
}

// ── Enums ─────────────────────────────────────────────────────────────────────

/// Overall peer connection state.
#[pyclass(eq, eq_int)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PeerConnectionState {
    New,
    Connecting,
    Connected,
    Disconnected,
    Failed,
    Closed,
}

impl From<rw::PeerConnectionState> for PeerConnectionState {
    fn from(s: rw::PeerConnectionState) -> Self {
        match s {
            rw::PeerConnectionState::New => Self::New,
            rw::PeerConnectionState::Connecting => Self::Connecting,
            rw::PeerConnectionState::Connected => Self::Connected,
            rw::PeerConnectionState::Disconnected => Self::Disconnected,
            rw::PeerConnectionState::Failed => Self::Failed,
            rw::PeerConnectionState::Closed => Self::Closed,
        }
    }
}

/// ICE gathering phase.
#[pyclass(eq, eq_int)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum IceGatheringState {
    New,
    Gathering,
    Complete,
}

impl From<rw::IceGatheringState> for IceGatheringState {
    fn from(s: rw::IceGatheringState) -> Self {
        match s {
            rw::IceGatheringState::New => Self::New,
            rw::IceGatheringState::Gathering => Self::Gathering,
            rw::IceGatheringState::Complete => Self::Complete,
        }
    }
}

/// Data channel readiness state.
#[pyclass(eq, eq_int)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DataChannelState {
    Connecting,
    Open,
    Closing,
    Closed,
}

impl From<rw::DataChannelState> for DataChannelState {
    fn from(s: rw::DataChannelState) -> Self {
        match s {
            rw::DataChannelState::Connecting => Self::Connecting,
            rw::DataChannelState::Open => Self::Open,
            rw::DataChannelState::Closing => Self::Closing,
            rw::DataChannelState::Closed => Self::Closed,
        }
    }
}

/// How m-sections are bundled onto a single transport.
#[pyclass(eq, eq_int)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum BundlePolicy {
    /// One transport per m-section that needs one (libwebrtc default).
    Balanced = 0,
    /// All m-sections share one transport — recommended for streaming.
    MaxBundle = 1,
    /// One transport per m-section (maximises legacy stack compatibility).
    MaxCompat = 2,
}

impl From<BundlePolicy> for rw::BundlePolicy {
    fn from(p: BundlePolicy) -> Self {
        match p {
            BundlePolicy::Balanced => rw::BundlePolicy::Balanced,
            BundlePolicy::MaxBundle => rw::BundlePolicy::MaxBundle,
            BundlePolicy::MaxCompat => rw::BundlePolicy::MaxCompat,
        }
    }
}

impl From<rw::BundlePolicy> for BundlePolicy {
    fn from(p: rw::BundlePolicy) -> Self {
        match p {
            rw::BundlePolicy::Balanced => BundlePolicy::Balanced,
            rw::BundlePolicy::MaxBundle => BundlePolicy::MaxBundle,
            rw::BundlePolicy::MaxCompat => BundlePolicy::MaxCompat,
        }
    }
}

/// Whether libwebrtc gathers TCP ICE candidates.
#[pyclass(eq, eq_int)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TcpCandidatePolicy {
    /// TCP candidates are not gathered (libwebrtc default).
    Disabled = 0,
    /// TCP candidates are gathered alongside UDP.
    Enabled = 1,
}

impl From<TcpCandidatePolicy> for rw::TcpCandidatePolicy {
    fn from(p: TcpCandidatePolicy) -> Self {
        match p {
            TcpCandidatePolicy::Disabled => rw::TcpCandidatePolicy::Disabled,
            TcpCandidatePolicy::Enabled => rw::TcpCandidatePolicy::Enabled,
        }
    }
}

impl From<rw::TcpCandidatePolicy> for TcpCandidatePolicy {
    fn from(p: rw::TcpCandidatePolicy) -> Self {
        match p {
            rw::TcpCandidatePolicy::Disabled => TcpCandidatePolicy::Disabled,
            rw::TcpCandidatePolicy::Enabled => TcpCandidatePolicy::Enabled,
        }
    }
}

/// Audio vs. video.
#[pyclass(eq, eq_int)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Audio,
    Video,
    Unknown,
}

impl From<rw::MediaKind> for MediaKind {
    fn from(k: rw::MediaKind) -> Self {
        match k {
            rw::MediaKind::Audio => Self::Audio,
            rw::MediaKind::Video => Self::Video,
            rw::MediaKind::Unknown => Self::Unknown,
        }
    }
}

/// RTP transceiver direction.
#[pyclass(eq, eq_int)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TransceiverDirection {
    SendRecv,
    SendOnly,
    RecvOnly,
    Inactive,
}

impl From<TransceiverDirection> for rw::TransceiverDirection {
    fn from(d: TransceiverDirection) -> Self {
        match d {
            TransceiverDirection::SendRecv => rw::TransceiverDirection::SendRecv,
            TransceiverDirection::SendOnly => rw::TransceiverDirection::SendOnly,
            TransceiverDirection::RecvOnly => rw::TransceiverDirection::RecvOnly,
            TransceiverDirection::Inactive => rw::TransceiverDirection::Inactive,
        }
    }
}

/// A negotiable video codec, for [`Transceiver.set_codec_preferences`].
#[pyclass(eq, eq_int)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoCodec {
    Vp8,
    Vp9,
    Av1,
    H264,
    H265,
}

impl From<VideoCodec> for rw::VideoCodec {
    fn from(c: VideoCodec) -> Self {
        match c {
            VideoCodec::Vp8 => rw::VideoCodec::Vp8,
            VideoCodec::Vp9 => rw::VideoCodec::Vp9,
            VideoCodec::Av1 => rw::VideoCodec::Av1,
            VideoCodec::H264 => rw::VideoCodec::H264,
            VideoCodec::H265 => rw::VideoCodec::H265,
        }
    }
}

// ── Stats types ───────────────────────────────────────────────────────────────

/// ICE candidate-pair state (`RTCIceCandidatePairStats::state`).
#[pyclass(eq, eq_int)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum IceCandidatePairState {
    Waiting,
    InProgress,
    Failed,
    Succeeded,
    Cancelled,
}

impl From<rw::IceCandidatePairState> for IceCandidatePairState {
    fn from(s: rw::IceCandidatePairState) -> Self {
        match s {
            rw::IceCandidatePairState::Waiting => Self::Waiting,
            rw::IceCandidatePairState::InProgress => Self::InProgress,
            rw::IceCandidatePairState::Failed => Self::Failed,
            rw::IceCandidatePairState::Succeeded => Self::Succeeded,
            rw::IceCandidatePairState::Cancelled => Self::Cancelled,
        }
    }
}

/// Media kind of an RTP stream (`RTCRtpStreamStats::kind`).
#[pyclass(eq, eq_int)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum StreamKind {
    Unknown,
    Audio,
    Video,
}

impl From<rw::StreamKind> for StreamKind {
    fn from(s: rw::StreamKind) -> Self {
        match s {
            rw::StreamKind::Unknown => Self::Unknown,
            rw::StreamKind::Audio => Self::Audio,
            rw::StreamKind::Video => Self::Video,
        }
    }
}

/// Type of an ICE candidate (`RTCIceCandidateStats::candidate_type`).
///
/// `RELAY` means the media is going through a TURN server.
#[pyclass(eq, eq_int)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum IceCandidateType {
    Unknown,
    Host,
    Srflx,
    Prflx,
    Relay,
}

impl From<rw::IceCandidateType> for IceCandidateType {
    fn from(s: rw::IceCandidateType) -> Self {
        match s {
            rw::IceCandidateType::Unknown => Self::Unknown,
            rw::IceCandidateType::Host => Self::Host,
            rw::IceCandidateType::Srflx => Self::Srflx,
            rw::IceCandidateType::Prflx => Self::Prflx,
            rw::IceCandidateType::Relay => Self::Relay,
        }
    }
}

/// Transport a relayed candidate uses to reach its TURN server.
#[pyclass(eq, eq_int)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RelayProtocol {
    /// Not relayed, or not reported.
    NotRelayed,
    Udp,
    Tcp,
    Tls,
}

impl From<rw::RelayProtocol> for RelayProtocol {
    fn from(s: rw::RelayProtocol) -> Self {
        match s {
            rw::RelayProtocol::NotRelayed => Self::NotRelayed,
            rw::RelayProtocol::Udp => Self::Udp,
            rw::RelayProtocol::Tcp => Self::Tcp,
            rw::RelayProtocol::Tls => Self::Tls,
        }
    }
}

/// Subset of `RTCInboundRtpStreamStats`.
#[pyclass(get_all)]
#[derive(Clone)]
pub struct InboundRtpStats {
    pub ssrc: u32,
    /// Audio or video.
    pub kind: StreamKind,
    /// The transceiver this stream belongs to — how several tracks of one kind
    /// are told apart. `None` before the stream is negotiated.
    pub mid: Option<String>,
    /// The codec's mime type, e.g. `"video/VP9"`. `None` until the stream has
    /// a codec.
    pub codec_mime_type: Option<String>,
    pub packets_received: u32,
    pub bytes_received: u64,
    /// Jitter in seconds.
    pub jitter_s: f64,
    pub packets_lost: i32,
    /// Retransmissions this endpoint asked the sender for. Repair traffic moves
    /// before loss does, so this climbs while the stream still plays.
    pub nack_count: u32,
    /// Keyframe requests this endpoint sent because its decoder could not
    /// continue — repair having been outrun rather than keeping up.
    pub pli_count: u32,
    /// Full Intra Refresh requests this endpoint sent. Same purpose as
    /// `pli_count`; which one a decoder sends depends on the codec.
    pub fir_count: u32,
    /// Cumulative decode time in seconds.
    pub total_decode_time_s: f64,
    /// Decoded frames per second; `0.0` if not measured. Video only.
    pub frames_per_second: f64,
    pub frames_decoded: u32,
    pub frames_dropped: u32,
    /// Decoded frame size; `0` for audio, and before the first frame.
    pub frame_width: u32,
    pub frame_height: u32,
    /// Cumulative seconds the `jitter_buffer_emitted_count` frames spent in the
    /// jitter buffer — for video, from first packet to leaving for the decoder.
    pub jitter_buffer_delay_s: f64,
    /// Cumulative seconds of target delay over the same frames, with every
    /// floor in force — `Transceiver.set_jitter_buffer_minimum_delay`, a
    /// playout delay, A/V sync — less the ~10 ms render delay.
    pub jitter_buffer_target_delay_s: f64,
    /// Cumulative seconds of minimum delay over the same frames. For video,
    /// libwebrtc's own computed minimum, not a floor the app set.
    pub jitter_buffer_minimum_delay_s: f64,
    /// Frames that have left the jitter buffer: the denominator for the three
    /// cumulative delays.
    pub jitter_buffer_emitted_count: u64,
    /// Cumulative first-packet-to-decoded time in seconds, over
    /// `frames_decoded`.
    pub total_processing_delay_s: f64,
    /// The slowest timing frame of the last second, or `None` if none arrived
    /// in it. Video only.
    pub timing_frame: Option<TimingFrameInfo>,
    /// The decoder libwebrtc uses, e.g. "libvpx"; `None` before the first
    /// decoded frame and for audio. A name longer than 127 bytes is cut to them.
    pub decoder_implementation: Option<String>,
    /// Whether that decoder is the hardware one; `None` when not reported.
    pub power_efficient_decoder: Option<bool>,
    /// Audio samples played out since the stream started, per channel; `0`
    /// for video.
    pub total_samples_received: u64,
    /// The part of `total_samples_received` made up because the real samples
    /// were lost or late, cumulative; `0` for video.
    pub concealed_samples: u64,
    /// The part of `concealed_samples` that was silence anyway, cumulative.
    pub silent_concealed_samples: u64,
    /// Runs of concealed samples, cumulative: a burst of loss is one event.
    pub concealment_events: u64,
}

/// One frame libwebrtc stamped at each stage of its trip, as the receiver
/// reports it: of the timing frames in the last second, the one that took
/// longest. `sender` and `receiver` group the timestamps by the side that
/// took them; only differences within one group are exact times. All of them
/// are milliseconds on the clock `time_micros()` reads: libwebrtc moves the
/// sender's onto it once it has estimated the offset between the two sides'
/// clocks, and until then reports them as negative values that are still
/// right relative to each other. A zero or negative value is passed on as
/// libwebrtc reported it.
/// Consecutive reads can report the same frame again; compare
/// `rtp_timestamp`.
#[pyclass(get_all)]
#[derive(Clone)]
pub struct TimingFrameInfo {
    pub rtp_timestamp: u32,
    /// The sender marked this frame for its size.
    pub is_outlier: bool,
    /// The sender marked this frame because the periodic timer was due.
    pub is_timer_triggered: bool,
    pub sender: TimingFrameSenderTimestamps,
    pub receiver: TimingFrameReceiverTimestamps,
}

/// The timestamps the sender took for a `TimingFrameInfo`.
#[pyclass(get_all)]
#[derive(Clone)]
pub struct TimingFrameSenderTimestamps {
    pub capture_ms: i64,
    pub encode_start_ms: i64,
    pub encode_finish_ms: i64,
    pub packetization_finish_ms: i64,
    pub pacer_exit_ms: i64,
}

/// The timestamps the receiver (this side) took for a `TimingFrameInfo`.
#[pyclass(get_all)]
#[derive(Clone)]
pub struct TimingFrameReceiverTimestamps {
    pub receive_start_ms: i64,
    pub receive_finish_ms: i64,
    pub decode_start_ms: i64,
    pub decode_finish_ms: i64,
}

#[pymethods]
impl TimingFrameInfo {
    fn __repr__(&self) -> String {
        format!(
            "TimingFrameInfo(rtp_timestamp={}, is_outlier={}, is_timer_triggered={})",
            self.rtp_timestamp,
            if self.is_outlier { "True" } else { "False" },
            if self.is_timer_triggered {
                "True"
            } else {
                "False"
            },
        )
    }
}

#[pymethods]
impl TimingFrameSenderTimestamps {
    fn __repr__(&self) -> String {
        format!(
            "TimingFrameSenderTimestamps(capture_ms={}, encode_start_ms={}, \
             encode_finish_ms={}, packetization_finish_ms={}, pacer_exit_ms={})",
            self.capture_ms,
            self.encode_start_ms,
            self.encode_finish_ms,
            self.packetization_finish_ms,
            self.pacer_exit_ms,
        )
    }
}

#[pymethods]
impl TimingFrameReceiverTimestamps {
    fn __repr__(&self) -> String {
        format!(
            "TimingFrameReceiverTimestamps(receive_start_ms={}, receive_finish_ms={}, \
             decode_start_ms={}, decode_finish_ms={})",
            self.receive_start_ms,
            self.receive_finish_ms,
            self.decode_start_ms,
            self.decode_finish_ms,
        )
    }
}

impl From<rw::TimingFrameInfo> for TimingFrameInfo {
    fn from(t: rw::TimingFrameInfo) -> Self {
        Self {
            rtp_timestamp: t.rtp_timestamp,
            is_outlier: t.is_outlier,
            is_timer_triggered: t.is_timer_triggered,
            sender: TimingFrameSenderTimestamps {
                capture_ms: t.sender.capture_ms,
                encode_start_ms: t.sender.encode_start_ms,
                encode_finish_ms: t.sender.encode_finish_ms,
                packetization_finish_ms: t.sender.packetization_finish_ms,
                pacer_exit_ms: t.sender.pacer_exit_ms,
            },
            receiver: TimingFrameReceiverTimestamps {
                receive_start_ms: t.receiver.receive_start_ms,
                receive_finish_ms: t.receiver.receive_finish_ms,
                decode_start_ms: t.receiver.decode_start_ms,
                decode_finish_ms: t.receiver.decode_finish_ms,
            },
        }
    }
}

#[pymethods]
impl InboundRtpStats {
    fn __repr__(&self) -> String {
        format!("InboundRtpStats(ssrc={})", self.ssrc)
    }

    /// Average seconds a frame spent in the jitter buffer, or `None` before the
    /// first one left it.
    #[getter]
    fn average_jitter_buffer_delay_s(&self) -> Option<f64> {
        // Clamped like the Rust helper, which has to: a negative value cannot
        // become a Duration.
        (self.jitter_buffer_emitted_count > 0).then(|| {
            (self.jitter_buffer_delay_s / self.jitter_buffer_emitted_count as f64).max(0.0)
        })
    }
}

impl From<rw::InboundRtpStats> for InboundRtpStats {
    fn from(s: rw::InboundRtpStats) -> Self {
        Self {
            ssrc: s.ssrc,
            kind: StreamKind::from(s.kind),
            mid: s.mid,
            codec_mime_type: s.codec_mime_type,
            packets_received: s.packets_received,
            bytes_received: s.bytes_received,
            jitter_s: s.jitter_s,
            packets_lost: s.packets_lost,
            nack_count: s.nack_count,
            pli_count: s.pli_count,
            fir_count: s.fir_count,
            total_decode_time_s: s.total_decode_time_s,
            frames_per_second: s.frames_per_second,
            frames_decoded: s.frames_decoded,
            frames_dropped: s.frames_dropped,
            frame_width: s.frame_width,
            frame_height: s.frame_height,
            jitter_buffer_delay_s: s.jitter_buffer_delay_s,
            jitter_buffer_target_delay_s: s.jitter_buffer_target_delay_s,
            jitter_buffer_minimum_delay_s: s.jitter_buffer_minimum_delay_s,
            jitter_buffer_emitted_count: s.jitter_buffer_emitted_count,
            total_processing_delay_s: s.total_processing_delay_s,
            timing_frame: s.timing_frame.map(TimingFrameInfo::from),
            decoder_implementation: s.decoder_implementation,
            power_efficient_decoder: s.power_efficient_decoder,
            total_samples_received: s.total_samples_received,
            concealed_samples: s.concealed_samples,
            silent_concealed_samples: s.silent_concealed_samples,
            concealment_events: s.concealment_events,
        }
    }
}

/// Subset of `RTCOutboundRtpStreamStats`.
#[pyclass(get_all)]
#[derive(Clone)]
pub struct OutboundRtpStats {
    pub ssrc: u32,
    /// Audio or video.
    pub kind: StreamKind,
    /// The transceiver this stream belongs to — how several tracks of one kind
    /// are told apart. `None` before the stream is negotiated.
    pub mid: Option<String>,
    /// The codec's mime type, e.g. `"video/VP9"`. `None` until the stream has
    /// a codec.
    pub codec_mime_type: Option<String>,
    /// 64-bit because libwebrtc reports it that way; a 32-bit counter wrapped
    /// silently on a long-lived connection.
    pub packets_sent: u64,
    pub bytes_sent: u64,
    /// Target encoder bitrate in bps.
    pub target_bitrate_bps: f64,
    /// Round-trip time in seconds; `0.0` if not yet measured.
    ///
    /// From the receiver's RTCP report about us, so it stays `0.0` until the far
    /// end has sent one — a zero is "not measured yet", not a zero-latency link.
    pub round_trip_time_s: f64,
    /// Cumulative round-trip time in seconds, from the same report.
    pub total_round_trip_time_s: f64,
    /// Fraction of this stream the receiver reports as lost, `0.0`-`1.0`.
    pub fraction_lost: f64,
    /// Packets the receiver reports as lost. Signed, per RFC 3550.
    pub packets_lost: i32,
    /// Jitter in seconds, as the receiver reports it about this stream; `0.0`
    /// until it has sent a report.
    pub jitter_s: f64,
    pub retransmitted_packets_sent: u64,
    /// Retransmissions the receiver asked for, where
    /// `retransmitted_packets_sent` is what was sent in answer. The two differ
    /// when a request went unanswered, and they count different things.
    pub nack_count: u32,
    /// Keyframe requests the receiver sent because its decoder could not
    /// continue — the step past `nack_count`, and the bitrate spike a viewer
    /// sees as the picture snapping back.
    pub pli_count: u32,
    /// Full Intra Refresh requests the receiver sent. Same purpose as
    /// `pli_count`; which one a decoder sends depends on the codec.
    pub fir_count: u32,
    /// Encoded frames per second; `0.0` if not measured. Video only.
    pub frames_per_second: f64,
    pub frames_sent: u32,
    /// Encoded frame size; `0` for audio, and before the first frame.
    pub frame_width: u32,
    pub frame_height: u32,
    pub frames_encoded: u32,
    /// Cumulative encode time in seconds, over `frames_encoded`.
    pub total_encode_time_s: f64,
    /// Cumulative time packets waited in the pacer, in seconds. Summed over
    /// packets, not frames: divide by `packets_sent`.
    pub total_packet_send_delay_s: f64,
    /// The encoder libwebrtc uses, e.g. "libvpx"; `None` before the first
    /// encoded frame and for audio. A name longer than 127 bytes is cut to them.
    pub encoder_implementation: Option<String>,
    /// Whether that encoder is the hardware one; `None` when not reported.
    pub power_efficient_encoder: Option<bool>,
}

#[pymethods]
impl OutboundRtpStats {
    fn __repr__(&self) -> String {
        format!("OutboundRtpStats(ssrc={})", self.ssrc)
    }
}

impl From<rw::OutboundRtpStats> for OutboundRtpStats {
    fn from(s: rw::OutboundRtpStats) -> Self {
        Self {
            ssrc: s.ssrc,
            kind: StreamKind::from(s.kind),
            mid: s.mid,
            codec_mime_type: s.codec_mime_type,
            packets_sent: s.packets_sent,
            bytes_sent: s.bytes_sent,
            target_bitrate_bps: s.target_bitrate_bps,
            round_trip_time_s: s.round_trip_time_s,
            total_round_trip_time_s: s.total_round_trip_time_s,
            fraction_lost: s.fraction_lost,
            packets_lost: s.packets_lost,
            jitter_s: s.jitter_s,
            retransmitted_packets_sent: s.retransmitted_packets_sent,
            nack_count: s.nack_count,
            pli_count: s.pli_count,
            fir_count: s.fir_count,
            frames_per_second: s.frames_per_second,
            frames_sent: s.frames_sent,
            frame_width: s.frame_width,
            frame_height: s.frame_height,
            frames_encoded: s.frames_encoded,
            total_encode_time_s: s.total_encode_time_s,
            total_packet_send_delay_s: s.total_packet_send_delay_s,
            encoder_implementation: s.encoder_implementation,
            power_efficient_encoder: s.power_efficient_encoder,
        }
    }
}

/// Subset of `RTCIceCandidatePairStats`.
#[pyclass(get_all)]
#[derive(Clone)]
pub struct IceCandidatePairStats {
    /// Current RTT in seconds; `0.0` if not yet measured.
    pub current_round_trip_time_s: f64,
    /// Cumulative RTT in seconds across every check on this pair.
    pub total_round_trip_time_s: f64,
    pub priority: u64,
    pub state: IceCandidatePairState,
    /// Whether ICE selected this pair. Read this rather than inferring the
    /// selected pair from `state` and `priority`.
    pub nominated: bool,
    pub writable: bool,
    /// Congestion-control estimates in bps; `0.0` when the engine has none yet.
    pub available_outgoing_bitrate_bps: f64,
    pub available_incoming_bitrate_bps: f64,
    /// Everything this pair carried - RTCP and data channel included, so wider
    /// than the per-stream RTP counters.
    pub bytes_sent: u64,
    pub bytes_received: u64,
    pub packets_sent: u64,
    pub packets_received: u64,
    /// Type of this pair's *local* candidate. `RELAY` says the session is going
    /// through TURN.
    pub local_candidate_type: IceCandidateType,
    /// Transport to the TURN server, when relayed.
    pub local_relay_protocol: RelayProtocol,
}

#[pymethods]
impl IceCandidatePairStats {
    fn __repr__(&self) -> String {
        format!("IceCandidatePairStats(state={:?})", self.state as i32)
    }
}

impl From<rw::IceCandidatePairStats> for IceCandidatePairStats {
    fn from(s: rw::IceCandidatePairStats) -> Self {
        Self {
            current_round_trip_time_s: s.current_round_trip_time_s,
            total_round_trip_time_s: s.total_round_trip_time_s,
            priority: s.priority,
            state: IceCandidatePairState::from(s.state),
            nominated: s.nominated,
            writable: s.writable,
            available_outgoing_bitrate_bps: s.available_outgoing_bitrate_bps,
            available_incoming_bitrate_bps: s.available_incoming_bitrate_bps,
            bytes_sent: s.bytes_sent,
            bytes_received: s.bytes_received,
            packets_sent: s.packets_sent,
            packets_received: s.packets_received,
            local_candidate_type: IceCandidateType::from(s.local_candidate_type),
            local_relay_protocol: RelayProtocol::from(s.local_relay_protocol),
        }
    }
}

/// One data channel's counters (`RTCDataChannelStats`).
///
/// A message is what the application sent or received in one call, however
/// many SCTP chunks carried it. On a chunked channel libwebrtc sees each frame
/// as a message, so these count frames there.
#[pyclass(get_all)]
#[derive(Clone)]
pub struct DataChannelStats {
    /// The channel's label, which may be empty; `None` when absent or longer
    /// than 62 bytes.
    pub label: Option<String>,
    /// The SCTP stream id; `None` before it is assigned.
    pub id: Option<u16>,
    pub state: DataChannelState,
    pub messages_sent: u32,
    pub bytes_sent: u64,
    pub messages_received: u32,
    pub bytes_received: u64,
}

#[pymethods]
impl DataChannelStats {
    fn __repr__(&self) -> String {
        format!(
            "DataChannelStats(label={:?}, sent={}, received={})",
            self.label, self.messages_sent, self.messages_received
        )
    }
}

impl From<rw::DataChannelStats> for DataChannelStats {
    fn from(s: rw::DataChannelStats) -> Self {
        Self {
            label: s.label,
            id: s.id,
            state: DataChannelState::from(s.state),
            messages_sent: s.messages_sent,
            bytes_sent: s.bytes_sent,
            messages_received: s.messages_received,
            bytes_received: s.bytes_received,
        }
    }
}

/// Running totals of a chunked channel's messages, since it opened.
///
/// Every time is in seconds and summed over the messages that finished the
/// step, so the average over an interval is the change in a time divided by
/// the change in its count.
#[pyclass(get_all)]
#[derive(Clone)]
pub struct ChunkingStats {
    /// Messages whose last frame was handed to the native channel.
    pub messages_sent: u64,
    /// Frames handed to the native channel.
    pub frames_sent: u64,
    /// From the message being in the queue (when `enqueue_s` ends) to its
    /// first frame leaving it.
    pub queue_wait_s: f64,
    /// From `send` until the message is in the queue: deciding the chunking
    /// on the channel's first send, the channel state check, the wait for the
    /// queue's lock and the copy into it. `queue_wait_s` starts after it.
    pub enqueue_s: f64,
    /// Within `queue_wait_s`, for each message's first frame: reading
    /// libwebrtc's buffered amount before taking the frame.
    pub first_check_s: f64,
    /// Within `queue_wait_s`: cutting the message's first frame off the queue.
    pub first_build_s: f64,
    /// Within `queue_wait_s`: libwebrtc's `Send` of the message's first frame.
    pub first_native_s: f64,
    /// libwebrtc's `Send` of every frame, summed over `frames_sent`.
    pub native_send_s: f64,
    /// From a message's first frame to its last being handed to the native
    /// channel.
    pub send_s: f64,
    /// Times the pump stopped with frames still queued because the native
    /// buffer was at the high-water mark.
    pub stalls: u64,
    /// The time the pump spent stopped that way.
    pub stall_s: f64,
    /// Messages the reassembler completed, including dropped oversized ones.
    pub messages_received: u64,
    /// Frames received.
    pub frames_received: u64,
    /// From a message's first frame arriving to its last.
    pub reassembly_s: f64,
}

#[pymethods]
impl ChunkingStats {
    fn __repr__(&self) -> String {
        format!(
            "ChunkingStats(messages_sent={}, messages_received={})",
            self.messages_sent, self.messages_received
        )
    }
}

impl From<rw::ChunkingStats> for ChunkingStats {
    fn from(s: rw::ChunkingStats) -> Self {
        Self {
            messages_sent: s.messages_sent,
            frames_sent: s.frames_sent,
            queue_wait_s: s.queue_wait_s,
            enqueue_s: s.enqueue_s,
            first_check_s: s.first_check_s,
            first_build_s: s.first_build_s,
            first_native_s: s.first_native_s,
            native_send_s: s.native_send_s,
            send_s: s.send_s,
            stalls: s.stalls,
            stall_s: s.stall_s,
            messages_received: s.messages_received,
            frames_received: s.frames_received,
            reassembly_s: s.reassembly_s,
        }
    }
}

/// The SCTP association that carries a connection's data channels, as dcsctp
/// tracks it. Counters are cumulative; the rest are its state when read.
#[pyclass(get_all)]
#[derive(Clone)]
pub struct SctpStats {
    pub packets_sent: u64,
    pub messages_sent: u64,
    /// Packets that carried a retransmitted chunk.
    pub packets_retransmitted: u64,
    /// Retransmitted payload and chunk headers.
    pub bytes_retransmitted: u64,
    pub packets_received: u64,
    pub messages_received: u64,
    /// How much may be in flight before an acknowledgement.
    pub congestion_window_bytes: u64,
    /// Chunks in flight, not yet acknowledged.
    pub unacked_chunks: u64,
    /// The smoothed round trip time, in milliseconds.
    pub smoothed_rtt_ms: i32,
    /// The receive window the peer last announced.
    pub peer_receive_window_bytes: u32,
    /// Whether both ends negotiated message interleaving.
    pub message_interleaving: bool,
}

#[pymethods]
impl SctpStats {
    fn __repr__(&self) -> String {
        format!(
            "SctpStats(cwnd={}, srtt_ms={})",
            self.congestion_window_bytes, self.smoothed_rtt_ms
        )
    }
}

impl From<rw::SctpStats> for SctpStats {
    fn from(s: rw::SctpStats) -> Self {
        Self {
            packets_sent: s.packets_sent,
            messages_sent: s.messages_sent,
            packets_retransmitted: s.packets_retransmitted,
            bytes_retransmitted: s.bytes_retransmitted,
            packets_received: s.packets_received,
            messages_received: s.messages_received,
            congestion_window_bytes: s.congestion_window_bytes,
            unacked_chunks: s.unacked_chunks,
            smoothed_rtt_ms: s.smoothed_rtt_ms,
            peer_receive_window_bytes: s.peer_receive_window_bytes,
            message_interleaving: s.message_interleaving,
        }
    }
}

/// Snapshot delivered by `PeerConnection.get_stats()`.
#[pyclass(get_all)]
#[derive(Clone)]
pub struct StatsReport {
    pub inbound_rtp: Vec<InboundRtpStats>,
    pub outbound_rtp: Vec<OutboundRtpStats>,
    pub candidate_pairs: Vec<IceCandidatePairStats>,
    pub data_channels: Vec<DataChannelStats>,
    /// The SCTP association; `None` before a data channel has created it.
    pub sctp: Option<SctpStats>,
}

#[pymethods]
impl StatsReport {
    fn __repr__(&self) -> String {
        format!(
            "StatsReport(inbound={}, outbound={}, pairs={}, data_channels={})",
            self.inbound_rtp.len(),
            self.outbound_rtp.len(),
            self.candidate_pairs.len(),
            self.data_channels.len()
        )
    }
}

impl From<rw::StatsReport> for StatsReport {
    fn from(r: rw::StatsReport) -> Self {
        Self {
            inbound_rtp: r.inbound_rtp.into_iter().map(Into::into).collect(),
            outbound_rtp: r.outbound_rtp.into_iter().map(Into::into).collect(),
            candidate_pairs: r.candidate_pairs.into_iter().map(Into::into).collect(),
            data_channels: r.data_channels.into_iter().map(Into::into).collect(),
            sctp: r.sctp.map(Into::into),
        }
    }
}

// ── FrameMetadata ─────────────────────────────────────────────────────────────

/// Whether the remote peer has declared that it strips metadata trailers.
///
/// Obtained from `PeerConnection.frame_metadata_gate()`. It starts closed and is
/// armed by `set_remote_description`, which opens it when the remote description
/// declares `FRAME_METADATA_ATTRIBUTE`. The library consults the gate internally
/// when appending trailers; callers do not need to check it before pushing
/// `user_data`.
#[pyclass]
#[derive(Clone, Default)]
pub struct FrameMetadataGate {
    inner: rw::FrameMetadataGate,
}

#[pymethods]
impl FrameMetadataGate {
    /// A closed gate, not attached to any peer connection.
    ///
    /// Useful in tests and for a sender that negotiated support out of band.
    /// Production code takes one from `PeerConnection.frame_metadata_gate()` so
    /// that `set_remote_description` arms it.
    #[new]
    fn new() -> Self {
        Self::default()
    }

    /// Whether trailers may be appended.
    fn is_open(&self) -> bool {
        self.inner.is_open()
    }

    fn __repr__(&self) -> String {
        format!(
            "FrameMetadataGate({})",
            if self.inner.is_open() {
                "open"
            } else {
                "closed"
            }
        )
    }
}

/// Metadata attached to a video frame via the packet trailer.
///
/// All fields default to zero / empty when not set by the sender.
#[pyclass]
#[derive(Clone, Default)]
pub struct FrameMetadata {
    /// Application-level frame counter (0 = unset).
    #[pyo3(get, set)]
    pub frame_id: u64,
    /// When the frame was captured, in microseconds (0 = unset).
    ///
    /// The value the sender declared, untouched — read from the sender's own
    /// clock, so differences between stamps from one sender are all a receiver
    /// can take from it. A sender that declares none gets `time_micros()` read
    /// on its behalf. On Apple platforms that clock counts from the first time
    /// the sending process reads it, starting at one hour.
    #[pyo3(get, set)]
    pub capture_time_us: u64,
    /// Arbitrary application payload (bytes).
    pub user_data: Vec<u8>,
}

#[pymethods]
impl FrameMetadata {
    #[new]
    #[pyo3(signature = (frame_id=0, capture_time_us=0, user_data=vec![]))]
    fn new(frame_id: u64, capture_time_us: u64, user_data: Vec<u8>) -> Self {
        Self {
            frame_id,
            capture_time_us,
            user_data,
        }
    }
    /// Returns `user_data` as Python `bytes`.
    #[getter]
    fn user_data<'py>(&self, py: Python<'py>) -> pyo3::Bound<'py, PyBytes> {
        PyBytes::new_bound(py, &self.user_data)
    }

    /// Sets `user_data` from Python `bytes` or any buffer.
    #[setter]
    fn set_user_data(&mut self, data: Vec<u8>) {
        self.user_data = data;
    }

    fn __repr__(&self) -> String {
        format!(
            "FrameMetadata(frame_id={}, capture_time_us={}, user_data={} bytes)",
            self.frame_id,
            self.capture_time_us,
            self.user_data.len()
        )
    }
}

impl From<rw::FrameMetadata> for FrameMetadata {
    fn from(m: rw::FrameMetadata) -> Self {
        Self {
            frame_id: m.frame_id,
            capture_time_us: m.capture_time_us,
            user_data: m.user_data,
        }
    }
}

// ── Track ─────────────────────────────────────────────────────────────────────

/// A media track — local (push frames) or remote (attach a sink).
///
/// Video frames are delivered as BGRA bytes (`width * height * 4`), or as
/// RGB24 bytes (`width * height * 3`, R,G,B) with `format="rgb24"`.
/// Audio frames are interleaved signed 16-bit little-endian PCM bytes.
pub(crate) enum NativeTrack {
    Video(Arc<rw::VideoTrack>),
    Audio(Arc<rw::AudioTrack>),
}

/// Time a callback spent getting into Python, added up just before each call,
/// all under one lock so a reading's times and count describe the same frames
/// or messages. The hand-off runs from the native side handing over a frame or
/// a message until the Python callback is called: the wait for the GIL and the
/// copy into `bytes`.
#[derive(Default)]
struct HandoffTotals(Mutex<HandoffSums>);

#[derive(Default, Clone, Copy)]
struct HandoffSums {
    /// The native sink's conversion, for video frames.
    convert_ns: u64,
    handoff_ns: u64,
    count: u64,
}

impl HandoffTotals {
    fn add(&self, convert: std::time::Duration, since: std::time::Instant) {
        let ns = |d: std::time::Duration| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX);
        let handoff_ns = ns(since.elapsed());
        let mut sums = self.0.lock().unwrap();
        sums.convert_ns = sums.convert_ns.saturating_add(ns(convert));
        sums.handoff_ns = sums.handoff_ns.saturating_add(handoff_ns);
        sums.count += 1;
    }

    fn sums(&self) -> HandoffSums {
        *self.0.lock().unwrap()
    }
}

/// How long a remote video track took to hand decoded frames to its
/// `on_video_frame` callback, added up since the callback was set.
///
/// Divide a time by `frames` for a frame's mean.
#[pyclass(get_all)]
#[derive(Clone)]
pub struct HandoffStats {
    /// From libwebrtc handing over a decoded frame, before its conversion to
    /// BGRA or RGB24, until the native closure has it.
    pub convert_s: f64,
    /// From the native closure until the callback is called: the wait for the
    /// GIL and the copy into `bytes`.
    pub handoff_s: f64,
    /// The frames the callback received.
    pub frames: u64,
}

#[pymethods]
impl HandoffStats {
    fn __repr__(&self) -> String {
        format!(
            "HandoffStats(convert_s={}, handoff_s={}, frames={})",
            self.convert_s, self.handoff_s, self.frames
        )
    }
}

/// How long a data channel took to hand whole messages to its `on_message`
/// callback, added up since the callback was set.
///
/// Divide `handoff_s` by `messages` for a message's mean.
#[pyclass(get_all)]
#[derive(Clone)]
pub struct MessageHandoffStats {
    /// From the engine handing over a whole message (after its reassembly, on
    /// a chunked channel) until the callback is called: the wait for the GIL
    /// and the copy into `bytes`.
    pub handoff_s: f64,
    /// The messages the callback received.
    pub messages: u64,
}

#[pymethods]
impl MessageHandoffStats {
    fn __repr__(&self) -> String {
        format!(
            "MessageHandoffStats(handoff_s={}, messages={})",
            self.handoff_s, self.messages
        )
    }
}

#[pyclass]
pub struct Track {
    // Arc, not ManuallyDrop, so Transceiver.set_track can clone a handle into a
    // spawn_blocking future while this Python object keeps its own handle.
    inner: Option<NativeTrack>,
    // The totals of the frame callback attached last; a new one starts at zero.
    handoff: Mutex<Arc<HandoffTotals>>,
}

impl Track {
    /// Borrows the native video track, or fails if this is an audio track
    /// (or the object was dropped).
    fn video(&self) -> PyResult<&Arc<rw::VideoTrack>> {
        match self.inner.as_ref() {
            Some(NativeTrack::Video(v)) => Ok(v),
            Some(NativeTrack::Audio(_)) => Err(PyRuntimeError::new_err("track is an audio track")),
            None => Err(PyRuntimeError::new_err("Track used after being dropped")),
        }
    }

    /// Borrows the native audio track, or fails if this is a video track
    /// (or the object was dropped).
    fn audio(&self) -> PyResult<&Arc<rw::AudioTrack>> {
        match self.inner.as_ref() {
            Some(NativeTrack::Audio(a)) => Ok(a),
            Some(NativeTrack::Video(_)) => Err(PyRuntimeError::new_err("track is a video track")),
            None => Err(PyRuntimeError::new_err("Track used after being dropped")),
        }
    }
}

#[pymethods]
impl Track {
    fn kind(&self) -> PyResult<MediaKind> {
        match self.inner.as_ref() {
            Some(NativeTrack::Video(_)) => Ok(MediaKind::Video),
            Some(NativeTrack::Audio(_)) => Ok(MediaKind::Audio),
            None => Err(PyRuntimeError::new_err("Track used after being dropped")),
        }
    }

    /// Push a raw video frame into a local video track: `width * height`
    /// pixels of `format`, row after row with no padding — `"bgra"` (the
    /// default, 4 bytes a pixel, B,G,R,A) or `"rgb24"` (3 bytes a pixel,
    /// R,G,B), in any case. Either is converted to the encoder's I420
    /// natively, so a caller holding RGB pixels pushes them as they are.
    /// Raises `ValueError` for an unknown format and `RuntimeError` when
    /// `pixels` is shorter than the size needs or the size is zero.
    ///
    /// Pass `user_data` (bytes) to embed per-frame metadata in the encoded
    /// packet trailer. `frame_id` is computed automatically. Nothing else has to
    /// be arranged: the trailer is appended once the peer has declared that it
    /// strips them, and `user_data` is silently dropped while it has not. See
    /// `PeerConnection.frame_metadata_gate()`.
    ///
    /// Pass `capture_time_us` (from `time_micros()`) to say when the frame was
    /// captured, instead of letting it inherit the moment it reached the
    /// encoder. Stamping a video frame and the audio produced with it from one
    /// `time_micros()` read is what lets the receiver play them together, and the
    /// trailer carries the same value exactly, so the far end reads the number
    /// this caller put on the frame — several tracks stamped with one read arrive
    /// carrying that one stamp. Without it the frame is stamped from a
    /// `time_micros()` read taken here. On Apple platforms a capture time that
    /// is not a recent reading of `time_micros()` is not used to time the frame,
    /// which is timed on arrival; a trailer still carries it exactly.
    /// Independent of `user_data`: a frame can carry either, both, or neither.
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (pixels, width, height, user_data=None, capture_time_us=None, format="bgra"))]
    fn push_video_frame(
        &self,
        py: Python,
        pixels: &[u8],
        width: u32,
        height: u32,
        user_data: Option<&[u8]>,
        capture_time_us: Option<i64>,
        format: &str,
    ) -> PyResult<()> {
        let format = pixel_format(format)?;
        let bpp = format.bytes_per_pixel();
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(bpp))
            .ok_or_else(|| {
                PyRuntimeError::new_err(format!(
                    "frame dimensions overflow: {width}×{height}×{bpp} exceeds usize"
                ))
            })?;
        if pixels.len() < expected {
            return Err(PyRuntimeError::new_err(format!(
                "pixel buffer too short: need {expected} bytes for {width}×{height}, got {}",
                pixels.len()
            )));
        }
        let native = Arc::clone(self.video()?);
        let owned = pixels.to_vec();
        let user_data = user_data.map(<[u8]>::to_vec);
        py.allow_threads(|| {
            let frame = rw::VideoFrame::new(&owned, width, height).with_format(format);
            match (user_data, capture_time_us) {
                (Some(ud), Some(us)) => native.push_frame_with_metadata_at(frame, &ud, us),
                (Some(ud), None) => native.push_frame_with_metadata(frame, &ud),
                (None, Some(us)) => native.push_frame_at(frame, us),
                (None, None) => native.push_frame(frame),
            }
            .map_err(err)
        })
    }

    /// Register a callback for decoded video frames from a remote track, as
    /// `format`: `"bgra"` (the default, `width * height * 4` bytes, B,G,R,A)
    /// or `"rgb24"` (`width * height * 3` bytes, R,G,B), in any case,
    /// converted from the decoder's output natively, in one step. Replaces
    /// any callback set before, of either format; `handoff_stats` counts from
    /// here. Raises `ValueError` for an unknown format.
    ///
    /// Signature: `callback(pixels: bytes, width: int, height: int, metadata: FrameMetadata | None)`
    ///
    /// For backward compatibility with 3-argument callbacks
    /// `callback(pixels, width, height)`, the 4-argument call is retried as a
    /// 3-argument call on `TypeError` when `metadata` is `None`.
    #[pyo3(signature = (callback, format="bgra"))]
    fn on_video_frame(&mut self, py: Python, callback: PyObject, format: &str) -> PyResult<()> {
        let format = pixel_format(format)?;
        let native = Arc::clone(self.video()?);
        let handoff = Arc::new(HandoffTotals::default());
        *self.handoff.lock().unwrap() = Arc::clone(&handoff);
        // Attaching a sink dispatches synchronously to the worker thread, which
        // is also where another track's frame callback re-enters Python. The GIL
        // has to be free across the dispatch or the two deadlock.
        py.allow_threads(|| {
            native.on_frame_as_timed(format, move |frame, convert| {
                let handed_at = std::time::Instant::now();
                with_python(|py| {
                    let bytes = PyBytes::new_bound(py, frame.pixels);
                    let meta = frame.metadata.map(|m| {
                        Py::new(py, FrameMetadata::from(m))
                            .map(|p| p.into_any())
                            .unwrap_or_else(|_| py.None())
                    });
                    handoff.add(convert, handed_at);
                    match meta {
                        Some(m) => {
                            let _ = callback.call1(py, (bytes, frame.width, frame.height, m));
                        }
                        None => {
                            // Try 4-arg (with None); fall back to legacy 3-arg on TypeError.
                            let result = callback
                                .call1(py, (bytes.clone(), frame.width, frame.height, py.None()));
                            if result.is_err() {
                                let _ = callback.call1(py, (bytes, frame.width, frame.height));
                            }
                        }
                    }
                });
            });
        });
        Ok(())
    }

    /// How long this remote video track took to hand decoded frames to the
    /// `on_video_frame` callback, added up since the callback was set. All zero before a callback is set.
    fn handoff_stats(&self) -> PyResult<HandoffStats> {
        self.video()?;
        let sums = self.handoff.lock().unwrap().sums();
        Ok(HandoffStats {
            convert_s: sums.convert_ns as f64 / 1e9,
            handoff_s: sums.handoff_ns as f64 / 1e9,
            frames: sums.count,
        })
    }

    /// Push interleaved signed 16-bit little-endian PCM to a local audio track
    /// created with `factory.create_audio_track_with_local_source()`. `pcm`
    /// must have even byte length (2 bytes per i16 sample). No-op for ADM-
    /// backed or remote tracks.
    ///
    /// Pass `capture_time_us` (from `time_micros()`) to say when the audio was
    /// captured. A track's RTP timestamp otherwise counts only the samples it
    /// has been handed, which says how much audio exists but not when it
    /// happened; giving this the same value as the video captured alongside it
    /// is what lets the receiver play the two together. On Apple platforms a
    /// capture time that is not a recent reading of `time_micros()` is not
    /// used: the audio is timed on arrival.
    #[pyo3(signature = (pcm, sample_rate, channels, capture_time_us=None))]
    fn push_pcm(
        &self,
        py: Python,
        pcm: &[u8],
        sample_rate: u32,
        channels: u32,
        capture_time_us: Option<i64>,
    ) -> PyResult<()> {
        if !pcm.len().is_multiple_of(2) {
            return Err(PyRuntimeError::new_err("pcm byte length must be even"));
        }
        let samples: Vec<i16> = pcm
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        let native = Arc::clone(self.audio()?);
        py.allow_threads(|| match capture_time_us {
            Some(us) => {
                native.push_frame_at(rw::AudioFrame::new(&samples, sample_rate, channels), us)
            }
            None => native.push_frame(rw::AudioFrame::new(&samples, sample_rate, channels)),
        })
        .map_err(err)
    }

    /// Register `callback(fb)` for encoder feedback on a track created with
    /// `inline_encoder` (`TrackVideoEncoder`'s inline form). `fb` is a
    /// `KeyFrameRequest` or a `RateUpdate`; respond to the former by making
    /// the next callback return a key frame.
    ///
    /// Raises on builtin-encoder tracks (they adapt internally) and on audio
    /// tracks. Latest registration wins.
    fn on_encoder_feedback(&mut self, py: Python, callback: PyObject) -> PyResult<()> {
        let native = Arc::clone(self.video()?);
        py.allow_threads(|| {
            native.on_encoder_feedback(move |fb| {
                with_python(|py| match fb {
                    rw::EncoderFeedback::KeyFrameRequest => {
                        let _ = callback.call1(py, (KeyFrameRequest,));
                    }
                    rw::EncoderFeedback::RateUpdate {
                        bitrate_bps,
                        framerate_fps,
                    } => {
                        let _ = callback.call1(
                            py,
                            (RateUpdate {
                                bitrate_bps,
                                framerate_fps,
                            },),
                        );
                    }
                    _ => {}
                });
            })
        })
        .map_err(err)
    }

    /// Register `callback(pcm: bytes, sample_rate, channels, frames)` for
    /// decoded audio from a remote track. `pcm` is i16 little-endian.
    fn on_audio_frame(&mut self, py: Python, callback: PyObject) -> PyResult<()> {
        let native = Arc::clone(self.audio()?);
        // Same worker-thread dispatch as `on_video_frame`.
        py.allow_threads(|| {
            native.on_frame(move |frame| {
                with_python(|py| {
                    let raw: Vec<u8> = frame.pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
                    let bytes = PyBytes::new_bound(py, &raw);
                    let _ = callback
                        .call1(py, (bytes, frame.sample_rate, frame.channels, frame.frames));
                });
            });
        });
        Ok(())
    }
}

impl Track {
    fn from_video(track: rw::VideoTrack) -> Self {
        Self {
            inner: Some(NativeTrack::Video(Arc::new(track))),
            handoff: Mutex::default(),
        }
    }

    fn from_audio(track: rw::AudioTrack) -> Self {
        Self {
            inner: Some(NativeTrack::Audio(Arc::new(track))),
            handoff: Mutex::default(),
        }
    }

    fn from_remote(track: rw::RemoteTrack) -> Self {
        match track {
            rw::RemoteTrack::Video(t) => Self::from_video(t),
            rw::RemoteTrack::Audio(t) => Self::from_audio(t),
        }
    }
}

impl Drop for Track {
    fn drop(&mut self) {
        // Releasing the native track dispatches to the thread that owns it,
        // where a frame or candidate callback may be inside Python. Release the
        // GIL so that callback can finish and the dispatch can be serviced. Taking
        // the Arc out and dropping it with the GIL released is correct whether or
        // not this is the last handle, same reasoning as Transceiver's Drop.
        let inner = self.inner.take();
        Python::with_gil(|py| py.allow_threads(|| drop(inner)));
    }
}

// ── EncodedVideoTrack ─────────────────────────────────────────────────────────

/// An H.264/VP8/VP9 pre-encoded video track.
///
/// Obtain from `PeerConnectionFactory.with_encoded_video_track()`. Push
/// compressed frames with `push_encoded_frame`. Use `add_to_peer_connection`
/// or `add_transceiver` to wire it into a `PeerConnection`.
#[pyclass]
pub struct EncodedVideoTrack {
    // Arc, not ManuallyDrop, for the same reason as `Track`.
    inner: Option<Arc<rw::EncodedVideoTrack>>,
}

impl EncodedVideoTrack {
    /// Borrows the native track, on the same terms as `Track::native`.
    fn native(&self) -> PyResult<&Arc<rw::EncodedVideoTrack>> {
        self.inner
            .as_ref()
            .ok_or_else(|| PyRuntimeError::new_err("EncodedVideoTrack used after being dropped"))
    }
}

impl Drop for EncodedVideoTrack {
    fn drop(&mut self) {
        // Wraps a native track; same dispatch-on-release as `Track`.
        let inner = self.inner.take();
        Python::with_gil(|py| py.allow_threads(|| drop(inner)));
    }
}

#[pymethods]
impl EncodedVideoTrack {
    /// Push a compressed video frame.
    ///
    /// Push a compressed video frame.
    ///
    /// `data` — Annex-B H.264 or VP8/VP9 payload.
    /// Pass `width=0`, `height=0`, `rtp_timestamp=0` to inherit from the
    /// track's configured resolution.
    /// Pass `user_data` (bytes) to embed per-frame metadata in the encoded
    /// packet trailer (same mechanism as `Track.push_video_frame`). Metadata
    /// is only sent when the peer has negotiated support; otherwise `user_data`
    /// is silently dropped.
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (data, is_key_frame=false, width=0, height=0, rtp_timestamp=0, user_data=None))]
    fn push_encoded_frame(
        &self,
        py: Python,
        data: &[u8],
        is_key_frame: bool,
        width: u32,
        height: u32,
        rtp_timestamp: u32,
        user_data: Option<&[u8]>,
    ) -> PyResult<()> {
        let native = Arc::clone(self.native()?);
        let frame = rw::EncodedVideoFrame {
            data: data.to_vec(),
            is_key_frame,
            width,
            height,
            rtp_timestamp,
        };
        py.allow_threads(|| match user_data {
            Some(ud) => native.push_frame_with_metadata(frame, ud),
            None => native.push_frame(frame),
        })
        .map_err(err)
    }

    /// Register `callback(fb)` for encoder feedback — answer
    /// `KeyFrameRequest` by pushing an IDR promptly, adapt your encoder on
    /// `RateUpdate { bitrate_bps, framerate_fps }`. Latest registration wins.
    fn on_encoder_feedback(&mut self, callback: PyObject) -> PyResult<()> {
        self.native()?.on_encoder_feedback(move |fb| {
            with_python(|py| match fb {
                rw::EncoderFeedback::KeyFrameRequest => {
                    let _ = callback.call1(py, (KeyFrameRequest,));
                }
                rw::EncoderFeedback::RateUpdate {
                    bitrate_bps,
                    framerate_fps,
                } => {
                    let _ = callback.call1(
                        py,
                        (RateUpdate {
                            bitrate_bps,
                            framerate_fps,
                        },),
                    );
                }
                _ => {}
            });
        });
        Ok(())
    }

    /// Add this track to a peer connection via `add_track` (creates a sendrecv
    /// transceiver automatically).
    fn add_to_peer_connection(&self, py: Python, pc: &PeerConnection) -> PyResult<()> {
        let native = Arc::clone(self.native()?);
        py.allow_threads(|| pc.pc().add_track(native.track()))
            .map_err(err)
    }

    /// Add a transceiver of the given `direction` for this track. Returns the
    /// `Transceiver` (its `mid` is set after SDP exchange).
    fn add_transceiver(
        &self,
        py: Python,
        pc: &PeerConnection,
        direction: TransceiverDirection,
    ) -> PyResult<Transceiver> {
        let native = Arc::clone(self.native()?);
        let track = native.track();
        let t = py
            .allow_threads(|| {
                pc.pc().add_transceiver(
                    rw::MediaKind::Video,
                    rw::TransceiverDirection::from(direction),
                )
            })
            .map_err(err)?;
        py.allow_threads(|| t.set_track(track)).map_err(err)?;
        Ok(Transceiver {
            inner: Some(Arc::new(t)),
        })
    }
}

// ── FrameAction ───────────────────────────────────────────────────────────────

/// What a FrameTransform callback should do with the frame.
#[pyclass(eq, eq_int)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FrameAction {
    /// Forward the frame downstream (send it / hand it to the decoder).
    Forward = 0,
    /// Drop the frame: on receive this bypasses the decoder; on send nothing
    /// is transmitted.
    Drop = 1,
}

impl From<rw::FrameAction> for FrameAction {
    fn from(a: rw::FrameAction) -> Self {
        match a {
            rw::FrameAction::Forward => Self::Forward,
            rw::FrameAction::Drop => Self::Drop,
        }
    }
}

impl From<FrameAction> for rw::FrameAction {
    fn from(a: FrameAction) -> Self {
        match a {
            FrameAction::Forward => Self::Forward,
            FrameAction::Drop => Self::Drop,
        }
    }
}

// ── EncodedFrame ──────────────────────────────────────────────────────────────

/// A snapshot of an encoded frame passed to a `FrameTransform` callback.
///
/// `data` is a Python `bytes` object. Call `replace_data(new_bytes)` inside
/// the callback to substitute the payload; the new bytes are forwarded
/// downstream when the callback returns `FrameAction.Forward`.
#[pyclass]
pub struct EncodedFrame {
    data: Vec<u8>,
    is_key_frame: bool,
    ssrc: u32,
    timestamp: u32,
    capture_time_ms: i64,
    // Replacement written by replace_data(); read back by the transform
    // closure after the Python callback returns.
    replacement: Arc<Mutex<Option<Vec<u8>>>>,
}

#[pymethods]
impl EncodedFrame {
    #[getter]
    fn data<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        PyBytes::new_bound(py, &self.data)
    }
    #[getter]
    fn is_key_frame(&self) -> bool {
        self.is_key_frame
    }
    #[getter]
    fn ssrc(&self) -> u32 {
        self.ssrc
    }
    #[getter]
    fn timestamp(&self) -> u32 {
        self.timestamp
    }
    /// Capture time in milliseconds. For a sent frame, on the clock
    /// `time_micros()` reads; for a received frame, the sender's absolute
    /// capture time. Zero or less when unavailable. On Apple platforms a sent
    /// frame's value is its capture time's millisecond or the next one.
    #[getter]
    fn capture_time_ms(&self) -> i64 {
        self.capture_time_ms
    }
    /// Replace this frame's encoded payload. Must be called inside the
    /// FrameTransform callback.
    fn replace_data(&self, new_data: Vec<u8>) {
        if let Ok(mut g) = self.replacement.lock() {
            *g = Some(new_data);
        }
    }
}

// ── FrameTransform ────────────────────────────────────────────────────────────

/// An encoded-frame transformer. Attach to a transceiver's sender or receiver
/// via `Transceiver.set_sender_transform` / `set_receiver_transform`.
///
/// Create from a Python callable with `FrameTransform(callback)` and attach
/// via `Transceiver.set_sender_transform()` / `set_receiver_transform()`.
#[pyclass]
pub struct FrameTransform {
    inner: rw::FrameTransform,
}

#[pymethods]
impl FrameTransform {
    /// Create a transform from a Python callable.
    ///
    /// Signature: `callback(frame: EncodedFrame) -> FrameAction`
    ///
    /// The callback runs on a WebRTC thread; acquire the GIL automatically.
    /// Call `frame.replace_data(bytes)` inside the callback to substitute the
    /// encoded payload before returning `FrameAction.Forward`.
    #[new]
    fn new(cb: PyObject) -> Self {
        let inner = rw::FrameTransform::new(move |frame| {
            with_python(|py| {
                let replacement = Arc::new(Mutex::new(None::<Vec<u8>>));
                let py_frame = match Py::new(
                    py,
                    EncodedFrame {
                        data: frame.data.to_vec(),
                        is_key_frame: frame.is_key_frame,
                        ssrc: frame.ssrc,
                        timestamp: frame.timestamp,
                        capture_time_ms: frame.capture_time_ms,
                        replacement: replacement.clone(),
                    },
                ) {
                    Ok(f) => f,
                    Err(_) => return rw::FrameAction::Forward,
                };
                let action = cb
                    .call1(py, (py_frame,))
                    .ok()
                    .and_then(|r| r.extract::<FrameAction>(py).ok())
                    .unwrap_or(FrameAction::Forward);
                if let Some(new_data) = replacement.lock().ok().and_then(|mut g| g.take()) {
                    frame.replace_data(&new_data);
                }
                rw::FrameAction::from(action)
            })
            .unwrap_or(rw::FrameAction::Forward)
        });
        Self { inner }
    }
}

// ── Transceiver ───────────────────────────────────────────────────────────────

/// An RTP transceiver (one m-section in the SDP).
#[pyclass]
pub struct Transceiver {
    // Arc, not ManuallyDrop, so set_direction/set_codec_preferences can clone
    // a handle into a spawn_blocking future (which must be 'static) while
    // this Python object keeps its own handle. set_track stays on plain
    // allow_threads: it also needs Track's/EncodedVideoTrack's own inner
    // Arc-wrapped the same way to be awaitable
    // safely, which is out of scope here.
    inner: Option<Arc<rw::Transceiver>>,
}

impl Drop for Transceiver {
    fn drop(&mut self) {
        // Holds native sender and receiver references; releasing them dispatches
        // to the signaling thread, which may be inside Python. Taking the Arc out
        // and dropping it with the GIL released is correct whether or not this is
        // the last handle: on a refcount-only decrement it is just cheap, and on
        // the real native release it is what avoids deadlocking a callback that
        // re-enters Python.
        let inner = self.inner.take();
        Python::with_gil(|py| py.allow_threads(|| drop(inner)));
    }
}

impl Transceiver {
    /// Borrows the native transceiver. `inner` is only ever `None` after this
    /// object's own `Drop` has run, so every live call through Python sees `Some`.
    fn tc(&self) -> PyResult<&Arc<rw::Transceiver>> {
        self.inner
            .as_ref()
            .ok_or_else(|| PyRuntimeError::new_err("Transceiver used after being dropped"))
    }
}

#[pymethods]
impl Transceiver {
    /// The `mid`, set after `set_local_description`.
    fn mid(&self, py: Python) -> PyResult<Option<String>> {
        let native = Arc::clone(self.tc()?);
        Ok(py.allow_threads(|| native.mid()))
    }

    /// Media kind (Audio or Video).
    fn kind(&self, py: Python) -> PyResult<MediaKind> {
        let native = Arc::clone(self.tc()?);
        Ok(MediaKind::from(py.allow_threads(|| native.kind())))
    }

    /// Attach a local track to the sender slot. Accepts either a `Track` or an
    /// `EncodedVideoTrack`. Natively awaitable.
    fn set_track<'py>(
        &self,
        py: Python<'py>,
        track: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let inner = Arc::clone(self.tc()?);
        if let Ok(t) = track.downcast::<Track>() {
            let b = t.borrow();
            if b.kind()? == MediaKind::Audio {
                let native = Arc::clone(b.audio()?);
                return pyo3_async_runtimes::tokio::future_into_py(py, async move {
                    tokio::task::spawn_blocking(move || inner.set_track(&native))
                        .await
                        .map_err(join_err)?
                        .map_err(err)
                });
            }
            let native = Arc::clone(b.video()?);
            return pyo3_async_runtimes::tokio::future_into_py(py, async move {
                tokio::task::spawn_blocking(move || inner.set_track(&native))
                    .await
                    .map_err(join_err)?
                    .map_err(err)
            });
        }
        if let Ok(enc) = track.downcast::<EncodedVideoTrack>() {
            let native = Arc::clone(enc.borrow().native()?);
            return pyo3_async_runtimes::tokio::future_into_py(py, async move {
                tokio::task::spawn_blocking(move || inner.set_track(native.track()))
                    .await
                    .map_err(join_err)?
                    .map_err(err)
            });
        }
        Err(PyTypeError::new_err(
            "track must be a Track or EncodedVideoTrack",
        ))
    }

    /// Set the transceiver direction (SendOnly, RecvOnly, SendRecv, Inactive).
    /// Must be called before `create_answer()`/`create_offer()` for the change
    /// to appear in the SDP. Natively awaitable.
    fn set_direction<'py>(
        &self,
        py: Python<'py>,
        direction: TransceiverDirection,
    ) -> PyResult<Bound<'py, PyAny>> {
        let inner = Arc::clone(self.tc()?);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            tokio::task::spawn_blocking(move || {
                inner.set_direction(rw::TransceiverDirection::from(direction))
            })
            .await
            .map_err(join_err)?
            .map_err(err)
        })
    }

    /// Hold this transceiver's received media in the jitter buffer for at least
    /// `delay_s` seconds (`RTCRtpReceiver.jitterBufferTarget`); `None` restores
    /// the default. A floor — it can only add latency; to cut playout latency
    /// use `PeerConnectionFactoryBuilder.with_receive_playout_delay`. Remembered
    /// when set before the stream exists, so it applies from the first frame.
    /// Raises `ValueError` for a negative, NaN, or above-10 s delay. Natively
    /// awaitable.
    #[pyo3(signature = (delay_s))]
    fn set_jitter_buffer_minimum_delay<'py>(
        &self,
        py: Python<'py>,
        delay_s: Option<f64>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let delay = delay_s
            .map(|s| {
                std::time::Duration::try_from_secs_f64(s).map_err(|_| {
                    PyValueError::new_err(format!(
                        "delay_s must be a finite, non-negative number of seconds, got {s}"
                    ))
                })
            })
            .transpose()?;
        let inner = Arc::clone(self.tc()?);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            tokio::task::spawn_blocking(move || inner.set_jitter_buffer_minimum_delay(delay))
                .await
                .map_err(join_err)?
                .map_err(|e| PyValueError::new_err(e.to_string()))
        })
    }

    /// Reorder this video transceiver's codec preferences: `codecs`, most
    /// preferred first, sort ahead of every other codec the endpoint
    /// supports; nothing is dropped. Must be called before
    /// `create_answer()`/`create_offer()` for the change to appear in the
    /// SDP. Raises if this transceiver carries audio, not video.
    ///
    /// Once negotiation completes, `PeerConnection.set_local_description`/
    /// `set_remote_description` also make this transceiver's own sender
    /// actually *encode* with whichever preferred codec was negotiated —
    /// SDP negotiation and a sender's codec selection are separate
    /// mechanisms in libwebrtc, and only the first is driven by preference
    /// order, so this is handled automatically rather than requiring a
    /// second call. Natively awaitable.
    fn set_codec_preferences<'py>(
        &self,
        py: Python<'py>,
        codecs: Vec<VideoCodec>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let native: Vec<rw::VideoCodec> = codecs.into_iter().map(rw::VideoCodec::from).collect();
        let inner = Arc::clone(self.tc()?);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            tokio::task::spawn_blocking(move || inner.set_codec_preferences(&native))
                .await
                .map_err(join_err)?
                .map_err(err)
        })
    }

    /// Set this transceiver's **per-sender** bitrate bounds — the ceiling that
    /// actually caps the video encoder.
    ///
    /// This is a different knob from `PeerConnection.set_bitrate`, and the two
    /// are conjunctive: the lower one wins. `set_bitrate` bounds the aggregate
    /// congestion-control estimate for the whole connection; this bounds one
    /// stream's share of it.
    ///
    /// Without this call the stream's ceiling is libwebrtc's resolution-keyed
    /// default — 2500 kbps for anything above 960x540, so 720p, 1080p and 4K
    /// all cap at 2.5 Mbps however high the congestion-control ceiling goes.
    /// Setting `max_bps` here is the only way to lift it.
    ///
    /// Pass `None` to leave a bound at its libwebrtc default. A negative value
    /// raises rather than clearing the bound, since `None` is how a bound is
    /// left unset and a negative is far likelier to be a mistake. Units are
    /// bits-per-second, and the bounds apply to the first encoding. Natively
    /// awaitable.
    #[pyo3(signature = (min_bps=None, max_bps=None))]
    fn set_send_bitrate<'py>(
        &self,
        py: Python<'py>,
        min_bps: Option<i32>,
        max_bps: Option<i32>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let inner = Arc::clone(self.tc()?);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            tokio::task::spawn_blocking(move || inner.set_send_bitrate(min_bps, max_bps))
                .await
                .map_err(join_err)?
                .map_err(err)
        })
    }

    /// Attach a `FrameTransform` to the sender path of this transceiver.
    /// The transform runs after the encoder, before RTP packetization.
    fn set_sender_transform(&self, py: Python, transform: &FrameTransform) -> PyResult<()> {
        let native = Arc::clone(self.tc()?);
        py.allow_threads(|| native.set_sender_transform(&transform.inner))
            .map_err(err)
    }

    /// Attach a `FrameTransform` to the receiver path of this transceiver.
    /// The transform runs after RTP depacketization, before the decoder.
    fn set_receiver_transform(&self, py: Python, transform: &FrameTransform) -> PyResult<()> {
        let native = Arc::clone(self.tc()?);
        py.allow_threads(|| native.set_receiver_transform(&transform.inner))
            .map_err(err)
    }
}

// ── DataChannel ───────────────────────────────────────────────────────────────

/// An SCTP data channel for binary or text messaging.
#[pyclass]
pub struct DataChannel {
    // Arc so `drain()` can hand a handle to a spawn_blocking future.
    inner: ManuallyDrop<Arc<rw::DataChannel>>,
    // The totals of the message callback set last; a new one starts at zero.
    handoff: Mutex<Arc<HandoffTotals>>,
    // Held across installing a message callback and publishing its totals, so
    // concurrent registrations leave the totals of the callback installed last.
    registering: Mutex<()>,
}

impl Drop for DataChannel {
    fn drop(&mut self) {
        // DataChannel callbacks (on_close, on_state_change) call Python::with_gil.
        // Release the GIL before dropping so those callbacks can fire without deadlocking.
        let inner = unsafe { ManuallyDrop::take(&mut self.inner) };
        Python::with_gil(|py| py.allow_threads(|| drop(inner)));
    }
}

#[pymethods]
impl DataChannel {
    fn label(&self, py: Python) -> String {
        py.allow_threads(|| self.inner.label())
    }
    fn state(&self, py: Python) -> DataChannelState {
        DataChannelState::from(py.allow_threads(|| self.inner.state()))
    }
    fn buffered_amount(&self, py: Python) -> u64 {
        py.allow_threads(|| self.inner.buffered_amount())
    }

    /// Send bytes. `binary=True` for binary SCTP messages, `False` for text.
    ///
    /// On a chunked channel (`is_chunked()`) the message may be larger than
    /// libwebrtc's 16 MiB send buffer: it is queued and leaves as frames. A
    /// full queue raises `DataChannelQueueFull` and an oversized message
    /// `DataChannelMessageTooLarge`; nothing is sent either way.
    #[pyo3(signature = (data, binary = true))]
    fn send(&self, py: Python, data: &[u8], binary: bool) -> PyResult<()> {
        py.allow_threads(|| self.inner.send(data, binary))
            .map_err(err)
    }

    /// Whether this channel carries chunked messages: its connection
    /// negotiated chunking and it is ordered and fully reliable. Decided once
    /// the channel is open; `False` before.
    fn is_chunked(&self, py: Python) -> bool {
        py.allow_threads(|| self.inner.is_chunked())
    }

    /// Where this channel's messages have spent their time since it opened, as
    /// running totals; `None` on a channel that is not chunked.
    fn chunking_stats(&self, py: Python) -> Option<ChunkingStats> {
        py.allow_threads(|| self.inner.chunking_stats())
            .map(ChunkingStats::from)
    }

    /// Whether the channel delivers messages in order.
    fn ordered(&self, py: Python) -> bool {
        py.allow_threads(|| self.inner.ordered())
    }

    /// Whether the channel retransmits until delivery.
    fn reliable(&self, py: Python) -> bool {
        py.allow_threads(|| self.inner.reliable())
    }

    /// Threshold for `on_buffered_amount_low`. On a chunked channel it applies
    /// to `buffered_amount()`, queue included.
    fn set_buffered_amount_low_threshold(&self, py: Python, threshold: u64) {
        py.allow_threads(|| self.inner.set_buffered_amount_low_threshold(threshold))
    }

    /// Register `callback()` for when `buffered_amount()` drops to the
    /// threshold set with `set_buffered_amount_low_threshold`.
    fn on_buffered_amount_low(&self, py: Python, callback: PyObject) {
        py.allow_threads(|| {
            self.inner.on_buffered_amount_low(move || {
                with_python(|py| {
                    let _ = callback.call0(py);
                });
            });
        });
    }

    /// Awaitable: resolves to `True` once everything queued has been handed to
    /// SCTP and libwebrtc's own buffer is empty, or `False` after `timeout`
    /// seconds or when the channel stops being open. `float("inf")` waits
    /// without limit; NaN raises `ValueError`.
    #[pyo3(signature = (timeout = 30.0))]
    fn drain<'py>(&self, py: Python<'py>, timeout: f64) -> PyResult<Bound<'py, PyAny>> {
        let inner = Arc::clone(&self.inner);
        let timeout = timeout_secs("timeout", timeout)?;
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            tokio::task::spawn_blocking(move || inner.drain(timeout))
                .await
                .map_err(join_err)
        })
    }

    /// Close the channel. A chunked channel first drains what it has queued,
    /// for up to `drain_timeout` seconds (`float("inf")`: without limit; NaN
    /// raises `ValueError`).
    #[pyo3(signature = (drain_timeout = 5.0))]
    fn close(&self, py: Python, drain_timeout: f64) -> PyResult<()> {
        let timeout = timeout_secs("drain_timeout", drain_timeout)?;
        py.allow_threads(|| self.inner.close(timeout));
        Ok(())
    }

    /// Register `callback(data: bytes, binary: bool)` for incoming messages.
    fn on_message(&self, py: Python, callback: PyObject) {
        let handoff = Arc::new(HandoffTotals::default());
        let totals = Arc::clone(&handoff);
        // Registering re-registers the native observer, which dispatches to the
        // thread that delivers messages into Python. The GIL has to be free,
        // also while waiting for `registering`: its holder may be in that
        // dispatch.
        py.allow_threads(|| {
            let _registering = self.registering.lock().unwrap();
            self.inner.on_message(move |data, binary| {
                let handed_at = std::time::Instant::now();
                with_python(|py| {
                    let bytes = PyBytes::new_bound(py, data);
                    totals.add(std::time::Duration::ZERO, handed_at);
                    let _ = callback.call1(py, (bytes, binary));
                });
            });
            *self.handoff.lock().unwrap() = handoff;
        });
    }

    /// How long this channel took to hand whole messages to the `on_message`
    /// callback, added up since the callback was set.
    fn handoff_stats(&self) -> MessageHandoffStats {
        let sums = self.handoff.lock().unwrap().sums();
        MessageHandoffStats {
            handoff_s: sums.handoff_ns as f64 / 1e9,
            messages: sums.count,
        }
    }

    /// Register `callback(state: DataChannelState)` for state transitions.
    fn on_state_change(&self, py: Python, callback: PyObject) {
        py.allow_threads(|| {
            self.inner.on_state_change(move |s| {
                with_python(|py| {
                    let _ = callback.call1(py, (DataChannelState::from(s),));
                });
            });
        });
    }

    /// Fire `callback()` when the channel opens. Independent of
    /// `on_state_change` and `on_close`: setting one keeps the others.
    fn on_open(&self, py: Python, callback: PyObject) {
        py.allow_threads(|| {
            self.inner.on_open(move || {
                with_python(|py| {
                    let _ = callback.call0(py);
                });
            });
        });
    }

    /// Fire `callback()` when the channel closes. Independent of
    /// `on_state_change` and `on_open`.
    fn on_close(&self, py: Python, callback: PyObject) {
        py.allow_threads(|| {
            self.inner.on_close(move || {
                with_python(|py| {
                    let _ = callback.call0(py);
                });
            });
        });
    }
}

// ── Observer ──────────────────────────────────────────────────────────────────

/// Callback holder for peer-connection events.
///
/// Set attributes to Python callables before passing to
/// `PeerConnectionFactory.create_peer_connection()`.
///
/// All callbacks fire on WebRTC internal threads — keep them fast or hand off
/// heavy work to a thread pool / asyncio executor.
///
/// Example::
///
///     obs = PeerConnectionObserver()
///     obs.on_ice_candidate = lambda c: relay_to_peer(c)
///     obs.on_connection_state_change = lambda s: print("state:", s)
#[pyclass]
#[derive(Default)]
pub struct PeerConnectionObserver {
    on_connection_state_change: Option<PyObject>,
    on_ice_gathering_change: Option<PyObject>,
    on_ice_candidate: Option<PyObject>,
    on_track: Option<PyObject>,
    on_data_channel: Option<PyObject>,
}

#[pymethods]
impl PeerConnectionObserver {
    #[new]
    fn new() -> Self {
        Self::default()
    }

    #[setter]
    fn set_on_connection_state_change(&mut self, cb: PyObject) {
        self.on_connection_state_change = Some(cb);
    }
    #[getter]
    fn get_on_connection_state_change(&self) -> Option<&PyObject> {
        self.on_connection_state_change.as_ref()
    }

    #[setter]
    fn set_on_ice_gathering_change(&mut self, cb: PyObject) {
        self.on_ice_gathering_change = Some(cb);
    }
    #[getter]
    fn get_on_ice_gathering_change(&self) -> Option<&PyObject> {
        self.on_ice_gathering_change.as_ref()
    }

    #[setter]
    fn set_on_ice_candidate(&mut self, cb: PyObject) {
        self.on_ice_candidate = Some(cb);
    }
    #[getter]
    fn get_on_ice_candidate(&self) -> Option<&PyObject> {
        self.on_ice_candidate.as_ref()
    }

    #[setter]
    fn set_on_track(&mut self, cb: PyObject) {
        self.on_track = Some(cb);
    }
    #[getter]
    fn get_on_track(&self) -> Option<&PyObject> {
        self.on_track.as_ref()
    }

    #[setter]
    fn set_on_data_channel(&mut self, cb: PyObject) {
        self.on_data_channel = Some(cb);
    }
    #[getter]
    fn get_on_data_channel(&self) -> Option<&PyObject> {
        self.on_data_channel.as_ref()
    }
}

impl PeerConnectionObserver {
    fn build_rust_observer(&self, py: Python) -> rw::PeerConnectionObserver {
        let mut obs = rw::PeerConnectionObserver::new();

        if let Some(cb) = &self.on_connection_state_change {
            let cb = cb.clone_ref(py);
            obs = obs.on_connection_state_change(move |s| {
                with_python(|py| {
                    let _ = cb.call1(py, (PeerConnectionState::from(s),));
                });
            });
        }
        if let Some(cb) = &self.on_ice_gathering_change {
            let cb = cb.clone_ref(py);
            obs = obs.on_ice_gathering_change(move |s| {
                with_python(|py| {
                    let _ = cb.call1(py, (IceGatheringState::from(s),));
                });
            });
        }
        if let Some(cb) = &self.on_ice_candidate {
            let cb = cb.clone_ref(py);
            obs = obs.on_ice_candidate(move |cand| {
                with_python(|py| match Py::new(py, IceCandidate::from(cand)) {
                    Ok(py_cand) => {
                        let _ = cb.call1(py, (py_cand,));
                    }
                    Err(e) => e.restore(py),
                });
            });
        }
        if let Some(cb) = &self.on_track {
            let cb = cb.clone_ref(py);
            obs = obs.on_track(move |track| {
                with_python(|py| {
                    let kind = match &track {
                        rw::RemoteTrack::Video(_) => MediaKind::Video,
                        rw::RemoteTrack::Audio(_) => MediaKind::Audio,
                    };
                    match Py::new(py, Track::from_remote(track)) {
                        Ok(py_track) => {
                            let _ = cb.call1(py, (kind, py_track));
                        }
                        Err(e) => e.restore(py),
                    }
                });
            });
        }
        if let Some(cb) = &self.on_data_channel {
            let cb = cb.clone_ref(py);
            obs = obs.on_data_channel(move |dc| {
                with_python(|py| {
                    match Py::new(
                        py,
                        DataChannel {
                            inner: ManuallyDrop::new(Arc::new(dc)),
                            handoff: Mutex::default(),
                            registering: Mutex::default(),
                        },
                    ) {
                        Ok(py_dc) => {
                            let _ = cb.call1(py, (py_dc,));
                        }
                        Err(e) => e.restore(py),
                    }
                });
            });
        }
        obs
    }
}

// ── PeerConnection ────────────────────────────────────────────────────────────

/// An RTCPeerConnection.
///
/// Signaling methods (`create_offer`, `create_answer`, `set_local_description`,
/// `set_remote_description`, `add_ice_candidate`, `get_stats`, `set_bitrate`,
/// `transceivers`) are natively awaitable — `await` them directly from an
/// async context, no executor wrapping needed. Every other method is a fast
/// synchronous call.
#[pyclass]
pub struct PeerConnection {
    inner: Option<Arc<rw::PeerConnection>>,
}

impl Drop for PeerConnection {
    fn drop(&mut self) {
        // pc->Close() dispatches synchronously to the signaling thread, which fires
        // on_connection_state_change(Closed) and tries Python::with_gil. If the GIL
        // is held by the Python GC thread that invoked this drop, both threads deadlock.
        // Release the GIL first so those callbacks can complete. Harmless when an
        // in-flight signaling call still holds another Arc clone — this then just
        // decrements the refcount; the real close happens when that clone drops
        // later, off the GIL entirely, on a tokio blocking-pool thread.
        let inner = self.inner.take();
        Python::with_gil(|py| py.allow_threads(|| drop(inner)));
    }
}

impl PeerConnection {
    /// Borrows the native connection. `inner` is only ever `None` after this
    /// object's own `Drop` has run — which means it no longer exists to call
    /// a method on, so every live call through Python sees `Some`.
    fn pc(&self) -> &Arc<rw::PeerConnection> {
        self.inner
            .as_ref()
            .expect("PeerConnection used after being dropped")
    }
}

#[pymethods]
impl PeerConnection {
    fn create_offer<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let inner = Arc::clone(self.pc());
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            tokio::task::spawn_blocking(move || inner.create_offer())
                .await
                .map_err(join_err)?
                .map(SessionDescription::from)
                .map_err(err)
        })
    }
    fn create_answer<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let inner = Arc::clone(self.pc());
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            tokio::task::spawn_blocking(move || inner.create_answer())
                .await
                .map_err(join_err)?
                .map(SessionDescription::from)
                .map_err(err)
        })
    }
    fn set_local_description<'py>(
        &self,
        py: Python<'py>,
        sdp: &SessionDescription,
    ) -> PyResult<Bound<'py, PyAny>> {
        let inner = Arc::clone(self.pc());
        let rust = to_rust_sdp(sdp)?;
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            tokio::task::spawn_blocking(move || inner.set_local_description(&rust))
                .await
                .map_err(join_err)?
                .map_err(err)
        })
    }
    /// Apply the remote description, and arm this connection's
    /// `FrameMetadataGate` from it.
    ///
    /// The gate opens when `sdp` declares `FRAME_METADATA_ATTRIBUTE` and closes
    /// when it does not, on every call — so a renegotiation in which the peer
    /// drops support closes it again.
    fn set_remote_description<'py>(
        &self,
        py: Python<'py>,
        sdp: &SessionDescription,
    ) -> PyResult<Bound<'py, PyAny>> {
        let inner = Arc::clone(self.pc());
        let rust = to_rust_sdp(sdp)?;
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            tokio::task::spawn_blocking(move || inner.set_remote_description(&rust))
                .await
                .map_err(join_err)?
                .map_err(err)
        })
    }

    /// A handle to this connection's frame-metadata gate.
    ///
    /// Cheap and shareable. It stays closed until `set_remote_description` sees
    /// a remote description that declares support. Reading it is diagnostic —
    /// the library consults it internally when answering and when appending
    /// trailers, so callers do not need to check it before pushing `user_data`.
    fn frame_metadata_gate(&self) -> FrameMetadataGate {
        FrameMetadataGate {
            inner: self.pc().frame_metadata_gate(),
        }
    }
    /// Add a remote ICE candidate received out of band (trickle ICE).
    ///
    /// An empty `candidate.candidate` string is the end-of-candidates marker
    /// (RFC 8838) and succeeds as a no-op rather than failing the
    /// candidate-string parse.
    fn add_ice_candidate<'py>(
        &self,
        py: Python<'py>,
        candidate: &IceCandidate,
    ) -> PyResult<Bound<'py, PyAny>> {
        let inner = Arc::clone(self.pc());
        let rust = rw::IceCandidate::from(candidate);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            tokio::task::spawn_blocking(move || inner.add_ice_candidate(&rust))
                .await
                .map_err(join_err)?
                .map_err(err)
        })
    }
    fn add_track(&self, py: Python, track: &Track) -> PyResult<()> {
        if track.kind()? == MediaKind::Audio {
            let native = Arc::clone(track.audio()?);
            return py
                .allow_threads(|| self.pc().add_track(&native))
                .map_err(err);
        }
        let native = Arc::clone(track.video()?);
        py.allow_threads(|| self.pc().add_track(&native))
            .map_err(err)
    }
    fn add_transceiver(
        &self,
        py: Python,
        kind: MediaKind,
        direction: TransceiverDirection,
    ) -> PyResult<Transceiver> {
        let rust_kind = match kind {
            MediaKind::Audio => rw::MediaKind::Audio,
            MediaKind::Video => rw::MediaKind::Video,
            MediaKind::Unknown => return Err(PyRuntimeError::new_err("need Audio or Video")),
        };
        py.allow_threads(|| {
            self.pc()
                .add_transceiver(rust_kind, rw::TransceiverDirection::from(direction))
        })
        .map(|t| Transceiver {
            inner: Some(Arc::new(t)),
        })
        .map_err(err)
    }
    fn create_data_channel(&self, py: Python, label: &str) -> PyResult<DataChannel> {
        py.allow_threads(|| self.pc().create_data_channel(label))
            .map(|inner| DataChannel {
                inner: ManuallyDrop::new(Arc::new(inner)),
                handoff: Mutex::default(),
                registering: Mutex::default(),
            })
            .map_err(err)
    }

    /// All transceivers on this peer connection, in offer m-section order after
    /// `set_remote_description`. Use this (together with `Transceiver.set_track`)
    /// to attach local tracks to the transceivers auto-created from the remote
    /// offer's recvonly m-sections. Natively awaitable.
    fn transceivers<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let inner = Arc::clone(self.pc());
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let ts = tokio::task::spawn_blocking(move || inner.transceivers())
                .await
                .map_err(join_err)?;
            Ok(ts
                .into_iter()
                .map(|t| Transceiver {
                    inner: Some(Arc::new(t)),
                })
                .collect::<Vec<_>>())
        })
    }

    /// Collect a stats snapshot from the WebRTC engine. Natively awaitable.
    /// Returns a `StatsReport` with inbound/outbound RTP streams and ICE
    /// candidate-pair metrics.
    fn get_stats<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let inner = Arc::clone(self.pc());
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            tokio::task::spawn_blocking(move || inner.get_stats())
                .await
                .map_err(join_err)?
                .map(StatsReport::from)
                .map_err(err)
        })
    }

    /// Adjust the bandwidth estimate limits and starting point. Natively awaitable.
    ///
    /// Pass `None` to leave a value at its libwebrtc default. A value of 0 is
    /// treated as `None` (unset). Units are bits-per-second.
    #[pyo3(signature = (min_bps=None, start_bps=None, max_bps=None))]
    fn set_bitrate<'py>(
        &self,
        py: Python<'py>,
        min_bps: Option<i32>,
        start_bps: Option<i32>,
        max_bps: Option<i32>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let inner = Arc::clone(self.pc());
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            tokio::task::spawn_blocking(move || inner.set_bitrate(min_bps, start_bps, max_bps))
                .await
                .map_err(join_err)?
                .map_err(err)
        })
    }
}

// ── per-track options + builder (5617) ───────────────────────────────────────

/// Where an audio track's samples come from (see
/// `PeerConnectionFactory.create_audio_track_with_options`).
#[pyclass(eq, eq_int)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AudioTrackSource {
    /// The factory's ADM — platform mic (real device) or the shared synthetic
    /// pipe fed by `PeerConnectionFactory.push_audio_frame`.
    Adm,
    /// An independent per-track push source, fed with `Track.push_pcm`. The
    /// way to send per-track audio — music next to the mic.
    LocalPush,
}

/// H.264 backend selectable per raw video track.
#[derive(Clone, Copy, PartialEq, Eq)]
#[pyclass(eq, eq_int)]
pub enum H264Backend {
    /// Apple's hardware VideoToolbox (macOS/iOS).
    VideoToolbox,
    /// Cisco's software OpenH264 — needs `with_openh264(lib_path)` on the
    /// builder; wheels built without the openh264 feature reject it.
    OpenH264,
}

/// A keyframe demand routed to `on_encoder_feedback` — answer with an IDR on
/// the next pushed frame or new receivers wait out the whole GOP.
#[pyclass(frozen)]
#[derive(Clone, Copy)]
pub struct KeyFrameRequest;

/// A congestion-controller allocation routed to `on_encoder_feedback`.
#[pyclass(frozen)]
#[derive(Clone, Copy)]
pub struct RateUpdate {
    /// Target bitrate in bits per second for this encoder.
    #[pyo3(get)]
    pub bitrate_bps: u32,
    /// Target framerate (frames per second).
    #[pyo3(get)]
    pub framerate_fps: f64,
}

/// The raw frame an inline encoder callback receives (mirrors Rust's
/// `RawVideoFrame`). Planes are copies — inline encoding off the GIL is a
/// Rust-shaped job; use Python for correctness-first prototypes.
#[pyclass(frozen)]
pub struct RawVideoFrameInfo {
    /// Which codec was negotiated — produce a matching bitstream.
    #[pyo3(get)]
    pub codec: VideoCodec,
    #[pyo3(get)]
    pub width: u32,
    #[pyo3(get)]
    pub height: u32,
    #[pyo3(get)]
    pub rtp_timestamp: u32,
    /// `True` when the media engine asks for a key frame (IDR).
    #[pyo3(get)]
    pub request_key_frame: bool,
    /// I420 planes, one byte string each.
    #[pyo3(get)]
    pub y: Py<PyBytes>,
    #[pyo3(get)]
    pub u: Py<PyBytes>,
    #[pyo3(get)]
    pub v: Py<PyBytes>,
}

#[pymethods]
impl RawVideoFrameInfo {
    fn __repr__(&self) -> String {
        format!(
            "RawVideoFrameInfo(codec={:?}, {}x{}, request_key_frame={})",
            self.codec, self.width, self.height, self.request_key_frame
        )
    }
}

/// Builds a [`PeerConnectionFactory`] knob by knob. Everything is optional:
/// `PeerConnectionFactoryBuilder().build()` is the plain headless factory.
/// Chain on the same object:
///
/// ```python
/// b = rw.PeerConnectionFactoryBuilder()
/// b.with_platform_adm()
/// b.with_metadata(False)
/// factory = b.build()
/// ```
#[pyclass]
pub struct PeerConnectionFactoryBuilder {
    pending: Option<rw::PeerConnectionFactoryBuilder>,
}

/// Playout-delay limits from Python seconds, refused here rather than at
/// `build()` so the `ValueError` points at the call that set them.
fn playout_delay(min_s: f64, max_s: f64) -> PyResult<rw::PlayoutDelay> {
    let secs = |name: &str, v: f64| {
        std::time::Duration::try_from_secs_f64(v).map_err(|_| {
            PyValueError::new_err(format!(
                "{name} must be a finite, non-negative number of seconds, got {v}"
            ))
        })
    };
    let (min, max) = (secs("min_s", min_s)?, secs("max_s", max_s)?);
    if min > max {
        return Err(PyValueError::new_err(format!(
            "min_s ({min_s}) must not be larger than max_s ({max_s})"
        )));
    }
    if max > rw::PlayoutDelay::MAX {
        return Err(PyValueError::new_err(format!(
            "max_s ({max_s}) is beyond the extension's {} s",
            rw::PlayoutDelay::MAX.as_secs_f64()
        )));
    }
    Ok(rw::PlayoutDelay::new(min, max))
}

#[pymethods]
impl PeerConnectionFactoryBuilder {
    #[new]
    fn new() -> Self {
        Self {
            pending: Some(rw::PeerConnectionFactory::builder()),
        }
    }

    /// Choose the audio device module: `platform=True` for the real
    /// mic/speaker, `False` for the synthetic push device (the default).
    fn with_adm(&mut self, platform: bool) -> PyResult<()> {
        let b = self
            .pending
            .take()
            .ok_or_else(|| PyRuntimeError::new_err("builder already consumed by build()"))?;
        self.pending = Some(b.with_adm(if platform {
            rw::AdmMode::Platform
        } else {
            rw::AdmMode::Synthetic
        }));
        Ok(())
    }

    /// Use the **platform** audio device (real mic/speaker) with the full DSP
    /// chain (AEC3 + NS + AGC + high-pass).
    fn with_platform_adm(&mut self) -> PyResult<()> {
        let b = self
            .pending
            .take()
            .ok_or_else(|| PyRuntimeError::new_err("builder already consumed by build()"))?;
        self.pending = Some(b.with_platform_adm());
        Ok(())
    }

    /// Use the **synthetic** (push) audio device — the default.
    fn with_synthetic_adm(&mut self) -> PyResult<()> {
        let b = self
            .pending
            .take()
            .ok_or_else(|| PyRuntimeError::new_err("builder already consumed by build()"))?;
        self.pending = Some(b.with_synthetic_adm());
        Ok(())
    }

    /// Configure the audio-processing chain (all stages default to off).
    #[pyo3(signature = (
        echo_canceller=false,
        noise_suppression=false,
        agc=false,
        high_pass_filter=false,
    ))]
    fn with_apm(
        &mut self,
        echo_canceller: bool,
        noise_suppression: bool,
        agc: bool,
        high_pass_filter: bool,
    ) -> PyResult<()> {
        let b = self
            .pending
            .take()
            .ok_or_else(|| PyRuntimeError::new_err("builder already consumed by build()"))?;
        self.pending = Some(b.with_apm(rw::ApmConfig {
            echo_canceller,
            noise_suppression,
            agc,
            high_pass_filter,
        }));
        Ok(())
    }

    /// Factory-wide frame-metadata kill switch (default enabled). `False`
    /// makes every connection behave as if frame metadata were off.
    fn with_metadata(&mut self, enabled: bool) -> PyResult<()> {
        let b = self
            .pending
            .take()
            .ok_or_else(|| PyRuntimeError::new_err("builder already consumed by build()"))?;
        self.pending = Some(b.with_metadata(enabled));
        Ok(())
    }

    /// Run the DTLS handshake inside the ICE binding requests — SPED
    /// (draft-hancke-webrtc-sped). Default disabled; the peer must support it
    /// too, and it falls back to the normal post-ICE handshake when it does
    /// not.
    fn with_dtls_in_stun(&mut self, enabled: bool) -> PyResult<()> {
        let b = self
            .pending
            .take()
            .ok_or_else(|| PyRuntimeError::new_err("builder already consumed by build()"))?;
        self.pending = Some(b.with_dtls_in_stun(enabled));
        Ok(())
    }

    /// Fast, large data-channel messages. Sets dcsctp's `max_burst` for every
    /// data channel of the factory, and offers chunking to every peer
    /// connection it creates; a channel is chunked only when the peer declares
    /// chunking too. Defaults: `max_burst=256`, `max_message_size=64 MiB`,
    /// `send_buffer_limit=128 MiB`, `chunk_size=64 KiB`. `build()` raises when
    /// the values cannot work together.
    #[pyo3(signature = (
        max_burst = 256,
        max_message_size = 64 * 1024 * 1024,
        send_buffer_limit = 128 * 1024 * 1024,
        chunk_size = 64 * 1024,
    ))]
    fn with_dc_chunking(
        &mut self,
        max_burst: u32,
        max_message_size: u64,
        send_buffer_limit: u64,
        chunk_size: usize,
    ) -> PyResult<()> {
        let b = self
            .pending
            .take()
            .ok_or_else(|| PyRuntimeError::new_err("builder already consumed by build()"))?;
        let mut settings = rw::DcChunking::default();
        settings.max_burst = max_burst;
        settings.max_message_size = max_message_size;
        settings.send_buffer_limit = send_buffer_limit;
        settings.chunk_size = chunk_size;
        self.pending = Some(b.with_dc_chunking(settings));
        Ok(())
    }

    /// Run the data channels' callbacks on libwebrtc's network thread instead
    /// of posting each event to the signaling thread first. Default disabled.
    /// Saves a thread hop per message; every callback then takes the GIL on
    /// the network thread, so keep them short. See the stub for the rules.
    fn with_dc_callbacks_on_network_thread(&mut self, enabled: bool) -> PyResult<()> {
        let b = self
            .pending
            .take()
            .ok_or_else(|| PyRuntimeError::new_err("builder already consumed by build()"))?;
        self.pending = Some(b.with_dc_callbacks_on_network_thread(enabled));
        Ok(())
    }

    /// dcsctp's congestion control and timers for every data channel of the
    /// factory. `low_latency=True` starts from the setting for commands on a
    /// long or lossy path; each keyword given overrides one value. Set it on
    /// both ends. `build()` raises on a value out of range.
    #[pyo3(signature = (
        low_latency = false,
        initial_cwnd_mtus = None,
        min_cwnd_mtus = None,
        rto_initial_ms = None,
        rto_min_ms = None,
        delayed_ack_max_ms = None,
        immediate_sack_under_cwnd_mtus = None,
    ))]
    #[allow(clippy::too_many_arguments)]
    fn with_sctp_tuning(
        &mut self,
        low_latency: bool,
        initial_cwnd_mtus: Option<u32>,
        min_cwnd_mtus: Option<u32>,
        rto_initial_ms: Option<u32>,
        rto_min_ms: Option<u32>,
        delayed_ack_max_ms: Option<u32>,
        immediate_sack_under_cwnd_mtus: Option<u32>,
    ) -> PyResult<()> {
        let b = self
            .pending
            .take()
            .ok_or_else(|| PyRuntimeError::new_err("builder already consumed by build()"))?;
        let mut t = if low_latency {
            rw::SctpTuning::low_latency()
        } else {
            rw::SctpTuning::default()
        };
        t.initial_cwnd_mtus = initial_cwnd_mtus.or(t.initial_cwnd_mtus);
        t.min_cwnd_mtus = min_cwnd_mtus.or(t.min_cwnd_mtus);
        t.rto_initial_ms = rto_initial_ms.or(t.rto_initial_ms);
        t.rto_min_ms = rto_min_ms.or(t.rto_min_ms);
        t.delayed_ack_max_ms = delayed_ack_max_ms.or(t.delayed_ack_max_ms);
        t.immediate_sack_under_cwnd_mtus =
            immediate_sack_under_cwnd_mtus.or(t.immediate_sack_under_cwnd_mtus);
        self.pending = Some(b.with_sctp_tuning(t));
        Ok(())
    }

    /// Stamp the playout-delay RTP header extension on every video frame the
    /// factory sends, asking each receiver to keep its playout delay between
    /// `min_s` and `max_s` seconds. The defaults (both 0) ask for immediate
    /// playout. Raises `ValueError` for a negative or NaN value, `min_s >
    /// max_s`, or `max_s` beyond 40.95 s.
    #[pyo3(signature = (min_s = 0.0, max_s = 0.0))]
    fn with_send_playout_delay(&mut self, min_s: f64, max_s: f64) -> PyResult<()> {
        let delay = playout_delay(min_s, max_s)?;
        let b = self
            .pending
            .take()
            .ok_or_else(|| PyRuntimeError::new_err("builder already consumed by build()"))?;
        self.pending = Some(b.with_send_playout_delay(delay));
        Ok(())
    }

    /// Play every video stream the factory receives with its playout delay
    /// held between `min_s` and `max_s` seconds, whatever the sender asks for.
    /// The defaults (both 0) decode each frame as soon as it is complete. Same
    /// validation as `with_send_playout_delay`.
    #[pyo3(signature = (min_s = 0.0, max_s = 0.0))]
    fn with_receive_playout_delay(&mut self, min_s: f64, max_s: f64) -> PyResult<()> {
        let delay = playout_delay(min_s, max_s)?;
        let b = self
            .pending
            .take()
            .ok_or_else(|| PyRuntimeError::new_err("builder already consumed by build()"))?;
        self.pending = Some(b.with_receive_playout_delay(delay));
        Ok(())
    }

    /// Decode video on the first visible NVIDIA GPU with NVDEC, ahead of the
    /// software decoders, for each of H.264, H.265, VP8, VP9 and AV1 it decodes
    /// (Linux; `CUDA_VISIBLE_DEVICES` picks the GPU). Never fails the factory:
    /// otherwise video decodes as it would without it.
    fn with_nvdec(&mut self) -> PyResult<()> {
        let b = self
            .pending
            .take()
            .ok_or_else(|| PyRuntimeError::new_err("builder already consumed by build()"))?;
        self.pending = Some(b.with_nvdec());
        Ok(())
    }

    /// Encode video on the first visible NVIDIA GPU with NVENC, ahead of the
    /// software encoders, for each of H.264, H.265 and AV1 it encodes (Linux;
    /// `CUDA_VISIBLE_DEVICES` picks the GPU; in a container,
    /// `NVIDIA_DRIVER_CAPABILITIES` must include `video`). Never fails the
    /// factory: otherwise video encodes as it would without it.
    fn with_nvenc(&mut self) -> PyResult<()> {
        let b = self
            .pending
            .take()
            .ok_or_else(|| PyRuntimeError::new_err("builder already consumed by build()"))?;
        self.pending = Some(b.with_nvenc());
        Ok(())
    }

    /// Register the OpenH264 backend from a downloaded library path (see the
    /// `openh264` module: attribution requirements apply). A failed load
    /// degrades to "no OpenH264 backend"; it never fails the factory.
    #[cfg(feature = "openh264")]
    fn with_openh264(&mut self, lib_path: &str) -> PyResult<()> {
        let b = self
            .pending
            .take()
            .ok_or_else(|| PyRuntimeError::new_err("builder already consumed by build()"))?;
        self.pending = Some(b.with_openh264(std::path::Path::new(lib_path)));
        Ok(())
    }

    /// Finalise the factory. The builder is consumed.
    fn build(&mut self) -> PyResult<PeerConnectionFactory> {
        let b = self
            .pending
            .take()
            .ok_or_else(|| PyRuntimeError::new_err("builder already consumed by build()"))?;
        claim_factory()?;
        b.build()
            .map(|inner| PeerConnectionFactory { inner })
            .map_err(|e| {
                FACTORY_LIVE.store(false, Ordering::SeqCst);
                err(e)
            })
    }
}

// ── PeerConnectionFactory ─────────────────────────────────────────────────────

/// Entry point — creates peer connections and media tracks.
///
/// Uses the **synthetic** (push-based) ADM by default (no audio hardware).
/// Pass `platform_adm=True` for real mic/speaker on desktop.
///
/// Only one `PeerConnectionFactory` may exist per process at a time.
/// Creating a second one while the first is alive raises `RuntimeError`.
#[pyclass]
pub struct PeerConnectionFactory {
    inner: rw::PeerConnectionFactory,
}

impl Drop for PeerConnectionFactory {
    fn drop(&mut self) {
        FACTORY_LIVE.store(false, Ordering::SeqCst);
    }
}

#[pymethods]
impl PeerConnectionFactory {
    #[new]
    #[pyo3(signature = (
        platform_adm=false,
        echo_canceller=false,
        noise_suppression=false,
        agc=false,
        high_pass_filter=false,
    ))]
    fn new(
        platform_adm: bool,
        echo_canceller: bool,
        noise_suppression: bool,
        agc: bool,
        high_pass_filter: bool,
    ) -> PyResult<Self> {
        claim_factory()?;
        let adm = if platform_adm {
            rw::AdmMode::Platform
        } else {
            rw::AdmMode::Synthetic
        };
        let apm = rw::ApmConfig {
            echo_canceller,
            noise_suppression,
            agc,
            high_pass_filter,
        };
        rw::PeerConnectionFactory::builder()
            .with_adm(adm)
            .with_apm(apm)
            .build()
            .map(|inner| Self { inner })
            .map_err(|e| {
                FACTORY_LIVE.store(false, Ordering::SeqCst);
                err(e)
            })
    }

    /// Create a `PeerConnection` with `config` and `observer`.
    fn create_peer_connection(
        &self,
        py: Python,
        config: &RtcConfiguration,
        observer: &PeerConnectionObserver,
    ) -> PyResult<PeerConnection> {
        let rust_config = rw::RtcConfiguration::from(config);
        let rust_obs = observer.build_rust_observer(py);
        // Creating a peer connection dispatches synchronously to the signaling
        // thread, which is also where another connection's observer callbacks
        // (an ICE candidate, say) re-enter Python. Holding the GIL across the
        // dispatch deadlocks the two: this thread waits for the signaling
        // thread, which waits for the GIL.
        py.allow_threads(|| self.inner.create_peer_connection(&rust_config, rust_obs))
            .map(|inner| PeerConnection {
                inner: Some(Arc::new(inner)),
            })
            .map_err(err)
    }

    /// Create a local video track (push frames via `Track.push_video_frame`).
    fn create_video_track(&self, py: Python, id: &str) -> PyResult<Track> {
        py.allow_threads(|| self.inner.create_video_track(id))
            .map(Track::from_video)
            .map_err(err)
    }

    /// Create a local audio track. Feed samples via `push_audio_frame`.
    fn create_audio_track(&self, py: Python, id: &str) -> PyResult<Track> {
        py.allow_threads(|| self.inner.create_audio_track(id))
            .map(Track::from_audio)
            .map_err(err)
    }

    /// Create a local audio track with a per-track audio source.
    /// Feed samples via `track.push_pcm(pcm_bytes, sample_rate, channels)`.
    /// Each call returns an independent track — different audio can be pushed
    /// to different peer connections.
    fn create_audio_track_with_local_source(&self, py: Python, id: &str) -> PyResult<Track> {
        py.allow_threads(|| {
            let mut options = rw::AudioTrackOptions::default();
            options.source = rw::AudioTrackSource::LocalPush;
            self.inner.create_audio_track_with_options(id, options)
        })
        .map(Track::from_audio)
        .map_err(err)
    }

    /// Create a local video track with per-track [`VideoTrackOptions`]-style
    /// kwargs — encoder plumbing, backend, metadata.
    ///
    /// Returns a `Track` for raw/inline tracks, or an `EncodedVideoTrack`
    /// when `pre_encoded=(width, height)` is given.
    ///
    /// - `pre_encoded`: `(width, height)` — an asynchronous pre-encoded track
    ///   (`EncodedVideoTrack`): push already-encoded bytes on it.
    /// - `inline_encoder`: a callable `(RawVideoFrameInfo) -> bytes |
    ///   (bytes, is_key_frame) | None` — libwebrtc calls it synchronously for
    ///   every raw frame; return bytes to inject, or None to drop. Raising
    ///   drops the frame.
    /// - `h264_backend`: force the H.264 engine of a raw track
    ///   (`H264Backend.VideoToolbox`, or `OpenH264` when the wheel ships it —
    ///   requires registering the library on the builder first).
    /// - `frame_metadata`: per-track trailer switch (default = factory
    ///   setting); `False` drops `user_data` silently on pushes.
    ///
    /// Raises when `pre_encoded`/`inline_encoder` combine or when
    /// `h264_backend` meets any custom encoder (the bytes come from your own
    /// pipeline — there is no backend to route to).
    #[pyo3(signature = (
        id,
        pre_encoded=None,
        inline_encoder=None,
        h264_backend=None,
        frame_metadata=None,
    ))]
    fn create_video_track_with_options(
        &self,
        py: Python,
        id: &str,
        pre_encoded: Option<(u32, u32)>,
        inline_encoder: Option<PyObject>,
        h264_backend: Option<H264Backend>,
        frame_metadata: Option<bool>,
    ) -> PyResult<Py<PyAny>> {
        if pre_encoded.is_some() && inline_encoder.is_some() {
            return Err(PyRuntimeError::new_err(
                "pre_encoded and inline_encoder are mutually exclusive",
            ));
        }
        let backend = match h264_backend {
            None => None,
            Some(H264Backend::VideoToolbox) => Some(rw::H264Backend::VideoToolbox),
            #[cfg(feature = "openh264")]
            Some(H264Backend::OpenH264) => Some(rw::H264Backend::OpenH264),
            #[cfg(not(feature = "openh264"))]
            Some(H264Backend::OpenH264) => {
                return Err(PyRuntimeError::new_err(
                    "this wheel was built without OpenH264 support",
                ));
            }
        };
        let mut options = rw::VideoTrackOptions::default();
        options.h264_backend = backend;
        options.frame_metadata = frame_metadata;

        if pre_encoded.is_some() && backend.is_some() {
            return Err(PyRuntimeError::new_err(
                "h264_backend with a custom encoder: the track's bytes come \
                 from your own pipeline — there is no backend to route to",
            ));
        }
        if let Some((w, h)) = pre_encoded {
            options.encoder = Some(rw::TrackVideoEncoder::PreEncoded(
                rw::PreEncodedOptions::new(w, h),
            ));
        } else if let Some(cb) = inline_encoder {
            if backend.is_some() {
                return Err(PyRuntimeError::new_err(
                    "h264_backend with a custom encoder: the track's bytes come \
                     from your own pipeline — there is no backend to route to",
                ));
            }
            options.encoder = Some(rw::TrackVideoEncoder::Inline(Box::new(move |raw| {
                with_python(|py| {
                    let info = RawVideoFrameInfo {
                        codec: match raw.codec {
                            rw::VideoCodec::Vp8 => VideoCodec::Vp8,
                            rw::VideoCodec::Vp9 => VideoCodec::Vp9,
                            rw::VideoCodec::Av1 => VideoCodec::Av1,
                            rw::VideoCodec::H264 => VideoCodec::H264,
                            rw::VideoCodec::H265 => VideoCodec::H265,
                        },
                        width: raw.width,
                        height: raw.height,
                        rtp_timestamp: raw.rtp_timestamp,
                        request_key_frame: raw.request_key_frame,
                        y: PyBytes::new_bound(py, raw.y).unbind(),
                        u: PyBytes::new_bound(py, raw.u).unbind(),
                        v: PyBytes::new_bound(py, raw.v).unbind(),
                    };
                    let info = match Py::new(py, info) {
                        Ok(v) => v,
                        Err(e) => {
                            e.restore(py);
                            return None;
                        }
                    };
                    let result = cb.call1(py, (info,)).ok()?;
                    if result.is_none(py) {
                        return None;
                    }
                    if let Ok(bytes) = result.downcast_bound::<PyBytes>(py) {
                        return Some(rw::EncodedVideoFrame {
                            data: bytes.as_bytes().to_vec(),
                            is_key_frame: raw.request_key_frame,
                            width: 0,
                            height: 0,
                            rtp_timestamp: raw.rtp_timestamp,
                        });
                    }
                    if let Ok(t) = result.downcast_bound::<PyTuple>(py) {
                        if t.len() == 2 {
                            if let Ok(bytes) = t.get_item(0).ok()?.downcast::<PyBytes>() {
                                let is_key = t.get_item(1).ok()?.is_truthy().unwrap_or(false);
                                return Some(rw::EncodedVideoFrame {
                                    data: bytes.as_bytes().to_vec(),
                                    is_key_frame: is_key,
                                    width: 0,
                                    height: 0,
                                    rtp_timestamp: raw.rtp_timestamp,
                                });
                            }
                        }
                    }
                    eprintln!(
                        "[reactor-webrtc] inline_encoder returned an unexpected shape \
                         (want bytes | (bytes, is_key_frame) | None) — frame dropped"
                    );
                    None
                })
                .flatten()
            })));
        }

        let local = py
            .allow_threads(|| self.inner.create_video_track_with_options(id, options))
            .map_err(err)?;
        match local {
            rw::LocalVideoTrack::Raw(t) => Ok(Py::new(py, Track::from_video(t))?.into_any()),
            rw::LocalVideoTrack::Encoded(t) => Ok(Py::new(
                py,
                EncodedVideoTrack {
                    inner: Some(Arc::new(t)),
                },
            )?
            .into_any()),
        }
    }

    /// Create a local audio track with per-track kwargs — a per-track source
    /// and per-source processing constraints. See docs for the mic+music
    /// pattern.
    ///
    /// - `source`: `AudioTrackSource.Adm` (default; factory ADM — platform
    ///   mic or shared synthetic pipe) or `AudioTrackSource.LocalPush`
    ///   (independent per-track pipe — feed with `Track.push_pcm`).
    /// - processing flags: `None` inherits the factory APM chain; `True`/`False`
    ///   forces the stage per track (send/capture side only).
    ///
    /// LocalPush always ignores the processing flags (no room to hear).
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (
        id,
        source=None,
        echo_cancellation=None,
        noise_suppression=None,
        auto_gain_control=None,
        high_pass_filter=None,
    ))]
    fn create_audio_track_with_options(
        &self,
        py: Python,
        id: &str,
        source: Option<AudioTrackSource>,
        echo_cancellation: Option<bool>,
        noise_suppression: Option<bool>,
        auto_gain_control: Option<bool>,
        high_pass_filter: Option<bool>,
    ) -> PyResult<Track> {
        let mut options = rw::AudioTrackOptions::default();
        options.source = match source.unwrap_or(AudioTrackSource::Adm) {
            AudioTrackSource::Adm => rw::AudioTrackSource::Adm,
            AudioTrackSource::LocalPush => rw::AudioTrackSource::LocalPush,
        };
        options.echo_cancellation = echo_cancellation;
        options.noise_suppression = noise_suppression;
        options.auto_gain_control = auto_gain_control;
        options.high_pass_filter = high_pass_filter;
        py.allow_threads(|| self.inner.create_audio_track_with_options(id, options))
            .map(Track::from_audio)
            .map_err(err)
    }

    /// Start composing a factory — equivalent to constructing a
    /// `PeerConnectionFactoryBuilder` directly.
    #[staticmethod]
    fn builder() -> PeerConnectionFactoryBuilder {
        PeerConnectionFactoryBuilder::new()
    }

    /// Push interleaved signed 16-bit little-endian PCM to the synthetic ADM.
    /// `pcm` must have even length (2 bytes per i16 sample).
    fn push_audio_frame(
        &self,
        py: Python,
        pcm: &[u8],
        sample_rate: u32,
        channels: u32,
    ) -> PyResult<()> {
        if !pcm.len().is_multiple_of(2) {
            return Err(PyRuntimeError::new_err("pcm byte length must be even"));
        }
        let samples: Vec<i16> = pcm
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        py.allow_threads(|| self.inner.push_audio_frame(&samples, sample_rate, channels));
        Ok(())
    }

    /// Create a factory + pre-encoded video track pair.
    ///
    /// Returns `(factory, encoded_track)`. Call
    /// `encoded_track.add_to_peer_connection(pc)` or
    /// `encoded_track.add_transceiver(pc, direction)` to wire it up.
    #[staticmethod]
    fn with_encoded_video_track(
        track_id: &str,
        width: u32,
        height: u32,
    ) -> PyResult<(Self, EncodedVideoTrack)> {
        claim_factory()?;
        let build = || -> PyResult<(Self, EncodedVideoTrack)> {
            let factory = rw::PeerConnectionFactory::builder().build().map_err(err)?;
            let mut options = rw::VideoTrackOptions::default();
            options.encoder = Some(rw::TrackVideoEncoder::PreEncoded(
                rw::PreEncodedOptions::new(width, height),
            ));
            let local = factory
                .create_video_track_with_options(track_id, options)
                .map_err(err)?;
            let rw::LocalVideoTrack::Encoded(t) = local else {
                return Err(err(rw::Error::Webrtc(
                    "pre-encoded track came back raw".into(),
                )));
            };
            Ok((
                Self { inner: factory },
                EncodedVideoTrack {
                    inner: Some(Arc::new(t)),
                },
            ))
        };
        build().inspect_err(|_| {
            FACTORY_LIVE.store(false, Ordering::SeqCst);
        })
    }

    fn set_adm_playout_enabled(&self, enabled: bool) {
        self.inner.set_adm_playout_enabled(enabled);
    }
}

// ── Module ────────────────────────────────────────────────────────────────────

/// Read the clock that capture times are taken from, in microseconds.
///
/// On Apple platforms the clock counts from the first time the process reads
/// it, starting at one hour. Elsewhere it is the engine's monotonic clock. On
/// every platform only the difference between two readings taken in one
/// process means anything, and a capture time should be a reading of this
/// clock. On Apple platforms a capture time that is not a recent reading of it
/// still travels in the trailer exactly, and its frame is timed on arrival.
/// See `docs/av-sync.md`.
///
/// The `capture_time_us` arguments of `Track.push_video_frame` and
/// `Track.push_pcm` take their capture times on this clock. Read it once per
/// unit of produced media and stamp every track with that one value: audio and
/// video are synchronised by sharing a capture time, not by reaching the
/// encoder at the same moment.
#[pyfunction]
fn time_micros() -> i64 {
    rw::time_micros()
}

#[pymodule]
fn reactor_webrtc(m: &Bound<'_, PyModule>) -> PyResult<()> {
    // Backs the awaitables PeerConnection's signaling methods return. Must be
    // multi_thread: nothing in this extension module ever calls block_on, so a
    // current_thread runtime would never be driven and spawned futures would
    // hang. One worker is enough — it only polls spawn_blocking join handles.
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.worker_threads(1);
    pyo3_async_runtimes::tokio::init(builder);
    m.py()
        .import_bound("atexit")?
        .call_method1("register", (wrap_pyfunction!(_stop_callbacks, m)?,))?;

    m.add_class::<IceServer>()?;
    m.add_class::<BundlePolicy>()?;
    m.add_class::<TcpCandidatePolicy>()?;
    m.add_class::<RtcConfiguration>()?;
    m.add_class::<IceCandidate>()?;
    m.add_class::<SessionDescription>()?;
    m.add_class::<PeerConnectionState>()?;
    m.add_class::<IceGatheringState>()?;
    m.add_class::<DataChannelState>()?;
    m.add_class::<MediaKind>()?;
    m.add_class::<TransceiverDirection>()?;
    m.add_class::<VideoCodec>()?;
    m.add_class::<IceCandidatePairState>()?;
    m.add_class::<StreamKind>()?;
    m.add_class::<IceCandidateType>()?;
    m.add_class::<RelayProtocol>()?;
    m.add_class::<InboundRtpStats>()?;
    m.add_class::<TimingFrameInfo>()?;
    m.add_class::<TimingFrameSenderTimestamps>()?;
    m.add_class::<TimingFrameReceiverTimestamps>()?;
    m.add_class::<OutboundRtpStats>()?;
    m.add_class::<IceCandidatePairStats>()?;
    m.add_class::<DataChannelStats>()?;
    m.add_class::<ChunkingStats>()?;
    m.add_class::<HandoffStats>()?;
    m.add_class::<MessageHandoffStats>()?;
    m.add_class::<SctpStats>()?;
    m.add_class::<StatsReport>()?;
    m.add_class::<FrameMetadata>()?;
    m.add_class::<FrameMetadataGate>()?;
    m.add_class::<FrameAction>()?;
    m.add_class::<EncodedFrame>()?;
    m.add_class::<FrameTransform>()?;
    m.add_class::<Track>()?;
    m.add_class::<EncodedVideoTrack>()?;
    m.add_class::<Transceiver>()?;
    m.add_class::<DataChannel>()?;
    m.add(
        "DataChannelQueueFull",
        m.py().get_type_bound::<DataChannelQueueFull>(),
    )?;
    m.add(
        "DataChannelMessageTooLarge",
        m.py().get_type_bound::<DataChannelMessageTooLarge>(),
    )?;
    m.add_class::<PeerConnectionObserver>()?;
    m.add_class::<PeerConnection>()?;
    m.add_class::<PeerConnectionFactory>()?;
    m.add_class::<PeerConnectionFactoryBuilder>()?;
    m.add_class::<AudioTrackSource>()?;
    m.add_class::<H264Backend>()?;
    m.add_class::<KeyFrameRequest>()?;
    m.add_class::<RateUpdate>()?;
    m.add_class::<RawVideoFrameInfo>()?;
    codec::register(m)?;

    m.add_function(wrap_pyfunction!(time_micros, m)?)?;

    // The SDP attribute peers declare frame-metadata support with, and the trailer
    // version this wheel speaks. Exposed so that a caller inspecting or building SDP
    // by hand does not have to hardcode either.
    m.add("FRAME_METADATA_ATTRIBUTE", rw::FRAME_METADATA_ATTRIBUTE)?;
    m.add("FRAME_METADATA_VERSION", rw::FRAME_METADATA_VERSION)?;
    Ok(())
}
