"""Type stubs for reactor_webrtc — WebRTC primitives for Python."""

from __future__ import annotations

from typing import Awaitable, Callable, Optional, Union, final

import numpy as np
from numpy.typing import NDArray

# ── Config ────────────────────────────────────────────────────────────────────

class IceServer:
    urls: list[str]
    username: str
    password: str
    def __init__(
        self,
        urls: list[str] = ...,
        username: str = ...,
        password: str = ...,
    ) -> None: ...

class BundlePolicy:
    """Controls how media tracks are bundled onto ICE transports.

    `Balanced` (default): one BUNDLE group per media type.
    `MaxBundle`: all tracks share a single transport — recommended for streaming.
    `MaxCompat`: one transport per track; maximum compatibility with legacy endpoints."""

    Balanced: BundlePolicy
    MaxBundle: BundlePolicy
    MaxCompat: BundlePolicy

class TcpCandidatePolicy:
    """Whether TCP ICE candidates are gathered.

    `Disabled` (default): UDP only.
    `Enabled`: also collect TCP candidates (useful when UDP is blocked)."""

    Disabled: TcpCandidatePolicy
    Enabled: TcpCandidatePolicy

class RtcConfiguration:
    ice_servers: list[IceServer]
    ice_transport_type: str  # "all" | "relay" | "no_host" | "none"
    continual_gathering_policy: str  # "once" | "continually"
    min_port: int  # 0 = use OS default
    max_port: int  # 0 = use OS default
    bundle_policy: BundlePolicy
    ice_connection_receiving_timeout_ms: int  # 0 = libwebrtc default (~30 000 ms)
    ice_check_interval_strong_connectivity_ms: int  # 0 = libwebrtc default
    tcp_candidate_policy: TcpCandidatePolicy
    frame_metadata: bool
    """Whether this connection takes part in per-frame metadata.

    `True` by default. When on, offers advertise the capability, answers
    mirror an offer that asked for it, and the metadata steps are wired into the
    video transceivers once the peer agrees.

    Set `False` to keep the capability out of the SDP entirely: offers do not
    advertise it, answers stay silent even when the offer declared it, the gate
    never opens, and `user_data` passed to a push is dropped. Nothing about the
    connection differs from one built before the capability existed.

    Reasons to: a peer whose encoded payloads must be byte-identical to what the
    encoder produced, a deployment that has not rolled the capability out to both
    ends yet, or ruling frame metadata out while bisecting something else."""
    sctp_snap: bool
    """Accelerate the SCTP handshake with SNAP (draft-hancke-tsvwg-snap).

    `False` by default. With it on, the offer carries this side's SCTP INIT
    parameters in the data m-section (`a=sctp-init:`), so the data channel skips
    SCTP's cookie exchange — two round trips off the time to the first message.
    Data channels only; media is untouched.

    Both ends must opt in: the answerer mirrors the attribute only when its own
    flag is on, and a peer that does not understand it ignores it and negotiates
    SCTP the usual way. The DTLS half of the same saving is
    `PeerConnectionFactoryBuilder.with_dtls_in_stun`."""
    dc_chunking: bool
    """Take part in data-channel chunking when the factory enables it with
    `PeerConnectionFactoryBuilder.with_dc_chunking`.

    `True` by default, and on its own it does nothing: the factory must enable
    chunking and the peer must declare it too. Set `False` to keep one
    connection of a chunking factory on plain data channels; the factory's
    `max_burst` still applies to it."""
    def __init__(
        self,
        ice_servers: list[IceServer] = ...,
        ice_transport_type: str = "all",
        continual_gathering_policy: str = "once",
        min_port: int = 0,
        max_port: int = 0,
        bundle_policy: BundlePolicy = ...,
        ice_connection_receiving_timeout_ms: int = 0,
        ice_check_interval_strong_connectivity_ms: int = 0,
        tcp_candidate_policy: TcpCandidatePolicy = ...,
        frame_metadata: bool = True,
        sctp_snap: bool = False,
        dc_chunking: bool = True,
    ) -> None: ...

# ── Signaling types ───────────────────────────────────────────────────────────

class IceCandidate:
    candidate: str
    sdp_mid: Optional[str]
    sdp_mline_index: Optional[int]
    def __init__(
        self,
        candidate: str,
        sdp_mid: Optional[str] = None,
        sdp_mline_index: Optional[int] = None,
    ) -> None: ...

class SessionDescription:
    kind: str  # "offer" | "answer" | "pranswer" | "rollback"
    sdp: str
    def __init__(self, kind: str, sdp: str) -> None: ...
    def ice_ufrags(self) -> list[str]: ...
    def with_ice_credentials(self, ufrag: str, pwd: str) -> SessionDescription: ...
    def declares_frame_metadata(self) -> bool:
        """Whether this description declares frame-metadata support.

        True when it carries a session-level `a=x-reactor-frame-metadata:<version>`
        at a version this build understands, so a peer speaking a different trailer
        format reads as unsupported rather than as a partial match.

        `set_remote_description` arms the connection's `FrameMetadataGate` from
        exactly this."""
        ...
    def with_frame_metadata(self) -> SessionDescription:
        """Return a copy declaring frame-metadata support, as a session-level
        attribute inserted before the first media section.

        `create_offer` already applies this to every offer and `create_answer`
        mirrors the offer, so callers using this library's signalling path never
        need it. Public for callers that assemble or rewrite SDP themselves.
        Idempotent."""
        ...

# ── Enums ─────────────────────────────────────────────────────────────────────

class PeerConnectionState:
    New: PeerConnectionState
    Connecting: PeerConnectionState
    Connected: PeerConnectionState
    Disconnected: PeerConnectionState
    Failed: PeerConnectionState
    Closed: PeerConnectionState

class IceGatheringState:
    New: IceGatheringState
    Gathering: IceGatheringState
    Complete: IceGatheringState

class DataChannelState:
    Connecting: DataChannelState
    Open: DataChannelState
    Closing: DataChannelState
    Closed: DataChannelState

class MediaKind:
    Audio: MediaKind
    Video: MediaKind
    Unknown: MediaKind

class TransceiverDirection:
    SendRecv: TransceiverDirection
    SendOnly: TransceiverDirection
    RecvOnly: TransceiverDirection
    Inactive: TransceiverDirection

class VideoCodec:
    Vp8: VideoCodec
    Vp9: VideoCodec
    Av1: VideoCodec
    H264: VideoCodec
    H265: VideoCodec

# ── Stats ─────────────────────────────────────────────────────────────────────

class IceCandidatePairState:
    Waiting: IceCandidatePairState
    InProgress: IceCandidatePairState
    Failed: IceCandidatePairState
    Succeeded: IceCandidatePairState
    Cancelled: IceCandidatePairState

class StreamKind:
    """Media kind of an RTP stream. `Unknown` when the engine reported none."""

    Unknown: StreamKind
    Audio: StreamKind
    Video: StreamKind

class IceCandidateType:
    """Type of an ICE candidate. `Relay` means the media goes through TURN."""

    Unknown: IceCandidateType
    Host: IceCandidateType
    Srflx: IceCandidateType
    Prflx: IceCandidateType
    Relay: IceCandidateType

class RelayProtocol:
    """Transport a relayed candidate uses to reach its TURN server.

    `NotRelayed` when the candidate is not relayed, which is distinct from a
    protocol: a host candidate has no relay to reach.
    """

    NotRelayed: RelayProtocol
    Udp: RelayProtocol
    Tcp: RelayProtocol
    Tls: RelayProtocol

class InboundRtpStats:
    ssrc: int
    kind: StreamKind
    #: The transceiver this stream belongs to; None before negotiation.
    mid: Optional[str]
    #: The codec's mime type, e.g. "video/VP9"; None until there is one.
    codec_mime_type: Optional[str]
    packets_received: int
    bytes_received: int
    jitter_s: float
    packets_lost: int
    #: Retransmissions this endpoint asked for. Climbs before loss reaches the
    #: picture, because a repair that arrives in time hides the loss behind it.
    nack_count: int
    #: Keyframe requests this endpoint sent, its decoder unable to continue.
    pli_count: int
    fir_count: int
    total_decode_time_s: float
    frames_per_second: float
    frames_decoded: int
    frames_dropped: int
    frame_width: int
    frame_height: int
    #: Cumulative seconds the emitted frames spent in the jitter buffer — for
    #: video, from first packet to leaving for the decoder.
    jitter_buffer_delay_s: float
    #: Cumulative target delay, seconds, over the same frames, with every floor
    #: in force (jitter buffer minimum, playout delay, A/V sync).
    jitter_buffer_target_delay_s: float
    #: Cumulative minimum delay, seconds, over the same frames. For video,
    #: libwebrtc's own computed minimum, not a floor the app set.
    jitter_buffer_minimum_delay_s: float
    #: Frames that have left the jitter buffer; the three delays' denominator.
    jitter_buffer_emitted_count: int
    #: Cumulative first-packet-to-decoded seconds, over frames_decoded.
    total_processing_delay_s: float
    #: The slowest timing frame of the last second, or None if none arrived in
    #: it. Video only.
    timing_frame: Optional[TimingFrameInfo]
    #: The decoder libwebrtc uses, e.g. "libvpx"; None before the first decoded frame.
    #: A name longer than 127 bytes is cut to them.
    decoder_implementation: Optional[str]
    #: Whether that decoder is the hardware one; None when not reported.
    power_efficient_decoder: Optional[bool]
    #: Audio samples played out since the stream started, per channel; 0 for
    #: video. The denominator for the concealment counters below.
    total_samples_received: int
    #: The part of total_samples_received the receiver made up because the real
    #: samples were lost or late, cumulative. Its change over the change in
    #: total_samples_received is the share of the audio played that was
    #: concealed; less the change in silent_concealed_samples, it is the share
    #: a listener could hear.
    concealed_samples: int
    #: The part of concealed_samples that was silence anyway, cumulative.
    silent_concealed_samples: int
    #: Runs of concealed samples, cumulative: a burst of loss is one event.
    concealment_events: int
    @property
    def average_jitter_buffer_delay_s(self) -> Optional[float]:
        """Average seconds a frame spent in the jitter buffer; None before the
        first one left it."""
        ...

class TimingFrameInfo:
    """One frame stamped at each stage of its trip, as the receiver reports it.

    Of the timing frames in the last second, it is the one that took longest.
    ``sender`` and ``receiver`` group the timestamps by the side that took
    them; only differences within one group are exact times. All of them are
    milliseconds on the clock ``time_micros()`` reads: libwebrtc moves the
    sender's onto it once it has estimated the offset between the two sides'
    clocks, and until then reports them as negative values that are still
    right relative to each other. A zero or negative value is passed on as
    libwebrtc reported it.
    Consecutive reads can report the same frame again; compare
    ``rtp_timestamp``.
    """

    rtp_timestamp: int
    #: The sender marked this frame for its size.
    is_outlier: bool
    #: The sender marked this frame because the periodic timer was due.
    is_timer_triggered: bool
    sender: TimingFrameSenderTimestamps
    receiver: TimingFrameReceiverTimestamps

class TimingFrameSenderTimestamps:
    """The timestamps the sender took for a TimingFrameInfo."""

    #: When the frame was pushed into the track; encode_start_ms minus this is
    #: how long it waited for the encoder.
    capture_ms: int
    encode_start_ms: int
    encode_finish_ms: int
    packetization_finish_ms: int
    pacer_exit_ms: int

class TimingFrameReceiverTimestamps:
    """The timestamps the receiver (this side) took for a TimingFrameInfo."""

    receive_start_ms: int
    receive_finish_ms: int
    decode_start_ms: int
    decode_finish_ms: int

class OutboundRtpStats:
    ssrc: int
    kind: StreamKind
    #: The transceiver this stream belongs to; None before negotiation.
    mid: Optional[str]
    #: The codec's mime type, e.g. "video/VP9"; None until there is one.
    codec_mime_type: Optional[str]
    packets_sent: int
    bytes_sent: int
    target_bitrate_bps: float
    #: From the receiver's RTCP report about us, so 0.0 until one arrives.
    round_trip_time_s: float
    total_round_trip_time_s: float
    fraction_lost: float
    packets_lost: int
    #: Jitter in seconds, as the receiver reports it about this stream; 0.0
    #: until it has sent a report.
    jitter_s: float
    retransmitted_packets_sent: int
    #: Retransmissions the receiver asked for, against
    #: retransmitted_packets_sent, which is what was sent in answer.
    nack_count: int
    #: Keyframe requests the receiver sent, its decoder unable to continue.
    pli_count: int
    fir_count: int
    frames_per_second: float
    frames_sent: int
    frame_width: int
    frame_height: int
    frames_encoded: int
    #: Cumulative encode seconds, over frames_encoded.
    total_encode_time_s: float
    #: Cumulative seconds packets waited in the pacer; per packet, not per frame.
    total_packet_send_delay_s: float
    #: The encoder libwebrtc uses, e.g. "libvpx"; None before the first encoded frame.
    #: A name longer than 127 bytes is cut to them.
    encoder_implementation: Optional[str]
    #: Whether that encoder is the hardware one; None when not reported.
    power_efficient_encoder: Optional[bool]

class IceCandidatePairStats:
    current_round_trip_time_s: float
    total_round_trip_time_s: float
    priority: int
    state: IceCandidatePairState
    #: Whether ICE selected this pair. Read this rather than inferring it.
    nominated: bool
    writable: bool
    available_outgoing_bitrate_bps: float
    available_incoming_bitrate_bps: float
    #: Everything the pair carried, RTCP and data channel included.
    bytes_sent: int
    bytes_received: int
    packets_sent: int
    packets_received: int
    local_candidate_type: IceCandidateType
    local_relay_protocol: RelayProtocol

class DataChannelStats:
    """One data channel's counters (`RTCDataChannelStats`).

    A message is what the application sent or received in one call, however
    many SCTP chunks carried it. On a chunked channel libwebrtc sees each frame
    as a message, so these count frames there.
    """

    #: The channel's label, which may be empty; None when absent or longer than 62 bytes.
    label: Optional[str]
    #: The SCTP stream id; None before it is assigned.
    id: Optional[int]
    state: DataChannelState
    messages_sent: int
    bytes_sent: int
    messages_received: int
    bytes_received: int

class HandoffStats:
    """How long a remote video track took to hand decoded frames to its
    `on_video_frame` callback, added up since the callback was set.

    Divide a time by `frames` for a frame's mean.
    """

    #: From libwebrtc handing over a decoded frame, before its conversion to BGRA or RGB24, until the native closure has it.
    convert_s: float
    #: From the native closure until the callback is called: the wait for the GIL and the copy into `bytes`.
    handoff_s: float
    #: The frames the callback received.
    frames: int

class MessageHandoffStats:
    """How long a data channel took to hand whole messages to its
    `on_message` callback, added up since the callback was set.

    Divide `handoff_s` by `messages` for a message's mean.
    """

    #: From the engine handing over a whole message (after its reassembly, on a chunked channel) until the callback is called.
    handoff_s: float
    #: The messages the callback received.
    messages: int

class ChunkingStats:
    """Running totals of a chunked channel's messages, since it opened.

    Every time is in seconds and summed over the messages that finished the
    step, so the average over an interval is the change in a time divided by
    the change in its count.
    """

    #: Messages whose last frame was handed to the native channel.
    messages_sent: int
    #: Frames handed to the native channel.
    frames_sent: int
    #: From the message being in the queue (when `enqueue_s` ends) to its first frame leaving it.
    queue_wait_s: float
    #: From `send` until the message is in the queue: deciding the chunking on the channel's first send, the channel state check, the queue's lock and the copy. `queue_wait_s` starts after it.
    enqueue_s: float
    #: Within `queue_wait_s`: reading libwebrtc's buffered amount before the first frame.
    first_check_s: float
    #: Within `queue_wait_s`: cutting the message's first frame off the queue.
    first_build_s: float
    #: Within `queue_wait_s`: libwebrtc's `Send` of the message's first frame.
    first_native_s: float
    #: libwebrtc's `Send` of every frame, summed over `frames_sent`.
    native_send_s: float
    #: From a message's first frame to its last being handed to the native channel.
    send_s: float
    #: Times the pump stopped with frames queued because the native buffer was full.
    stalls: int
    #: The time the pump spent stopped that way.
    stall_s: float
    #: Messages the reassembler completed, including dropped oversized ones.
    messages_received: int
    #: Frames received.
    frames_received: int
    #: From a message's first frame arriving to its last.
    reassembly_s: float

class SctpStats:
    """The SCTP association that carries a connection's data channels, as
    dcsctp tracks it. Counters are cumulative; the rest are its state when read.
    """

    packets_sent: int
    messages_sent: int
    #: Packets that carried a retransmitted chunk.
    packets_retransmitted: int
    #: Retransmitted payload and chunk headers.
    bytes_retransmitted: int
    packets_received: int
    messages_received: int
    #: How much may be in flight before an acknowledgement.
    congestion_window_bytes: int
    #: Chunks in flight, not yet acknowledged.
    unacked_chunks: int
    #: The smoothed round trip time, in milliseconds.
    smoothed_rtt_ms: int
    #: The receive window the peer last announced.
    peer_receive_window_bytes: int
    #: Whether both ends negotiated message interleaving.
    message_interleaving: bool

class StatsReport:
    inbound_rtp: list[InboundRtpStats]
    outbound_rtp: list[OutboundRtpStats]
    candidate_pairs: list[IceCandidatePairStats]
    data_channels: list[DataChannelStats]
    #: The SCTP association; None before a data channel has created it.
    sctp: Optional[SctpStats]

# ── Frame metadata ────────────────────────────────────────────────────────────

def time_micros() -> int:
    """Read the clock that capture times are taken from, in microseconds.

    On Apple platforms the clock counts from the first time the process reads
    it, starting at one hour. Elsewhere it is the engine's monotonic clock. On
    every platform only the difference between two readings taken in one
    process means anything, and a capture time should be a reading of this
    clock. On Apple platforms a capture time that is not a recent reading of it
    still travels in the trailer exactly, and its frame is timed on arrival.
    See `docs/av-sync.md`.

    The `capture_time_us` arguments of `Track.push_video_frame` and
    `Track.push_pcm` take their capture times on this clock. Read it once per
    unit of produced media and stamp every track with that one value: audio and
    video are synchronised by sharing a capture time, not by reaching the
    encoder at the same moment.

        now = reactor_webrtc.time_micros()
        video.push_video_frame(bgra, w, h, capture_time_us=now)
        audio.push_pcm(pcm, 48_000, 1, capture_time_us=now)
    """
    ...

FRAME_METADATA_ATTRIBUTE: str
"""The SDP attribute peers declare frame-metadata support with.

Emitted at session level as `a=x-reactor-frame-metadata:<version>`, before the
first media section. Session level because support is a property of a peer's
code, not of one of its tracks.

Unregistered, hence the `x-` prefix. RFC 8866 requires a receiver to ignore an
attribute it does not recognise, which is what makes it safe to send
unconditionally. Note that libwebrtc — and browsers — drop unrecognised `a=`
lines when parsing, so read this from the signalled SDP string rather than from
anything the stack hands back."""

FRAME_METADATA_VERSION: int
"""Wire version of the trailer format this build speaks.

A peer declaring a different version reads as unsupported: an incompatible
change to the trailer bumps this, and old and new then never agree."""

class FrameMetadataGate:
    """What the remote peer declared about frame-metadata support.

    Available from `PeerConnection.frame_metadata_gate()`. It starts closed and
    is armed by `set_remote_description` from whether that description declares
    the capability. Every renegotiation re-arms it, so a peer that drops support
    closes it again.

    It drives three things, all inside the library: `create_answer` mirrors an
    offer that declared the capability; `set_remote_description` wires the
    metadata steps into the video transceivers once it is open; and the sender
    step appends nothing while it is closed, because handing a trailer to a peer
    that will not strip it hands the extra bytes to its decoder.

    Callers do not have to consult it — pass `user_data` whenever it is
    meaningful. Reading it is useful for diagnostics, since "did this peer
    agree?" is otherwise invisible."""

    def __init__(self) -> None:
        """A closed gate, not attached to any peer connection. Useful in tests."""
        ...
    def is_open(self) -> bool:
        """Whether trailers may be appended."""
        ...

class FrameMetadata:
    """Metadata attached to a video frame via the RTP packet trailer.

    All fields are zero / empty when not set by the sender.

    `capture_time_us` is when the sender says the frame was captured: the value it
    passed to `push_video_frame`, untouched, or a `time_micros()` read taken on
    its behalf when it passed none. On Apple platforms that clock counts from
    the first time the sending process reads it, starting at one hour. It comes
    off the sender's clock, so differences between stamps from one sender are
    what it supports — not a comparison against a local reading."""

    frame_id: int
    capture_time_us: int
    user_data: bytes
    def __init__(
        self,
        frame_id: int = 0,
        capture_time_us: int = 0,
        user_data: bytes = b"",
    ) -> None: ...

# ── Encoded-frame transform ───────────────────────────────────────────────────

class FrameAction:
    """What a FrameTransform callback should do with the frame."""

    Forward: FrameAction
    Drop: FrameAction

class EncodedFrame:
    """Snapshot of an encoded frame passed to a FrameTransform callback.

    Call `replace_data(new_bytes)` inside the callback to substitute the
    payload; the new bytes are forwarded when the callback returns
    `FrameAction.Forward`."""

    data: bytes
    is_key_frame: bool
    ssrc: int
    timestamp: int
    #: Capture time in milliseconds. For a sent frame, on the clock
    #: `time_micros()` reads; for a received frame, the sender's absolute
    #: capture time. Zero or less when unavailable. On Apple platforms a sent
    #: frame's value is its capture time's millisecond or the next one.
    capture_time_ms: int
    def replace_data(self, new_data: bytes) -> None: ...

class FrameTransform:
    """An encoded-frame callback attached to a transceiver sender or receiver.

    Create from a Python callable with `FrameTransform(callback)`.

    This is a registration, not a native object: attaching it does not take
    libwebrtc's single frame-transformer slot. The library owns that slot and
    composes this callback with its own frame-metadata step, so encoded-frame
    access and per-frame metadata work on the same transceiver.

    Callback signature: `callback(frame: EncodedFrame) -> FrameAction`"""

    def __init__(self, callback: Callable[[EncodedFrame], FrameAction]) -> None: ...

# ── Media ─────────────────────────────────────────────────────────────────────

class Track:
    def kind(self) -> MediaKind: ...
    def push_video_frame(
        self,
        pixels: bytes,
        width: int,
        height: int,
        user_data: Optional[bytes] = None,
        capture_time_us: Optional[int] = None,
        format: str = "bgra",
    ) -> None:
        """Push a raw video frame into a local video track: `width * height`
        pixels of `format`, row after row with no padding — `"bgra"` (the
        default, 4 bytes a pixel, B,G,R,A) or `"rgb24"` (3 bytes a pixel,
        R,G,B), in any case. Either is converted to the encoder's I420
        natively, so RGB pixels go in as they are. Raises `ValueError` for an
        unknown format and `RuntimeError` when `pixels` is shorter than the
        size needs or the size is zero.

        Pass `user_data` (bytes) to embed per-frame metadata in the encoded
        packet trailer. Nothing else has to be arranged: the trailer is appended
        once the peer has declared that it strips them, and `user_data` is
        silently dropped while it has not (see `FrameMetadataGate`).

        Pass `capture_time_us` (from `time_micros()`) to say when the frame was
        captured, instead of letting it inherit the moment it reached the
        encoder. Stamping this frame and the audio produced with it from one
        `time_micros()` read is what lets the receiver play them together. On
        Apple platforms a capture time that is not a recent reading of
        `time_micros()` is not used to time the frame, which is timed on
        arrival; a trailer still carries it exactly.
        Independent of `user_data`: a frame can carry either, both, or neither."""
        ...
    def on_video_frame(
        self,
        callback: Union[
            Callable[[bytes, int, int, Optional[FrameMetadata]], None],
            Callable[[bytes, int, int], None],
        ],
        format: str = "bgra",
    ) -> None:
        """Register a callback for decoded video frames from a remote track,
        as `format`: `"bgra"` (the default, `width * height * 4` bytes,
        B,G,R,A) or `"rgb24"` (`width * height * 3` bytes, R,G,B), in any
        case, converted from the decoder's output natively, in one step.
        Replaces any callback set before, of either format; `handoff_stats`
        counts from here. Raises `ValueError` for an unknown format.

        Preferred signature: `callback(pixels: bytes, width: int, height: int, metadata: FrameMetadata | None)`.
        Legacy 3-arg signature `callback(pixels, width, height)` is also accepted.

        `metadata` is `None` when no receiver transform is attached or when the
        sender did not include a trailer. When `metadata` is `None` and the
        4-arg call raises any exception, it is retried as a 3-arg call.

        Note: all-zero frames (empty jitter buffer from peers with no incoming
        RTP) are suppressed and will not trigger this callback."""
        ...
    def handoff_stats(self) -> HandoffStats:
        """How long this remote video track took to hand decoded frames to the
        `on_video_frame` callback, added up since the callback was set. All zero before a callback is set."""
        ...
    def on_encoder_feedback(
        self,
        callback: Callable[[Union[KeyFrameRequest, RateUpdate]], None],
    ) -> None:
        """Listen for encoder feedback on an inline-encoder track —
        `KeyFrameRequest` (answer with a key frame promptly) or
        `RateUpdate { bitrate_bps, framerate_fps }` (adapt your encoder's
        target). Only tracks created with `inline_encoder` carry feedback;
        builtin-encoder tracks reject this registration, and so do audio
        tracks. Latest registration wins."""
        ...
    def push_pcm(
        self,
        pcm: bytes,
        sample_rate: int,
        channels: int,
        capture_time_us: Optional[int] = None,
    ) -> None:
        """Push interleaved signed 16-bit little-endian PCM to a local audio track
        created with `PeerConnectionFactory.create_audio_track_with_local_source`.
        `pcm` must have even byte length and `len(pcm) // 2` must be a multiple of
        `channels`. No-op for ADM-backed or remote tracks.

        Pass `capture_time_us` (from `time_micros()`) to say when the audio was
        captured. A track's RTP timestamp otherwise counts only the samples it
        has been handed, which says how much audio exists but not when it
        happened; giving this the same value as the video captured alongside it
        is what lets the receiver play the two together. On Apple platforms a
        capture time that is not a recent reading of `time_micros()` is not
        used: the audio is timed on arrival."""
        ...
    def on_audio_frame(
        self,
        callback: Callable[[bytes, int, int, int], None],
    ) -> None:
        """Register `callback(pcm: bytes, sample_rate: int, channels: int, frames: int)`.

        Note: all-zero frames (empty jitter buffer from peers with no incoming RTP)
        are suppressed and will not trigger this callback."""
        ...

class EncodedVideoTrack:
    def push_encoded_frame(
        self,
        data: bytes,
        is_key_frame: bool = False,
        width: int = 0,
        height: int = 0,
        rtp_timestamp: int = 0,
        user_data: Optional[bytes] = None,
    ) -> None:
        """Push a compressed video frame (Annex-B H.264 or VP8/VP9).

        Pass `user_data` (bytes) to embed per-frame metadata in the encoded
        packet trailer. Nothing else has to be arranged: the trailer is appended
        once the peer has declared that it strips them, and `user_data` is
        silently dropped while it has not (see `FrameMetadataGate`)."""
        ...
    def on_encoder_feedback(
        self,
        callback: Callable[[Union[KeyFrameRequest, RateUpdate]], None],
    ) -> None:
        """Listen for encoder feedback on a pre-encoded track — answer
        `KeyFrameRequest` by pushing an IDR promptly, adapt on
        `RateUpdate { bitrate_bps, framerate_fps }`. Latest registration
        wins."""
        ...
    def add_to_peer_connection(self, pc: PeerConnection) -> None: ...
    def add_transceiver(
        self, pc: PeerConnection, direction: TransceiverDirection
    ) -> Transceiver: ...

class Transceiver:
    def mid(self) -> Optional[str]: ...
    def kind(self) -> MediaKind: ...
    async def set_track(self, track: Union[Track, EncodedVideoTrack]) -> None:
        """Attach a local track to this transceiver's sender.

        The track joins the one MediaStream this peer publishes under, which is what
        lets the remote sync a published audio track against a published video
        track. It reaches the wire in the next offer or answer."""
    async def set_direction(self, direction: TransceiverDirection) -> None: ...
    async def set_jitter_buffer_minimum_delay(self, delay_s: Optional[float]) -> None:
        """Hold this transceiver's received media in the jitter buffer for at
        least `delay_s` seconds (`RTCRtpReceiver.jitterBufferTarget`); None
        restores the default. A floor, so it can only add latency; to cut
        playout latency use
        `PeerConnectionFactoryBuilder.with_receive_playout_delay`. Remembered
        when set before the stream exists. Raises ValueError for a negative,
        NaN, or above-10 s delay."""
        ...
    async def set_codec_preferences(self, codecs: list[VideoCodec]) -> None:
        """Reorder this video transceiver's codec preferences: `codecs`, most
        preferred first, sort ahead of every other codec the endpoint
        supports; nothing is dropped. Must be called before
        create_answer()/create_offer() for the change to appear in the SDP.
        Raises if this transceiver carries audio, not video.

        Once negotiation completes, PeerConnection.set_local_description /
        set_remote_description also make this transceiver's own sender
        actually encode with whichever preferred codec was negotiated, not
        just list it first in the SDP — handled automatically, no further
        call needed.
        """
        ...
    async def set_send_bitrate(
        self, min_bps: Optional[int] = None, max_bps: Optional[int] = None
    ) -> None:
        """Set this transceiver's per-sender bitrate bounds — the ceiling that
        actually caps the video encoder.

        A different knob from PeerConnection.set_bitrate, and the two are
        conjunctive: the lower one wins. set_bitrate bounds the aggregate
        congestion-control estimate for the whole connection; this bounds one
        stream's share of it.

        Without this call the stream's ceiling is libwebrtc's resolution-keyed
        default — 2500 kbps above 960x540, so 720p, 1080p and 4K all cap at
        2.5 Mbps however high the congestion-control ceiling goes. Setting
        max_bps here is the only way to lift it.

        Pass None to leave a bound at its libwebrtc default. A negative value
        raises rather than clearing the bound, since None is how a bound is
        left unset and a negative is far likelier to be a mistake. Units are
        bits-per-second, applied to the first encoding.
        """
        ...
    def set_sender_transform(self, transform: FrameTransform) -> None:
        """Attach a FrameTransform to the sender path of this transceiver.
        The transform runs after the encoder, before RTP packetization.

        Composes rather than replaces: the callback runs first, on the bytes the
        encoder produced, and the frame-metadata trailer is appended after. Calling
        this again replaces the callback."""
        ...
    def set_receiver_transform(self, transform: FrameTransform) -> None:
        """Attach a FrameTransform to the receiver path of this transceiver.
        The transform runs after RTP depacketization, before the decoder.

        Composes rather than replaces, as on the sender. The callback runs before
        the metadata trailer is stripped, so it sees exactly the bytes that
        arrived."""
        ...

# ── Data channel ──────────────────────────────────────────────────────────────

class DataChannelQueueFull(RuntimeError):
    """A chunked channel's send queue cannot take the message yet. Nothing was
    sent and the channel is still usable: wait for `on_buffered_amount_low` or
    `drain()`, then send again."""

class DataChannelMessageTooLarge(RuntimeError):
    """The message is larger than the chunked channel's effective limit (the
    smaller of this side's `max_message_size` and the peer's). Nothing was
    sent."""

class DataChannel:
    def label(self) -> str: ...
    def state(self) -> DataChannelState: ...
    def buffered_amount(self) -> int:
        """Bytes waiting to be sent. On a chunked channel this includes what is
        still queued beyond libwebrtc's own buffer."""
        ...
    def send(self, data: bytes, binary: bool = True) -> None:
        """Send a message. On a chunked channel it may be larger than
        libwebrtc's 16 MiB send buffer: it is queued and leaves as frames.
        Raises `DataChannelQueueFull` or `DataChannelMessageTooLarge` without
        sending anything."""
        ...
    def is_chunked(self) -> bool:
        """Whether this channel carries chunked messages: its connection
        negotiated chunking and it is ordered and fully reliable. Decided once
        the channel is open; `False` before."""
        ...
    def chunking_stats(self) -> Optional[ChunkingStats]:
        """Where this channel's messages have spent their time since it opened,
        as running totals; `None` on a channel that is not chunked."""
        ...
    def ordered(self) -> bool: ...
    def reliable(self) -> bool: ...
    def set_buffered_amount_low_threshold(self, threshold: int) -> None:
        """Threshold for `on_buffered_amount_low`; on a chunked channel it
        applies to `buffered_amount()`, queue included."""
        ...
    def on_buffered_amount_low(self, callback: Callable[[], None]) -> None: ...
    def drain(self, timeout: float = 30.0) -> Awaitable[bool]:
        """Resolve to `True` once everything queued has been handed to SCTP and
        libwebrtc's own buffer is empty; `False` after `timeout` seconds or when
        the channel stops being open. `float("inf")` waits without limit;
        NaN raises `ValueError`."""
        ...
    def close(self, drain_timeout: float = 5.0) -> None:
        """Close the channel. A chunked channel first drains what it has
        queued, for up to `drain_timeout` seconds (`float("inf")`: without
        limit; NaN raises `ValueError`)."""
        ...
    def on_message(self, callback: Callable[[bytes, bool], None]) -> None:
        """`callback(data, binary)` for every incoming message. On a chunked
        channel it fires once per whole message, including messages that
        arrived before it was set."""
        ...
    def handoff_stats(self) -> MessageHandoffStats:
        """How long this channel took to hand whole messages to the
        `on_message` callback, added up since the callback was set."""
        ...
    def on_state_change(self, callback: Callable[[DataChannelState], None]) -> None: ...
    def on_open(self, callback: Callable[[], None]) -> None:
        """`callback()` when the channel opens. `on_state_change`, `on_open`
        and `on_close` are independent: setting one keeps the others."""
        ...
    def on_close(self, callback: Callable[[], None]) -> None:
        """`callback()` when the channel closes. Independent of
        `on_state_change` and `on_open`."""
        ...

# ── Observer ──────────────────────────────────────────────────────────────────

class PeerConnectionObserver:
    on_connection_state_change: Optional[Callable[[PeerConnectionState], None]]
    on_ice_gathering_change: Optional[Callable[[IceGatheringState], None]]
    on_ice_candidate: Optional[Callable[[IceCandidate], None]]
    on_track: Optional[Callable[[MediaKind, Track], None]]
    on_data_channel: Optional[Callable[[DataChannel], None]]
    def __init__(self) -> None: ...

# ── Peer connection ───────────────────────────────────────────────────────────

class PeerConnection:
    async def create_offer(self) -> SessionDescription:
        """Create an offer.

        Every offer advertises frame-metadata support as a session-level
        `a=x-reactor-frame-metadata:<version>`, because this library supports it. A
        peer that does not understand the attribute ignores it. The declaration is
        what lets the answerer tell us it strips trailers, which is what opens this
        connection's `FrameMetadataGate`."""
        ...
    async def create_answer(self) -> SessionDescription:
        """Create an answer.

        Mirrors the offer on frame metadata: the capability is declared only when
        the offer declared it. Requires `set_remote_description` to have been
        called with the offer first, which is already the only valid order."""
        ...
    async def set_local_description(self, sdp: SessionDescription) -> None: ...
    async def set_remote_description(self, sdp: SessionDescription) -> None:
        """Apply the remote description, and arm this connection's
        `FrameMetadataGate` from it.

        The gate opens when `sdp` declares the capability and closes when
        it does not, on every call — so a renegotiation in which the peer drops
        support closes it again."""
        ...
    def frame_metadata_gate(self) -> FrameMetadataGate:
        """What the remote peer declared about frame-metadata support.

        Diagnostic: the library already consults it when answering, when
        installing the transforms, and when appending a trailer, so a caller does
        not need to. It stays closed until `set_remote_description` sees a remote
        description that declares support."""
        ...
    async def add_ice_candidate(self, candidate: IceCandidate) -> None:
        """Add a remote ICE candidate received out of band (trickle ICE).

        An empty `candidate.candidate` string is the end-of-candidates marker
        (RFC 8838) and succeeds as a no-op rather than failing the
        candidate-string parse."""
        ...
    def add_track(self, track: Track) -> None: ...
    def add_transceiver(
        self, kind: MediaKind, direction: TransceiverDirection
    ) -> Transceiver: ...
    async def transceivers(self) -> list[Transceiver]: ...
    def create_data_channel(self, label: str) -> DataChannel: ...
    async def get_stats(self) -> StatsReport: ...
    async def set_bitrate(
        self,
        min_bps: Optional[int] = None,
        start_bps: Optional[int] = None,
        max_bps: Optional[int] = None,
    ) -> None:  # raises RuntimeError if libwebrtc rejects the settings
        """Adjust the bandwidth estimate limits and starting point.

        All arguments are optional; pass `None` to leave a value at its
        libwebrtc default. Units are bits-per-second.

        Typical streaming values: `min_bps=200_000, start_bps=500_000, max_bps=2_000_000`."""
        ...

# ── per-track options + builder (5617) ───────────────────────────────────────

class AudioTrackSource:
    """Where an audio track's samples come from."""
    Adm: AudioTrackSource
    """The factory's ADM — platform mic (real device) or shared synthetic pipe."""
    LocalPush: AudioTrackSource
    """An independent per-track push source; feed with `Track.push_pcm`."""

class H264Backend:
    """H.264 backend selectable per raw video track."""
    VideoToolbox: H264Backend
    """Apple's hardware VideoToolbox (macOS/iOS)."""
    OpenH264: H264Backend
    """Cisco's software OpenH264 — needs `with_openh264(lib_path)`."""

@final
class KeyFrameRequest:
    """A keyframe demand routed to `on_encoder_feedback` — answer with an IDR on
    the next pushed frame or new receivers wait out the whole GOP."""

@final
class RateUpdate:
    """A congestion-controller allocation routed to `on_encoder_feedback`."""
    bitrate_bps: int
    framerate_fps: float

@final
class RawVideoFrameInfo:
    """The raw frame an inline encoder callback receives. Planes are copies."""
    codec: VideoCodec
    width: int
    height: int
    rtp_timestamp: int
    request_key_frame: bool
    y: bytes
    u: bytes
    v: bytes

class PeerConnectionFactoryBuilder:
    """Builds a [`PeerConnectionFactory`] knob by knob. Everything is optional:
    `PeerConnectionFactoryBuilder().build()` is the plain headless factory."""

    def __init__(self) -> None: ...
    def with_adm(self, platform: bool) -> None:
        """`True` for the real mic/speaker, `False` for the synthetic push device."""
        ...
    def with_platform_adm(self) -> None:
        """Platform audio device + full DSP chain (AEC3/NS/AGC/high-pass)."""
        ...
    def with_synthetic_adm(self) -> None:
        """The push (synthetic) audio device — the default."""
        ...
    def with_apm(
        self,
        echo_canceller: bool = False,
        noise_suppression: bool = False,
        agc: bool = False,
        high_pass_filter: bool = False,
    ) -> None:
        """Configure the audio-processing chain (all stages default to off)."""
        ...
    def with_metadata(self, enabled: bool) -> None:
        """Factory-wide frame-metadata kill switch (default enabled)."""
        ...
    def with_dtls_in_stun(self, enabled: bool) -> None:
        """Run the DTLS handshake inside the ICE binding requests — SPED
        (draft-hancke-webrtc-sped), default disabled. Saves about one round trip
        when the peer supports it; falls back to the normal post-ICE handshake
        when it does not. Factory-wide: libwebrtc reads it from the factory's
        environment. The SCTP half of the same saving is
        `RtcConfiguration.sctp_snap`."""
        ...
    def with_dc_chunking(
        self,
        max_burst: int = 256,
        max_message_size: int = 64 * 1024 * 1024,
        send_buffer_limit: int = 128 * 1024 * 1024,
        chunk_size: int = 64 * 1024,
    ) -> None:
        """Fast, large data-channel messages.

        Sets dcsctp's `max_burst` (packets per send and per SACK; upstream's 4
        makes a message above ~4.6 KB ramp up over one round trip per doubling)
        for every data channel of the factory, and offers chunking to every
        peer connection it creates through `a=x-reactor-dc-chunking`. A channel
        is chunked only when the peer declares chunking too; against any other
        peer nothing changes. `build()` raises when the values cannot work
        together."""
        ...
    def with_dc_callbacks_on_network_thread(self, enabled: bool) -> None:
        """Run the data channels' callbacks (`on_message`, `on_state_change`,
        `on_open`, `on_close`, `on_buffered_amount_low`) on libwebrtc's network
        thread, where the events happen, instead of posting each one to the
        signaling thread first. Default disabled.

        It saves a thread hop per message: on loopback a small message's round
        trip is 30-40% shorter. The network thread carries every packet of the
        factory, and each callback holds it while it runs, GIL wait included:

        - Return quickly. Hand the work to your event loop
          (`loop.call_soon_threadsafe`) or a queue.
        - Don't call `PeerConnection` methods from the callbacks: they wait on
          the signaling thread, which may be waiting on the network thread.
          The channel's own methods are fine: a state change or
          `on_buffered_amount_low` they raise from inside a callback runs once
          that callback returns.
        - Another Python thread holding the GIL holds up the network thread
          for as long as it does."""
        ...
    def with_sctp_tuning(
        self,
        low_latency: bool = False,
        initial_cwnd_mtus: int | None = None,
        min_cwnd_mtus: int | None = None,
        rto_initial_ms: int | None = None,
        rto_min_ms: int | None = None,
        delayed_ack_max_ms: int | None = None,
        immediate_sack_under_cwnd_mtus: int | None = None,
    ) -> None:
        """dcsctp's congestion control and timers for every data channel of
        the factory (libwebrtc patch 0011). Each value left `None` keeps
        upstream's: a 10-packet initial window, a 4-packet floor after a loss,
        a 400 ms minimum retransmission timeout, SACKs held up to 200 ms.

        `low_latency=True` is the setting for commands on a long or lossy path:
        a 200-packet initial window, a 100-packet floor after a loss, SACKs
        held at most 20 ms and asked for at once. On an emulated 200 ms path
        with 0.1% loss it cut a 100 KB command from ~600 to ~200 ms and 1 MB
        from ~5.5 to ~1.8 s; after an idle second, 1 MB went from 1.4 s to one
        round trip. Set it on both ends. The floor keeps sending ~120 KB per
        round trip after a loss instead of backing off, which suits commands
        more than bulk transfers over congested links.

        Keywords override single values, with or without `low_latency`.
        `build()` raises `RuntimeError` for a value of 0 or out of range."""
        ...
    def with_send_playout_delay(self, min_s: float = 0.0, max_s: float = 0.0) -> None:
        """Stamp the playout-delay RTP header extension on every video frame
        the factory sends, asking each receiver to keep its playout delay
        between `min_s` and `max_s` seconds. The defaults ask for immediate
        playout. Factory-wide: libwebrtc reads it from the factory's
        environment. Raises ValueError for a negative or NaN value,
        `min_s > max_s`, or `max_s` beyond 40.95 s."""
        ...
    def with_receive_playout_delay(self, min_s: float = 0.0, max_s: float = 0.0) -> None:
        """Play every video stream the factory receives with its playout delay
        held between `min_s` and `max_s` seconds, whatever the sender asks for.
        The defaults hand each frame to the decoder as soon as it is complete,
        dropping the ~10 ms of render smoothing a default receiver adds. Same
        validation as `with_send_playout_delay`."""
        ...
    def with_nvdec(self) -> None:
        """Decode video on the first visible NVIDIA GPU with NVDEC, ahead of the
        software decoders, for each of H.264, H.265 (Main), VP8, VP9 (profile 0) and AV1
        (main) it decodes (Linux; `CUDA_VISIBLE_DEVICES` picks the GPU). Never
        fails the factory: without a GPU or driver, or for a codec the GPU does
        not decode, video decodes as it would without this."""
        ...
    def with_nvenc(self) -> None:
        """Encode video on the first visible NVIDIA GPU with NVENC, ahead of the
        software encoders, for each of H.264 (constrained baseline), H.265 (Main) and AV1
        (main) it encodes; VP8 and VP9 have no NVENC encoder (Linux;
        `CUDA_VISIBLE_DEVICES` picks the GPU; in a container,
        `NVIDIA_DRIVER_CAPABILITIES` must include `video`). Never fails the
        factory: without a GPU, a driver or an encoder (an A100, H100 or B200
        has none), or for a codec the GPU does not encode, video encodes as it
        would without this. A stream NVENC cannot take (an odd size, one outside
        the GPU's limits, no session left) goes to the software encoder."""
        ...
    def with_openh264(self, lib_path: str) -> None:
        """Register the OpenH264 backend from a downloaded library path
        (attribution requirements apply; a failed load degrades to "no backend").
        Only wheels built with the feature expose this."""
        ...
    def build(self) -> PeerConnectionFactory:
        """Finalise the factory. This builder is consumed."""
        ...

# ── Factory ───────────────────────────────────────────────────────────────────

class PeerConnectionFactory:
    def __init__(
        self,
        platform_adm: bool = False,
        echo_canceller: bool = False,
        noise_suppression: bool = False,
        agc: bool = False,
        high_pass_filter: bool = False,
    ) -> None: ...
    def create_peer_connection(
        self,
        config: RtcConfiguration,
        observer: PeerConnectionObserver,
    ) -> PeerConnection: ...
    def create_video_track(self, id: str) -> Track: ...
    def create_audio_track(self, id: str) -> Track: ...
    def create_audio_track_with_local_source(self, id: str) -> Track:
        """Create a local audio track with a per-track audio source independent of
        the factory ADM. Feed samples via `track.push_pcm(pcm, sample_rate, channels)`.
        Each call returns an independent track, so different audio can be pushed to
        different peer connections."""
        ...
    def push_audio_frame(
        self, pcm: bytes, sample_rate: int, channels: int
    ) -> None:
        """Feed interleaved signed 16-bit little-endian PCM to the synthetic ADM."""
        ...
    @staticmethod
    @staticmethod
    def builder() -> PeerConnectionFactoryBuilder:
        """Start composing a factory — same as constructing the builder directly."""
        ...
    def create_video_track_with_options(
        self,
        id: str,
        *,
        pre_encoded: tuple[int, int] | None = None,
        inline_encoder: Callable[
            [RawVideoFrameInfo], bytes | tuple[bytes, bool] | None
        ]
        | None = None,
        h264_backend: H264Backend | None = None,
        frame_metadata: bool | None = None,
    ) -> Track | EncodedVideoTrack:
        """Create a local video track with per-track options — encoder plumbing,
        backend, and metadata. Returns `Track` for plain/inline tracks, or
        `EncodedVideoTrack` when `pre_encoded=(width, height)` is given.
        `pre_encoded` and `inline_encoder` are mutually exclusive; `h264_backend`
        with any custom encoder raises (your own pipeline owns the bytes)."""
        ...
    def create_audio_track_with_options(
        self,
        id: str,
        *,
        source: AudioTrackSource | None = None,
        echo_cancellation: bool | None = None,
        noise_suppression: bool | None = None,
        auto_gain_control: bool | None = None,
        high_pass_filter: bool | None = None,
    ) -> Track:
        """Create a local audio track with a per-track source and per-source
        processing constraints. See `create_audio_track_with_local_source` for
        the headless pre-curated shape of the `LocalPush` case."""
        ...
    @staticmethod
    def with_encoded_video_track(
        track_id: str, width: int, height: int
    ) -> tuple[PeerConnectionFactory, EncodedVideoTrack]: ...
    def set_adm_playout_enabled(self, enabled: bool) -> None: ...

# ── Standalone video codecs ───────────────────────────────────────────────────
#
# libwebrtc's video encoders and decoders without a peer connection: RGB frames
# in, one encoded frame out per call, and back. Frames are numpy uint8 arrays
# of shape (H, W, 3); numpy is imported on first use (`reactor-webrtc[numpy]`).
#
# Bitstream format of one encoded frame (`EncodedVideoFrame.data`, and what
# `VideoDecoder.decode` takes):
#
#   H.264  one access unit, Annex B (start codes), constrained baseline; a key
#          frame carries its SPS and PPS
#   H.265  one access unit, Annex B (start codes), Main profile; a key frame
#          carries its VPS, SPS and PPS (NVENC and NVDEC only)
#   VP8    one frame, as the encoder emits it
#   VP9    one frame, as the encoder emits it; one spatial layer, no superframe
#   AV1    one temporal unit of OBUs, each with its size field (low-overhead
#          format); a key frame carries the sequence header
#
# Threading: every call blocks until its own frame is done and returns that
# frame's output, never a later one's. Encode and decode run with the GIL
# released, so different encoders and decoders run in parallel from Python
# threads. Calls on one encoder or decoder from several threads take turns.

class CodecError(RuntimeError):
    """A standalone codec call failed in the backend. An encoder makes its next
    frame a key frame; a decoder waits for a key frame."""

class CodecUnsupported(CodecError):
    """No backend in this process runs this codec with these settings.
    `VideoCodecs.capabilities()` lists the ones that do."""

class CodecNeedsKeyFrame(CodecError):
    """The decoder needs a key frame and was given another frame. Nothing was
    decoded, and the decoder still waits for a key frame."""

class CodecBackend:
    """Which backends a codec may be created on."""

    Auto: CodecBackend
    """Hardware when a hardware backend accepts the settings, software otherwise.
    A hardware decoder falls back to the codec's software decoder, from that
    frame on, on a stream the hardware does not decode (NVDEC below its minimum
    size, or a bit depth it does not take); its `implementation` stays the
    hardware backend's."""
    Hardware: CodecBackend
    """Hardware only: creation raises `CodecUnsupported` without one, and a
    decoder raises `CodecError` on a stream the hardware does not decode."""
    Software: CodecBackend
    """Software only."""

@final
class CodecSupport:
    """One backend for one codec."""

    @property
    def codec(self) -> VideoCodec: ...
    @property
    def hardware(self) -> bool:
        """Whether the backend is the platform's hardware codec (VideoToolbox
        counts as hardware, as libwebrtc reports it)."""
        ...
    @property
    def implementation(self) -> str:
        """`"VideoToolbox"` or `"OpenH264"` for H.264, `"libvpx"` for VP8 and
        VP9, `"libaom"` (encode) or `"dav1d"` (decode) for AV1."""
        ...

@final
class CodecCapabilities:
    """The codecs this process can encode and decode, one entry per backend,
    hardware first within each codec. A codec missing from a list cannot be
    created in that direction here."""

    @property
    def encoders(self) -> list[CodecSupport]: ...
    @property
    def decoders(self) -> list[CodecSupport]: ...
    def can_encode(self, codec: VideoCodec) -> bool: ...
    def can_decode(self, codec: VideoCodec) -> bool: ...

@final
class VideoCodecs:
    """The video codec backends this process can run, and the place to create
    standalone encoders and decoders on them. H.264 runs on VideoToolbox on
    macOS and iOS, and on OpenH264 in a wheel built with the `openh264`
    feature (`with_openh264`); VP8 and VP9 on libvpx; AV1 on libaom (encode)
    and dav1d (decode). Asked for (Linux), NVDEC on an NVIDIA GPU decodes
    (`nvdec=True`) and NVENC encodes (`nvenc=True`) each of them the GPU runs,
    ahead of the software codecs."""

    def __init__(self, nvdec: bool = False, nvenc: bool = False) -> None:
        """`nvdec` adds NVDEC as the hardware decoder of each of H.264, H.265, VP8,
        VP9 and AV1 the first visible NVIDIA GPU decodes (Linux;
        `CUDA_VISIBLE_DEVICES` picks it). `nvenc` adds NVENC as the hardware
        encoder of each of H.264, H.265 and AV1 it encodes; an encoder NVENC does not
        open (an odd size, one outside the GPU's limits, no session left) is
        created on the software backend instead. A codec the GPU does not run
        is left out: `capabilities()` lists an `NVDEC` hardware decoder or an
        `NVENC` hardware encoder per codec it is there for."""
        ...
    @staticmethod
    def with_openh264(
        lib_path: str, nvdec: bool = False, nvenc: bool = False
    ) -> VideoCodecs:
        """Add Cisco's OpenH264 loaded from `lib_path` as the software H.264
        backend; its binary license requires attribution in your app. Only in
        wheels built with the `openh264` feature. Raises when the library does
        not load. `nvdec` and `nvenc` as for the constructor."""
        ...
    def capabilities(self) -> CodecCapabilities: ...
    def encoder(
        self,
        codec: VideoCodec,
        width: int,
        height: int,
        *,
        bitrate_bps: int = 2_000_000,
        framerate: float = 30.0,
        backend: CodecBackend = CodecBackend.Auto,
    ) -> VideoEncoder:
        """An encoder for `codec`, starting at `width` x `height` (both even).

        libwebrtc's encoders are real-time and rate-controlled: they aim at
        `bitrate_bps` over a second of frames at `framerate`, whatever
        timestamps the frames carry. Raises `CodecUnsupported` when no backend
        `backend` allows accepts it, `ValueError` for a bad size or rate."""
        ...
    def decoder(
        self, codec: VideoCodec, *, backend: CodecBackend = CodecBackend.Auto
    ) -> VideoDecoder:
        """A decoder for `codec`. Raises `CodecUnsupported` when no backend
        `backend` allows has one."""
        ...

@final
class EncodedVideoFrame:
    """One encoded frame, in its codec's bitstream format."""

    @property
    def data(self) -> bytes: ...
    @property
    def key_frame(self) -> bool:
        """Whether a decoder can start from this frame."""
        ...
    @property
    def width(self) -> int: ...
    @property
    def height(self) -> int: ...
    @property
    def timestamp_us(self) -> int:
        """The timestamp given to `encode`, unchanged."""
        ...

@final
class VideoEncoder:
    """A video encoder that runs outside a peer connection.

    Key frames: the first frame, the first frame of a new size, the frame after
    a failed call, and the frame after `request_key_frame()`. A backend may add
    key frames of its own, so read `EncodedVideoFrame.key_frame` rather than
    predicting it. Every other frame references the one before it: no
    B-frames, and frames come out in the order they went in."""

    @property
    def codec(self) -> VideoCodec: ...
    @property
    def implementation(self) -> str:
        """The backend this encoder runs on, e.g. `"VideoToolbox"` or `"libvpx"`."""
        ...
    @property
    def is_hardware(self) -> bool: ...
    @property
    def bitrate_bps(self) -> int: ...
    @property
    def framerate(self) -> float: ...
    def request_key_frame(self) -> None:
        """Make the next frame a key frame. Asking again before it is encoded
        changes nothing."""
        ...
    def set_rates(self, bitrate_bps: int, framerate: float) -> None:
        """Change the target bitrate and the frame rate it is spread over, from
        the next frame on. Raises `ValueError` for 0 or a non-positive rate."""
        ...
    def encode(
        self, frame: NDArray[np.uint8], timestamp_us: int = 0
    ) -> Optional[EncodedVideoFrame]:
        """Encode one RGB frame, a uint8 array of shape (H, W, 3) with both
        sides even, and return its encoded frame carrying `timestamp_us` back.
        Blocks, with the GIL released, until the backend is done with it.

        `None` means the backend dropped the frame; the next one still
        references the last frame that came out. Raises `TypeError` or
        `ValueError` for a frame of the wrong type, dtype or shape, and
        `CodecError` when the backend fails (the next frame is then a key
        frame)."""
        ...

@final
class VideoDecoder:
    """A video decoder that runs outside a peer connection. It keeps its
    reference frames between calls, so it takes one stream's frames in the
    order they were encoded.

    It needs a key frame first: after it is created, after `reset()`, and
    after a failed call. Until then it refuses every other frame with
    `CodecNeedsKeyFrame` and leaves its state untouched."""

    @property
    def codec(self) -> VideoCodec: ...
    @property
    def implementation(self) -> str:
        """The backend this decoder runs on, e.g. `"VideoToolbox"` or `"dav1d"`."""
        ...
    @property
    def is_hardware(self) -> bool: ...
    @property
    def needs_key_frame(self) -> bool:
        """Whether the next frame must be a key frame."""
        ...
    def reset(self) -> None:
        """Forget every frame decoded so far, as when a stream starts over: the
        next frame must be a key frame. On `CodecError` the decoder is unusable
        until a later `reset()` succeeds."""
        ...
    def decode(self, data: bytes) -> Optional[NDArray[np.uint8]]:
        """Decode one encoded frame and return its picture as a writable uint8
        array of shape (H, W, 3), RGB. Blocks, with the GIL released, until the
        backend is done with it. The backend writes the picture straight into
        a new, C-contiguous array that the caller owns: no copy is made on the
        way, and a later decode never changes it.

        `None` means the frame gave no picture, which a whole frame from
        `VideoEncoder` does not. Raises `CodecNeedsKeyFrame` for anything but
        a key frame while `needs_key_frame`, `ValueError` for empty data, and
        `CodecError` when the backend fails (the decoder then waits for a key
        frame)."""
        ...
