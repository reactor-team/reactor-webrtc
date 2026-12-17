//! `reactor-webrtc-sys` — low-level FFI to an owned `libwebrtc` build.
//!
//! This crate is the unsafe boundary: opaque handle types and `extern "C"`
//! declarations implemented by the C++ glue in `glue/reactor_webrtc.cpp`.
//! Application code should use the safe [`reactor-webrtc`] crate instead.
//!
//! [`reactor-webrtc`]: https://docs.rs/reactor-webrtc
#![allow(non_camel_case_types)]

#[cfg(test)]
#[path = "../build_platform.rs"]
mod build_platform;

use std::os::raw::{c_char, c_int, c_void};

#[cfg(feature = "openh264")]
pub mod openh264;

// ── Opaque handles (owned by the C++ side) ───────────────────────────────────

#[repr(C)]
pub struct PeerConnectionFactory {
    _private: [u8; 0],
}
#[repr(C)]
pub struct PeerConnection {
    _private: [u8; 0],
}
#[repr(C)]
pub struct DataChannel {
    _private: [u8; 0],
}
#[repr(C)]
pub struct RtpTransceiver {
    _private: [u8; 0],
}
#[repr(C)]
pub struct MediaStreamTrack {
    _private: [u8; 0],
}
#[repr(C)]
pub struct FrameTransformer {
    _private: [u8; 0],
}
#[repr(C)]
pub struct VideoSource {
    _private: [u8; 0],
}
#[repr(C)]
pub struct AudioSource {
    _private: [u8; 0],
}
#[repr(C)]
pub struct AudioDeviceModule {
    _private: [u8; 0],
}

/// An encoded media frame handed to a frame-transform callback (Insertable
/// Streams / Encoded Transform). `data` and `mime_type` are valid only for the
/// duration of the callback; copy them to retain. `frame` is an opaque handle
/// for [`reactor_webrtc_encoded_frame_set_data`]. Layout must match the C
/// `ReactorEncodedFrame` in the glue.
#[repr(C)]
pub struct ReactorEncodedFrame {
    /// 0 = send (egress, encoder→packetizer), 1 = receive (ingress).
    pub direction: c_int,
    /// 1 = audio, 0 = video.
    pub is_audio: c_int,
    /// Video only (0 for audio): 1 if this is a key frame.
    pub is_key_frame: c_int,
    pub payload_type: u8,
    pub ssrc: u32,
    /// RTP timestamp.
    pub timestamp: u32,
    /// Capture timestamp in milliseconds (same monotonic epoch as `reactor_webrtc_time_micros`).
    /// Zero when unavailable (e.g. receive side before the sender sets CaptureTime).
    pub capture_time_ms: i64,
    pub data: *const u8,
    pub data_len: usize,
    pub mime_type: *const c_char,
    /// Opaque frame handle for [`reactor_webrtc_encoded_frame_set_data`].
    pub frame: *mut c_void,
}

/// Raw I420 video frame delivered to a custom encoder callback. Planes are
/// valid only for the duration of the call — copy if encoding asynchronously.
/// Layout must match `ReactorRawVideoFrame` in the C++ glue.
#[repr(C)]
pub struct ReactorRawVideoFrame {
    pub y: *const u8,
    pub y_stride: c_int,
    pub u: *const u8,
    pub u_stride: c_int,
    pub v: *const u8,
    pub v_stride: c_int,
    pub width: u32,
    pub height: u32,
    pub rtp_timestamp: u32,
    /// 1 if the media engine requests a key frame (IDR), 0 otherwise.
    pub request_key_frame: c_int,
    /// Negotiated codec — mirrors `webrtc::VideoCodecType`:
    /// VP8=1, VP9=2, AV1=3, H264=4, H265=5.
    pub codec: u32,
    /// Unique ID assigned by the factory per encoder instance (monotonically
    /// increasing). Used to route frames to the correct per-track queue when
    /// one factory serves multiple encoded video tracks.
    pub encoder_id: u64,
}

/// Filled by the custom encoder callback to deliver an encoded frame.
/// Set `data` to null (or return non-zero) to drop the frame.
/// Layout must match `ReactorEncodedVideoOutput` in the C++ glue.
#[repr(C)]
pub struct ReactorEncodedVideoOutput {
    pub data: *const u8,
    pub len: usize,
    pub is_key_frame: c_int,
    /// 0 = inherit width/height/rtp_timestamp from the raw frame.
    pub width: u32,
    pub height: u32,
    pub rtp_timestamp: u32,
    /// Called by C++ after the encoded bytes are copied; frees the buffer.
    /// May be null for static/frame-lifetime buffers.
    pub free_data: Option<extern "C" fn(data: *const u8, len: usize)>,
}

/// Options for [`reactor_webrtc_factory_create`]. ABI-versioned: `size` must be
/// `std::mem::size_of::<ReactorFactoryOptions>()`, so the glue can reject
/// callers built against an older struct — future fields are only appended,
/// and zero is always the absent/default value.
/// Layout must match `ReactorFactoryOptions` in the C++ glue.
#[repr(C)]
pub struct ReactorFactoryOptions {
    pub size: u32,
    /// 0 → synthetic ADM (push PCM via `reactor_webrtc_factory_push_audio_frame`);
    /// nonzero → the platform default ADM (real mic/speaker, e.g. CoreAudio).
    pub use_platform_adm: c_int,
    /// OR of REACTOR_APM_* bits (0 = all processing disabled).
    pub apm_flags: c_int,
    /// OpenH264 backend library path (NUL-terminated); null = no OpenH264.
    /// Only honored in builds with OpenH264 support — otherwise create fails.
    pub openh264_lib_path: *const c_char,
    /// Custom encode plumbing (registry / inline encoder); null = backends only.
    pub encode_cb: Option<
        extern "C" fn(
            userdata: *mut c_void,
            raw: *const ReactorRawVideoFrame,
            out: *mut ReactorEncodedVideoOutput,
        ) -> c_int,
    >,
    pub encode_userdata: *mut c_void,
    /// Called when the last encoder instance using `encode_userdata` is gone.
    pub encode_free_ud: Option<extern "C" fn(userdata: *mut c_void)>,
    /// Per-encoder-instance escape to the backend path; null = always custom.
    pub encode_use_builtin: Option<extern "C" fn(userdata: *mut c_void, encoder_id: u64) -> c_int>,
    /// Called during codec enumeration: nonzero while custom slots exist —
    /// gates the H264/H265 claim so plain factories keep the builtin-only
    /// advertisement. null = never claim via custom plumbing.
    pub encode_has_custom_slots: Option<extern "C" fn(userdata: *mut c_void) -> c_int>,
    /// Per-encoder-instance H264 backend preference for backend-routed
    /// instances: 0 = platform default (VideoToolbox on Apple, OpenH264
    /// elsewhere), 1 = VideoToolbox, 2 = OpenH264. null = all auto.
    pub encode_video_backend_for:
        Option<extern "C" fn(userdata: *mut c_void, encoder_id: u64) -> c_int>,
    /// Rate-control (BWE) updates for custom-slotted encoder instances: the
    /// target bitrate (bps) and framerate the congestion controller wants.
    /// null = suppress rate feedback.
    pub encode_rate_update: Option<
        extern "C" fn(userdata: *mut c_void, encoder_id: u64, bitrate_bps: u32, framerate_fps: f64),
    >,
    /// Nonzero → run the DTLS handshake inside the ICE binding requests
    /// (SPED, `draft-hancke-webrtc-sped`), by enabling libwebrtc's
    /// `WebRTC-IceHandshakeDtls` field trial. Factory-wide because field
    /// trials live in the factory's `Environment`, not in a peer connection.
    pub dtls_in_stun: c_int,
    /// dcsctp's `max_burst` for every data channel of the factory, through
    /// the `WebRTC-DcSctp-MaxBurst` field trial (libwebrtc patch 0005), when
    /// positive. 0 keeps upstream's default of 4.
    pub sctp_max_burst: c_int,
    /// Nonzero → every video stream the factory sends carries the
    /// playout-delay RTP header extension with these limits, through the
    /// `WebRTC-ForceSendPlayoutDelay` field trial. `0 <= min <= max <= 40950`.
    pub send_playout_delay_set: c_int,
    pub send_playout_delay_min_ms: c_int,
    pub send_playout_delay_max_ms: c_int,
    /// Nonzero → every video stream the factory receives plays out with these
    /// limits, whatever the sender's extension says, through the
    /// `WebRTC-ForcePlayoutDelay` field trial. Same bounds.
    pub recv_playout_delay_set: c_int,
    pub recv_playout_delay_min_ms: c_int,
    pub recv_playout_delay_max_ms: c_int,
    /// dcsctp congestion control and timers for every data channel of the
    /// factory, through the `WebRTC-DcSctp-*` field trials of libwebrtc patch
    /// 0011. Each positive value overrides upstream's default; 0 keeps it.
    /// Initial congestion window, in MTUs (upstream 10).
    pub sctp_initial_cwnd_mtus: c_int,
    /// Floor of the window after a loss detected by SACK, in MTUs (upstream 4).
    pub sctp_min_cwnd_mtus: c_int,
    /// Retransmission timeout before the first RTT sample, ms (upstream 500).
    pub sctp_rto_initial_ms: c_int,
    /// Retransmission timeout floor, ms (upstream 400).
    pub sctp_rto_min_ms: c_int,
    /// Longest the receiver holds a SACK, ms (upstream 200).
    pub sctp_delayed_ack_max_ms: c_int,
    /// Below this window, in MTUs, DATA asks for an immediate SACK (upstream 10).
    pub sctp_immediate_sack_under_cwnd_mtus: c_int,
    /// Tests only. When positive, each transformed video frame keeps the
    /// sender's transform delegate alive this many ms longer on its queue,
    /// through the `Reactor-SenderTransformHoldMs` field trial (libwebrtc patch
    /// 0012), so closing the sender drops the delegate's last reference there.
    pub sender_transform_hold_ms: c_int,
    /// Nonzero: decode video on the first visible NVIDIA GPU with NVDEC, ahead
    /// of the software decoders, for each of H.264, H.265, VP8, VP9 and AV1 it
    /// decodes (Linux). Without a GPU or driver, or for a codec the GPU does
    /// not decode, video decodes as it would without it.
    pub use_nvdec: c_int,
    /// Nonzero: encode video on the first visible NVIDIA GPU with NVENC, ahead
    /// of the software encoders, for each of H.264, H.265 and AV1 it encodes (Linux).
    /// Without a GPU, driver or encoder, or for a codec the GPU does not
    /// encode, video encodes as it would without it.
    pub use_nvenc: c_int,
}

// Pins the layout of `ReactorFactoryOptions` against the C struct in
// glue/reactor_webrtc.cpp, which carries the same numbers. Both sides build
// from one checkout, so no ABI version guards this struct; it only grows at
// its end, behind `size`. The offsets catch a field added on one side only
// within a run of `int`s, which the size alone would not place.
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(
        core::mem::size_of::<ReactorFactoryOptions>() == 152,
        "ReactorFactoryOptions changed size — update the C struct in \
         glue/reactor_webrtc.cpp and both assertions"
    );
    assert!(core::mem::offset_of!(ReactorFactoryOptions, dtls_in_stun) == 80);
    assert!(core::mem::offset_of!(ReactorFactoryOptions, sctp_initial_cwnd_mtus) == 112);
    assert!(core::mem::offset_of!(ReactorFactoryOptions, sender_transform_hold_ms) == 136);
    assert!(core::mem::offset_of!(ReactorFactoryOptions, use_nvdec) == 140);
    assert!(core::mem::offset_of!(ReactorFactoryOptions, use_nvenc) == 144);
};

impl Default for ReactorFactoryOptions {
    fn default() -> Self {
        Self {
            size: std::mem::size_of::<Self>() as u32,
            use_platform_adm: 0,
            apm_flags: 0,
            openh264_lib_path: std::ptr::null(),
            encode_cb: None,
            encode_userdata: std::ptr::null_mut(),
            encode_free_ud: None,
            encode_use_builtin: None,
            encode_has_custom_slots: None,
            encode_video_backend_for: None,
            encode_rate_update: None,
            dtls_in_stun: 0,
            sctp_max_burst: 0,
            send_playout_delay_set: 0,
            send_playout_delay_min_ms: 0,
            send_playout_delay_max_ms: 0,
            recv_playout_delay_set: 0,
            recv_playout_delay_min_ms: 0,
            recv_playout_delay_max_ms: 0,
            sctp_initial_cwnd_mtus: 0,
            sctp_min_cwnd_mtus: 0,
            sctp_rto_initial_ms: 0,
            sctp_rto_min_ms: 0,
            sctp_delayed_ack_max_ms: 0,
            sctp_immediate_sack_under_cwnd_mtus: 0,
            sender_transform_hold_ms: 0,
            use_nvdec: 0,
            use_nvenc: 0,
        }
    }
}

/// Options for [`reactor_webrtc_audio_track_create`]. ABI-versioned: `size`
/// must be `std::mem::size_of::<ReactorAudioTrackOptions>()`; future fields
/// are only appended, and zero is always the absent/default value.
/// Layout must match `ReactorAudioTrackOptions` in the C++ glue.
#[repr(C)]
pub struct ReactorAudioTrackOptions {
    pub size: u32,
    /// 0 = factory ADM (platform mic, or the shared synthetic pipe fed by
    /// [`reactor_webrtc_factory_push_audio_frame`]); 1 = per-track local
    /// source (feed with [`reactor_webrtc_audio_track_push_pcm`]).
    pub source: c_int,
    /// Tri-state source constraints: -1 unset (libwebrtc/APM default),
    /// 0 = forced off, 1 = forced on.
    pub echo_cancellation: c_int,
    pub noise_suppression: c_int,
    pub auto_gain_control: c_int,
    pub high_pass_filter: c_int,
}

impl Default for ReactorAudioTrackOptions {
    fn default() -> Self {
        Self {
            size: std::mem::size_of::<Self>() as u32,
            source: 0,
            echo_cancellation: -1,
            noise_suppression: -1,
            auto_gain_control: -1,
            high_pass_filter: -1,
        }
    }
}

/// A single entry in the stats snapshot delivered by
/// [`reactor_webrtc_peer_connection_get_stats`]. The `kind` field selects
/// which subset of fields is populated; all others are zero-initialised.
///
/// | `kind` | stat type |
/// |--------|-----------|
/// | `0`    | `RTCInboundRtpStreamStats` |
/// | `1`    | `RTCOutboundRtpStreamStats` |
/// | `2`    | `RTCIceCandidatePairStats` |
///
/// Field layout is explicit and padding-free — it must match the C++ struct in
/// `glue/reactor_webrtc.cpp`.
#[repr(C)]
pub struct ReactorStatEntry {
    pub kind: i32,
    pub ssrc: u32,
    /// Inbound RTP only, and 32-bit because `RTCReceivedRtpStreamStats` reports
    /// it that way. The candidate pair's own counter is 64-bit and lives in
    /// `pair_packets_received`.
    pub packets_received: u32,
    pub packets_lost: i32,
    /// Feedback the stream carried (kinds 0 and 1). Which way it points follows
    /// from the kind: on an inbound stream this endpoint sent it, on an outbound
    /// one it received it from the far end.
    pub nack_count: u32,
    /// Picture Loss Indications — see `nack_count` (kinds 0 and 1).
    pub pli_count: u32,
    /// Full Intra Refresh requests — see `nack_count` (kinds 0 and 1).
    pub fir_count: u32,
    /// ICE pair state: 0=waiting 1=in_progress 2=failed 3=succeeded 4=cancelled
    pub pair_state: i32,
    /// Media kind of an RTP stream (kinds 0 and 1): -1=unknown 0=audio 1=video
    pub stream_kind: i32,
    /// Candidate pair (kind 2): the pair ICE selected. 0/1
    pub nominated: i32,
    /// Candidate pair (kind 2). 0/1
    pub writable: i32,
    /// Local candidate of the pair: -1=unknown 0=host 1=srflx 2=prflx 3=relay
    pub local_candidate_type: i32,
    /// Transport of a relayed local candidate: -1=unknown/none 0=udp 1=tcp 2=tls
    pub local_relay_protocol: i32,
    pub frame_width: u32,
    pub frame_height: u32,
    /// kind 0
    pub frames_decoded: u32,
    /// kind 0
    pub frames_dropped: u32,
    /// kind 1
    pub frames_sent: u32,
    pub bytes_received: u64,
    pub bytes_sent: u64,
    pub priority: u64,
    /// 64-bit because libwebrtc reports these that way; narrowing them wraps
    /// silently on a long-lived connection. Send stream's count for kind 1, the
    /// pair's for kind 2.
    pub packets_sent: u64,
    pub retransmitted_packets_sent: u64,
    /// Candidate pair (kind 2) only — see `packets_received`.
    pub pair_packets_received: u64,
    /// Jitter in seconds: our own on an inbound stream (kind 0), the far end's
    /// report about us on an outbound one (kind 1).
    pub jitter: f64,
    /// total decode time in seconds (inbound RTP)
    pub total_decode_time: f64,
    /// target bitrate in bps (outbound RTP)
    pub target_bitrate: f64,
    /// Send-path round-trip time in seconds (outbound RTP), 0 if not measured.
    /// Comes from the receiver's report about us, so it stays 0 until the far
    /// end has sent one.
    pub round_trip_time: f64,
    /// cumulative round-trip time in seconds (kinds 1 and 2)
    pub total_round_trip_time: f64,
    /// fraction of the send path lost, 0..1 (kind 1)
    pub fraction_lost: f64,
    /// current round-trip time in seconds (candidate pair), 0 if not measured
    pub current_round_trip_time: f64,
    /// congestion controller's send estimate in bps (kind 2), 0 if none
    pub available_outgoing_bitrate: f64,
    /// congestion controller's receive estimate in bps (kind 2), 0 if none
    pub available_incoming_bitrate: f64,
    /// frames per second (kinds 0 and 1), 0 if not measured
    pub frames_per_second: f64,
    /// The stream's transceiver mid (kinds 0 and 1), NUL-terminated; empty
    /// when absent or too long to fit, never truncated.
    pub mid: [c_char; 32],
    /// The stream's codec mime type (kinds 0 and 1), e.g. `"video/VP9"`,
    /// NUL-terminated; empty until the stream has a codec.
    pub codec_mime_type: [c_char; 32],
    /// Inbound (kind 0): cumulative jitter buffer delay in seconds over
    /// `jitter_buffer_emitted_count` frames.
    pub jitter_buffer_delay: f64,
    /// Inbound (kind 0): cumulative jitter buffer target delay in seconds.
    pub jitter_buffer_target_delay: f64,
    /// Inbound (kind 0): cumulative jitter buffer minimum delay in seconds.
    pub jitter_buffer_minimum_delay: f64,
    /// Inbound (kind 0): frames that have left the jitter buffer.
    pub jitter_buffer_emitted_count: u64,
    /// cumulative encode time in seconds (kind 1), over `frames_encoded`
    pub total_encode_time: f64,
    /// cumulative time packets waited in the pacer, in seconds (kind 1),
    /// summed over packets rather than frames
    pub total_packet_send_delay: f64,
    /// cumulative receive-to-decoded delay in seconds (kind 0), over
    /// `frames_decoded`
    pub total_processing_delay: f64,
    /// frames encoded (kind 1)
    pub frames_encoded: u32,
    /// RTP timestamp of the timing frame, to tell one sample from the next
    pub timing_frame_rtp_timestamp: u32,
    /// 1 if the `timing_*` fields hold a timing frame (kind 0, video): the one
    /// that took longest in the last second
    pub timing_frame_present: u8,
    /// 1 if the timing frame was marked for its size
    pub timing_is_outlier: u8,
    /// 1 if the timing frame was marked by the periodic timer
    pub timing_is_timer_triggered: u8,
    /// Timing frame stamps in milliseconds, on our clock. Only differences
    /// within one side's stamps are exact. Five bytes of padding precede them.
    pub timing_capture_ms: i64,
    pub timing_encode_start_ms: i64,
    pub timing_encode_finish_ms: i64,
    pub timing_packetization_finish_ms: i64,
    pub timing_pacer_exit_ms: i64,
    pub timing_receive_start_ms: i64,
    pub timing_receive_finish_ms: i64,
    pub timing_decode_start_ms: i64,
    pub timing_decode_finish_ms: i64,
    /// Data channel (kind 3): the SCTP stream id, -1 before it is assigned.
    /// Its byte counts ride in `bytes_sent` and `bytes_received`.
    pub data_channel_id: i32,
    /// Data channel (kind 3): 0=connecting 1=open 2=closing 3=closed.
    pub data_channel_state: i32,
    /// Data channel (kind 3): messages the application sent and received,
    /// however many SCTP chunks carried each one.
    pub messages_sent: u32,
    pub messages_received: u32,
    /// Data channel (kind 3): the label, NUL-terminated; empty when it did not
    /// fit.
    pub data_channel_label: [c_char; 63],
    /// Data channel (kind 3): 1 when `data_channel_label` holds the label,
    /// which may be empty; 0 when it was absent or did not fit.
    pub data_channel_label_present: u8,
    /// Video, kinds 0 and 1: the decoder (kind 0) or encoder (kind 1)
    /// implementation libwebrtc reports, NUL-terminated; empty when absent. A
    /// name too long to fit is cut to its first 127 bytes, which can split a
    /// UTF-8 character.
    pub codec_implementation: [c_char; 128],
    /// Whether that implementation is the hardware one: -1 unknown, 0 no,
    /// 1 yes.
    pub power_efficient: i8,
    /// Inbound audio (kind 0): samples played out, per channel, cumulative.
    /// Zero for video.
    pub total_samples_received: u64,
    /// The part of `total_samples_received` the receiver made up because the
    /// real samples were lost or late, cumulative.
    pub concealed_samples: u64,
    /// The part of `concealed_samples` that was silence anyway, cumulative.
    pub silent_concealed_samples: u64,
    /// Runs of concealed samples, cumulative: a burst of loss is one event.
    pub concealment_events: u64,
}

// The other half of the layout guard in
// glue/reactor_webrtc.cpp — read the comment there. These numbers are the only
// thing standing between a field added on one side and a plausible-looking
// number read out of the wrong offset.
//
// The size alone does not catch everything: two fields of the same width
// swapped on one side only leaves it unchanged, and the symptom is one counter
// reporting another's value. So the offsets of the fields that share a width
// with their neighbours are pinned too, on both sides.
const _: () = {
    assert!(
        core::mem::size_of::<ReactorStatEntry>() == 656,
        "ReactorStatEntry changed size — update the C struct in \
         glue/reactor_webrtc.cpp and both assertions"
    );
    assert!(core::mem::align_of::<ReactorStatEntry>() == 8);
    assert!(
        core::mem::offset_of!(ReactorStatEntry, bytes_received) == 72,
        "ReactorStatEntry's 4-byte block changed size — see above"
    );
    assert!(
        core::mem::offset_of!(ReactorStatEntry, nack_count) == 16,
        "the feedback counters moved — see above"
    );
    assert!(
        core::mem::offset_of!(ReactorStatEntry, pli_count) == 20,
        "the feedback counters moved — see above"
    );
    assert!(
        core::mem::offset_of!(ReactorStatEntry, fir_count) == 24,
        "the feedback counters moved — see above"
    );
    assert!(
        core::mem::offset_of!(ReactorStatEntry, mid) == 200,
        "the stream strings moved — see above"
    );
    assert!(
        core::mem::offset_of!(ReactorStatEntry, codec_mime_type) == 232,
        "the stream strings moved — see above"
    );
    assert!(
        core::mem::offset_of!(ReactorStatEntry, jitter_buffer_delay) == 264,
        "the jitter buffer delays moved — see above"
    );
    assert!(
        core::mem::offset_of!(ReactorStatEntry, jitter_buffer_target_delay) == 272,
        "the jitter buffer delays moved — see above"
    );
    assert!(
        core::mem::offset_of!(ReactorStatEntry, jitter_buffer_minimum_delay) == 280,
        "the jitter buffer delays moved — see above"
    );
    assert!(
        core::mem::offset_of!(ReactorStatEntry, total_encode_time) == 296,
        "the per-stage totals moved — see above"
    );
    assert!(
        core::mem::offset_of!(ReactorStatEntry, frames_encoded) == 320,
        "the per-stage totals moved — see above"
    );
    assert!(
        core::mem::offset_of!(ReactorStatEntry, timing_frame_present) == 328,
        "the timing frame fields moved — see above"
    );
    assert!(
        core::mem::offset_of!(ReactorStatEntry, timing_capture_ms) == 336,
        "the timing frame stamps moved — see above"
    );
    assert!(
        core::mem::offset_of!(ReactorStatEntry, data_channel_id) == 408,
        "the data channel fields moved — see above"
    );
    assert!(
        core::mem::offset_of!(ReactorStatEntry, messages_sent) == 416,
        "the data channel counters moved — see above"
    );
    assert!(
        core::mem::offset_of!(ReactorStatEntry, data_channel_label) == 424,
        "the data channel label moved — see above"
    );
    assert!(
        core::mem::offset_of!(ReactorStatEntry, codec_implementation) == 488,
        "the codec implementation moved — see above"
    );
    assert!(
        core::mem::offset_of!(ReactorStatEntry, power_efficient) == 616,
        "the power-efficient flag moved — see above"
    );
    assert!(
        core::mem::offset_of!(ReactorStatEntry, total_samples_received) == 624,
        "the audio sample counters moved — see above"
    );
    assert!(
        core::mem::offset_of!(ReactorStatEntry, concealed_samples) == 632,
        "the audio sample counters moved — see above"
    );
    assert!(
        core::mem::offset_of!(ReactorStatEntry, silent_concealed_samples) == 640,
        "the audio sample counters moved — see above"
    );
    assert!(
        core::mem::offset_of!(ReactorStatEntry, concealment_events) == 648,
        "the audio sample counters moved — see above"
    );
};

/// The SCTP association's metrics, as dcsctp tracks them. Mirrors the C struct
/// in `glue/reactor_webrtc.cpp`, read by
/// `reactor_webrtc_peer_connection_sctp_metrics`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct ReactorSctpMetrics {
    pub tx_packets: u64,
    pub tx_messages: u64,
    /// Packets that carried a retransmitted chunk.
    pub rtx_packets: u64,
    /// Retransmitted payload and chunk headers.
    pub rtx_bytes: u64,
    pub rx_packets: u64,
    pub rx_messages: u64,
    /// The congestion window.
    pub cwnd_bytes: u64,
    /// Chunks in flight, not yet acknowledged.
    pub unack_data: u64,
    /// The smoothed round trip time.
    pub srtt_ms: i32,
    /// The peer's last announced receive window.
    pub peer_rwnd_bytes: u32,
    /// 1 when both ends negotiated message interleaving.
    pub uses_message_interleaving: u8,
}

const _: () = assert!(
    core::mem::size_of::<ReactorSctpMetrics>() == 80,
    "ReactorSctpMetrics changed size — update the C struct in \
     glue/reactor_webrtc.cpp and both assertions"
);

/// PeerConnectionObserver callbacks, forwarded from the C++ glue. Every field
/// is optional (`None` = a null function pointer on the C side). `userdata` is
/// passed back verbatim to each callback. State arguments are the integer value
/// of the corresponding WebRTC enum.
///
/// Callbacks fire on WebRTC's signaling thread — handlers must be thread-safe
/// and must not block it.
#[repr(C)]
pub struct PeerConnectionCallbacks {
    pub userdata: *mut c_void,
    pub on_signaling_change: Option<extern "C" fn(userdata: *mut c_void, state: c_int)>,
    pub on_connection_change: Option<extern "C" fn(userdata: *mut c_void, state: c_int)>,
    pub on_ice_gathering_change: Option<extern "C" fn(userdata: *mut c_void, state: c_int)>,
    pub on_ice_candidate: Option<
        extern "C" fn(
            userdata: *mut c_void,
            sdp_mid: *const c_char,
            sdp_mline_index: c_int,
            candidate: *const c_char,
        ),
    >,
    pub on_data_channel:
        Option<extern "C" fn(userdata: *mut c_void, data_channel: *mut DataChannel)>,
    pub on_renegotiation_needed: Option<extern "C" fn(userdata: *mut c_void)>,
    /// A remote track was added. `track` is an owned handle the receiver must
    /// free with [`reactor_webrtc_media_stream_track_destroy`].
    pub on_track: Option<extern "C" fn(userdata: *mut c_void, track: *mut MediaStreamTrack)>,
}

/// A single ICE (STUN/TURN) server.
///
/// `urls` points to an array of `urls_len` NUL-terminated C strings that share
/// the credentials in this entry. `username` and `password` may be null, which
/// the glue reads as an empty credential. libwebrtc rejects a `turn:`/`turns:`
/// URL whose username or password is empty.
///
/// Every pointer is borrowed for the duration of the
/// [`reactor_webrtc_peer_connection_create`] call. The glue copies what it
/// needs, so the caller may free the strings once the call returns.
/// Layout must match `ReactorIceServer` in the glue.
#[repr(C)]
pub struct ReactorIceServer {
    pub urls: *const *const c_char,
    pub urls_len: usize,
    pub username: *const c_char,
    pub password: *const c_char,
}

/// Peer-connection configuration.
///
/// `servers` points to an array of `servers_len` entries. Each entry keeps its
/// own credentials, so several TURN servers with different credentials stay
/// distinct.
///
/// Both policy fields use an explicit integer encoding that neither side
/// derives from an enum declaration order:
///
/// | `ice_transport_type` | allowed candidates |
/// |----------------------|--------------------|
/// | `0`                  | all types          |
/// | `1`                  | relay only         |
/// | `2`                  | everything but host |
/// | `3`                  | none               |
///
/// | `continual_gathering_policy` | behaviour |
/// |------------------------------|-----------|
/// | `0`                          | gather once |
/// | `1`                          | gather continually |
///
/// An unknown value falls back to `0`. Layout must match `ReactorRtcConfig`
/// in the glue.
///
/// | `bundle_policy` | behaviour |
/// |-----------------|-----------|
/// | `0`             | balanced (default) |
/// | `1`             | max-bundle — all m-sections share one transport |
/// | `2`             | max-compat |
///
/// | `tcp_candidate_policy` | behaviour |
/// |------------------------|-----------|
/// | `0`                    | TCP ICE candidates disabled (default) |
/// | `1`                    | TCP ICE candidates enabled |
///
/// | `sctp_snap` | behaviour |
/// |-------------|-----------|
/// | `0`         | SCTP negotiated on the wire, as usual (default) |
/// | `1`         | SCTP INIT parameters carried in the SDP (SNAP) |
#[repr(C)]
pub struct ReactorRtcConfig {
    pub servers: *const ReactorIceServer,
    pub servers_len: usize,
    pub ice_transport_type: c_int,
    pub continual_gathering_policy: c_int,
    /// UDP port range lower bound. `0` means "not specified" (libwebrtc default).
    pub min_port: c_int,
    /// UDP port range upper bound. `0` means "not specified" (libwebrtc default).
    pub max_port: c_int,
    /// Bundle policy. 0 = balanced, 1 = max-bundle, 2 = max-compat.
    pub bundle_policy: c_int,
    /// ICE connection-receiving timeout in ms. `<=0` keeps the libwebrtc default.
    pub ice_connection_receiving_timeout_ms: c_int,
    /// ICE check interval on well-connected paths in ms. `<=0` keeps the default.
    pub ice_check_interval_strong_connectivity_ms: c_int,
    /// TCP candidate policy. 0 = disabled (default), 1 = enabled.
    pub tcp_candidate_policy: c_int,
    /// SCTP negotiation acceleration (SNAP, `draft-hancke-tsvwg-snap`):
    /// nonzero puts the SCTP INIT parameters in the SDP. 0 = off (libwebrtc
    /// default).
    pub sctp_snap: c_int,
    /// Certificate check for TURN over TLS (`turns:` URLs). libwebrtc first
    /// checks the server chain against the roots compiled into it
    /// (`rtc_base/ssl_roots.h`). When that fails, it calls `tls_verify` on its
    /// network thread with the chain its TLS stack built from the server's
    /// certificates, as DER: `certs[i]` holds `lens[i]` bytes, leaf first. It
    /// can call it more than once in one handshake. Nonzero accepts the chain.
    /// libwebrtc checks the host name itself afterwards. `None` keeps the
    /// built-in roots only.
    pub tls_verify: Option<
        extern "C" fn(
            userdata: *mut c_void,
            certs: *const *const u8,
            lens: *const usize,
            count: usize,
        ) -> c_int,
    >,
    /// Releases `tls_userdata`. The glue owns `tls_userdata` and calls this
    /// exactly once: when libwebrtc drops the verifier, or before
    /// [`reactor_webrtc_peer_connection_create`] returns when no verifier was
    /// built.
    pub tls_release: Option<extern "C" fn(userdata: *mut c_void)>,
    pub tls_userdata: *mut c_void,
}

/// Opaque handle to the codec backends of the standalone video codecs, from
/// [`reactor_webrtc_codec_context_create`].
#[repr(C)]
pub struct CodecContext {
    _private: [u8; 0],
}
/// Opaque standalone video encoder, from [`reactor_webrtc_video_encoder_create`].
#[repr(C)]
pub struct StandaloneVideoEncoder {
    _private: [u8; 0],
}
/// Opaque standalone video decoder, from [`reactor_webrtc_video_decoder_create`].
#[repr(C)]
pub struct StandaloneVideoDecoder {
    _private: [u8; 0],
}

/// One codec backend, as [`reactor_webrtc_codec_context_capabilities`] lists
/// it. Layout must match `ReactorCodecSupport` in the glue.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ReactorCodecSupport {
    /// 0 = encode, 1 = decode.
    pub direction: i32,
    /// `webrtc::VideoCodecType`: VP8=1, VP9=2, AV1=3, H264=4, H265=5.
    pub codec: i32,
    /// 1 when the backend is hardware.
    pub hardware: i32,
    /// The backend's name, NUL-terminated.
    pub implementation: [c_char; 64],
}

/// `backend` of [`ReactorVideoEncoderConfig`] and
/// [`reactor_webrtc_video_decoder_create`]: hardware first, software after.
pub const CODEC_BACKEND_AUTO: c_int = 0;
/// Hardware backends only.
pub const CODEC_BACKEND_HARDWARE: c_int = 1;
/// Software backends only.
pub const CODEC_BACKEND_SOFTWARE: c_int = 2;

/// Settings for [`reactor_webrtc_video_encoder_create`]. `size` must be
/// `size_of::<ReactorVideoEncoderConfig>()`. Layout must match
/// `ReactorVideoEncoderConfig` in the glue.
#[repr(C)]
pub struct ReactorVideoEncoderConfig {
    pub size: u32,
    /// `webrtc::VideoCodecType`, as in [`ReactorCodecSupport::codec`].
    pub codec: i32,
    pub width: i32,
    pub height: i32,
    pub bitrate_bps: u32,
    pub framerate: f64,
    /// One of the `CODEC_BACKEND_*` values.
    pub backend: i32,
}

/// The output of [`reactor_webrtc_video_encoder_encode`]. `data` points into
/// the encoder and stays valid until its next call. Layout must match
/// `ReactorCodecEncodedFrame` in the glue.
#[repr(C)]
pub struct ReactorCodecEncodedFrame {
    pub data: *const u8,
    pub len: usize,
    pub is_key_frame: i32,
    pub width: i32,
    pub height: i32,
}

// The other half of the static_asserts next to these structs in the glue.
const _: () = {
    assert!(core::mem::size_of::<ReactorCodecSupport>() == 76);
    assert!(core::mem::size_of::<ReactorVideoEncoderConfig>() == 40);
    assert!(core::mem::offset_of!(ReactorVideoEncoderConfig, framerate) == 24);
};
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(core::mem::size_of::<ReactorCodecEncodedFrame>() == 32);
};

/// `pixel_format` for raw video frames: `width * height * 4` bytes, B,G,R,A in
/// memory.
pub const PIXEL_FORMAT_BGRA: c_int = 0;
/// `pixel_format` for raw video frames: `width * height * 3` bytes, R,G,B in
/// memory.
pub const PIXEL_FORMAT_RGB24: c_int = 1;

extern "C" {
    /// ABI version of this native build. The safe crate asserts compatibility.
    pub fn reactor_webrtc_abi_version() -> u32;

    /// Link/run self-test: builds the builtin audio+video encoder factories and
    /// writes a comma-separated, NUL-terminated list of supported codec names
    /// into `out` (capped at `cap`); returns the total codec count. A non-zero
    /// return proves real libwebrtc code linked and executed. (M1 scaffold —
    /// will be removed once the full object surface lands.)
    pub fn reactor_webrtc_selftest(out: *mut c_char, cap: c_int) -> c_int;

    // ── Factory ──────────────────────────────────────────────────────────────
    /// The single factory-create entry point (options-based, ABI-versioned).
    /// Always installs the composite video codec factory pair:
    /// custom-slot routing → OpenH264 → Apple VideoToolbox → builtin.
    /// On failure returns null and writes a reason into `err` (NUL-terminated,
    /// truncated to `err_cap`); both `err`/`err_cap` may be null/0 to ignore.
    pub fn reactor_webrtc_factory_create(
        opts: *const ReactorFactoryOptions,
        err: *mut c_char,
        err_cap: c_int,
    ) -> *mut PeerConnectionFactory;
    pub fn reactor_webrtc_factory_destroy(factory: *mut PeerConnectionFactory);

    /// Create a peer connection. `config` carries the ICE servers and policies
    /// (may be null for the defaults). `callbacks` may be null. Returns null on
    /// failure, and then writes libwebrtc's reason into `err` as a
    /// NUL-terminated string truncated to `err_cap` bytes. `err` may be null.
    pub fn reactor_webrtc_peer_connection_create(
        factory: *mut PeerConnectionFactory,
        config: *const ReactorRtcConfig,
        callbacks: *const PeerConnectionCallbacks,
        err: *mut c_char,
        err_cap: c_int,
    ) -> *mut PeerConnection;
    pub fn reactor_webrtc_peer_connection_destroy(pc: *mut PeerConnection);

    /// Set aggregate bitrate limits. Pass `-1` for any field to keep the
    /// libwebrtc default. All values are bits per second.
    /// Returns 0 on success, -1 on error (reason written into `err`/`err_cap`).
    pub fn reactor_webrtc_peer_connection_set_bitrate(
        pc: *mut PeerConnection,
        min_bps: c_int,
        start_bps: c_int,
        max_bps: c_int,
        err: *mut c_char,
        err_cap: c_int,
    ) -> c_int;

    /// Create an SDP offer. Exactly one callback fires asynchronously on the
    /// signaling thread: `on_success(userdata, type, sdp)` or
    /// `on_error(userdata, message)`. The C strings are valid only for the
    /// duration of the call.
    pub fn reactor_webrtc_peer_connection_create_offer(
        pc: *mut PeerConnection,
        userdata: *mut c_void,
        on_success: extern "C" fn(userdata: *mut c_void, ty: *const c_char, sdp: *const c_char),
        on_error: extern "C" fn(userdata: *mut c_void, message: *const c_char),
    );
    /// Create an SDP answer (the signaling state must hold a remote offer).
    /// Same callback contract as [`reactor_webrtc_peer_connection_create_offer`].
    pub fn reactor_webrtc_peer_connection_create_answer(
        pc: *mut PeerConnection,
        userdata: *mut c_void,
        on_success: extern "C" fn(userdata: *mut c_void, ty: *const c_char, sdp: *const c_char),
        on_error: extern "C" fn(userdata: *mut c_void, message: *const c_char),
    );

    /// Apply `(type, sdp)` as the local description. `on_complete` fires once
    /// (asynchronously) with a null `error` on success, or a message on failure.
    pub fn reactor_webrtc_peer_connection_set_local_description(
        pc: *mut PeerConnection,
        ty: *const c_char,
        sdp: *const c_char,
        userdata: *mut c_void,
        on_complete: extern "C" fn(userdata: *mut c_void, error: *const c_char),
    );
    /// Apply `(type, sdp)` as the remote description. Same contract as
    /// [`reactor_webrtc_peer_connection_set_local_description`].
    pub fn reactor_webrtc_peer_connection_set_remote_description(
        pc: *mut PeerConnection,
        ty: *const c_char,
        sdp: *const c_char,
        userdata: *mut c_void,
        on_complete: extern "C" fn(userdata: *mut c_void, error: *const c_char),
    );
    /// Add a remote ICE candidate (typically from the peer's `on_ice_candidate`).
    pub fn reactor_webrtc_peer_connection_add_ice_candidate(
        pc: *mut PeerConnection,
        sdp_mid: *const c_char,
        sdp_mline_index: c_int,
        candidate: *const c_char,
        userdata: *mut c_void,
        on_complete: extern "C" fn(userdata: *mut c_void, error: *const c_char),
    );

    /// Create an SDP-negotiated data channel. Returns an opaque handle (which
    /// must be freed with [`reactor_webrtc_data_channel_destroy`]) or null.
    pub fn reactor_webrtc_peer_connection_create_data_channel(
        pc: *mut PeerConnection,
        label: *const c_char,
    ) -> *mut DataChannel;
    /// Send bytes over a data channel. Returns 1 on success, 0 on failure.
    pub fn reactor_webrtc_data_channel_send(
        data_channel: *mut DataChannel,
        data: *const u8,
        len: usize,
        binary: c_int,
    ) -> c_int;
    /// Register data-channel callbacks. `on_message` fires per received message
    /// (`data` valid only during the call). `on_state_change(userdata, state)`
    /// fires on all transitions: 0=Connecting 1=Open 2=Closing 3=Closed.
    /// `on_buffered_amount_low` fires when buffered_amount drops at or below the
    /// threshold set by `reactor_webrtc_data_channel_set_low_threshold`. Any
    /// pointer may be null. Replaces any previously registered observer.
    /// `on_network_thread` nonzero runs the callbacks on the network thread,
    /// where the events happen; 0 runs them on the signaling thread, as
    /// libwebrtc does by default.
    pub fn reactor_webrtc_data_channel_register_observer(
        data_channel: *mut DataChannel,
        userdata: *mut c_void,
        on_message: extern "C" fn(
            userdata: *mut c_void,
            data: *const u8,
            len: usize,
            binary: c_int,
        ),
        on_state_change: extern "C" fn(userdata: *mut c_void, state: c_int),
        on_buffered_amount_low: extern "C" fn(userdata: *mut c_void),
        on_network_thread: c_int,
    );
    /// Send, then read the buffered amount, in one trip to the network
    /// thread. Returns 1 on success, 0 on failure; `buffered_after` (may be
    /// null) receives the amount after the send either way.
    pub fn reactor_webrtc_data_channel_send_measured(
        data_channel: *mut DataChannel,
        data: *const u8,
        len: usize,
        binary: c_int,
        buffered_after: *mut u64,
    ) -> c_int;
    /// Number of bytes currently queued for sending on the data channel.
    pub fn reactor_webrtc_data_channel_buffered_amount(data_channel: *mut DataChannel) -> u64;
    /// Copy the channel's label into `out` (NUL-terminated, capped at `cap`).
    /// Returns the label length or -1 on error.
    pub fn reactor_webrtc_data_channel_label(
        data_channel: *mut DataChannel,
        out: *mut c_char,
        cap: c_int,
    ) -> c_int;
    /// Current channel state: 0=Connecting 1=Open 2=Closing 3=Closed.
    pub fn reactor_webrtc_data_channel_state(data_channel: *mut DataChannel) -> c_int;
    /// 1 when the channel delivers in order, 0 otherwise (or on error).
    pub fn reactor_webrtc_data_channel_ordered(data_channel: *mut DataChannel) -> c_int;
    /// 1 when the channel retransmits until delivery (no maxRetransmits and
    /// no maxPacketLifeTime), 0 otherwise (or on error).
    pub fn reactor_webrtc_data_channel_reliable(data_channel: *mut DataChannel) -> c_int;
    /// Start closing the channel (DataChannelInterface::Close). Data already
    /// handed to libwebrtc is still sent first.
    pub fn reactor_webrtc_data_channel_close(data_channel: *mut DataChannel);
    /// Set the buffered-amount-low threshold (bytes). The
    /// `on_buffered_amount_low` callback fires when `buffered_amount` drops to
    /// this value or below after a send.
    pub fn reactor_webrtc_data_channel_set_low_threshold(
        data_channel: *mut DataChannel,
        threshold: u64,
    );
    /// Release a data channel handle.
    pub fn reactor_webrtc_data_channel_destroy(data_channel: *mut DataChannel);

    // ── Video tracks ─────────────────────────────────────────────────────────
    /// Create a local video track backed by a push-able source. Returns an
    /// owned [`MediaStreamTrack`] handle (free with
    /// [`reactor_webrtc_media_stream_track_destroy`]) or null.
    pub fn reactor_webrtc_video_track_create(
        factory: *mut PeerConnectionFactory,
        id: *const c_char,
    ) -> *mut MediaStreamTrack;
    /// Returns the current monotonic clock in microseconds (on Apple platforms,
    /// counted from the process's first reading) — the same epoch
    /// used by `VideoFrame::set_timestamp_us` and `EncodedImage::CaptureTime`.
    pub fn reactor_webrtc_time_micros() -> i64;
    /// Push a BGRA frame (`width * height * 4` bytes) into a local video track's
    /// source; converted to I420 and timestamped internally.
    pub fn reactor_webrtc_video_track_push_frame(
        track: *mut MediaStreamTrack,
        bgra: *const u8,
        width: c_int,
        height: c_int,
    );
    /// Like `reactor_webrtc_video_track_push_frame` but uses a caller-supplied
    /// capture timestamp (microseconds, same epoch as `reactor_webrtc_time_micros`).
    pub fn reactor_webrtc_video_track_push_frame_ts(
        track: *mut MediaStreamTrack,
        bgra: *const u8,
        width: c_int,
        height: c_int,
        capture_time_us: i64,
    );
    /// Push a frame of `pixel_format` ([`PIXEL_FORMAT_BGRA`],
    /// `width * height * 4` bytes, or [`PIXEL_FORMAT_RGB24`],
    /// `width * height * 3` bytes, R,G,B in memory) into a local video track's
    /// source, with a
    /// caller-supplied capture timestamp (microseconds, same epoch as
    /// `reactor_webrtc_time_micros`). Converted to I420 internally; an unknown
    /// format pushes nothing.
    pub fn reactor_webrtc_video_track_push_frame_format_ts(
        track: *mut MediaStreamTrack,
        pixels: *const u8,
        width: c_int,
        height: c_int,
        capture_time_us: i64,
        pixel_format: c_int,
    );
    /// Add a local audio or video track to the peer connection (creates a
    /// sendrecv transceiver). Returns 1 on success, 0 on failure.
    pub fn reactor_webrtc_peer_connection_add_track(
        pc: *mut PeerConnection,
        track: *mut MediaStreamTrack,
    ) -> c_int;
    /// Attach a frame sink to a (received) video track. `on_frame(userdata,
    /// bgra, width, height, ssrc, rtp_timestamp)` fires per decoded frame (BGRA,
    /// `width*height*4` bytes, valid only during the call) until the track is
    /// destroyed. `ssrc` and `rtp_timestamp` are the ones the receive transform
    /// saw for it; `ssrc` is 0 when the frame carries no packet information.
    /// `convert_ns` is how long the sink took, in nanoseconds, from libwebrtc
    /// handing it the frame to this call, its conversion to BGRA included.
    pub fn reactor_webrtc_video_track_add_sink(
        track: *mut MediaStreamTrack,
        userdata: *mut c_void,
        on_frame: extern "C" fn(
            userdata: *mut c_void,
            bgra: *const u8,
            width: c_int,
            height: c_int,
            ssrc: u32,
            rtp_timestamp: u32,
            convert_ns: i64,
        ),
    );
    /// [`reactor_webrtc_video_track_add_sink`] with each frame's pixels in
    /// `pixel_format`: [`PIXEL_FORMAT_BGRA`] (`width*height*4` bytes) or
    /// [`PIXEL_FORMAT_RGB24`] (`width*height*3` bytes, R,G,B in memory).
    /// `convert_ns` includes the conversion to that format.
    pub fn reactor_webrtc_video_track_add_sink_format(
        track: *mut MediaStreamTrack,
        userdata: *mut c_void,
        on_frame: extern "C" fn(
            userdata: *mut c_void,
            pixels: *const u8,
            width: c_int,
            height: c_int,
            ssrc: u32,
            rtp_timestamp: u32,
            convert_ns: i64,
        ),
        pixel_format: c_int,
    );
    /// Kind of a track handle: 0 = audio, 1 = video, -1 = unknown.
    pub fn reactor_webrtc_media_stream_track_kind(track: *mut MediaStreamTrack) -> c_int;

    // ── Transceivers ─────────────────────────────────────────────────────────
    /// Add a transceiver of `media_kind` (0=audio, 1=video) with `direction`
    /// (0=sendrecv, 1=sendonly, 2=recvonly, 3=inactive). Returns an owned
    /// [`RtpTransceiver`] handle (free with [`reactor_webrtc_rtp_transceiver_destroy`]).
    pub fn reactor_webrtc_peer_connection_add_transceiver(
        pc: *mut PeerConnection,
        media_kind: c_int,
        direction: c_int,
    ) -> *mut RtpTransceiver;
    /// Number of transceivers on the peer connection (post-negotiation this
    /// includes ones auto-created from the remote description).
    pub fn reactor_webrtc_peer_connection_transceiver_count(pc: *mut PeerConnection) -> c_int;
    /// Owned handle to the transceiver at `index` (free with
    /// [`reactor_webrtc_rtp_transceiver_destroy`]), or null if out of range.
    pub fn reactor_webrtc_peer_connection_get_transceiver(
        pc: *mut PeerConnection,
        index: c_int,
    ) -> *mut RtpTransceiver;
    /// Media kind of a transceiver: 0 = audio, 1 = video, -1 = unknown.
    pub fn reactor_webrtc_rtp_transceiver_media_kind(transceiver: *mut RtpTransceiver) -> c_int;
    /// Write the transceiver's mid into `out` (capped at `cap`); returns the mid
    /// length, or -1 if there is no mid yet (before set_local_description).
    pub fn reactor_webrtc_rtp_transceiver_mid(
        transceiver: *mut RtpTransceiver,
        out: *mut c_char,
        cap: c_int,
    ) -> c_int;
    /// Attach (or clear, with null) a local track on the transceiver's sender.
    /// Returns 1 on success, 0 on failure.
    pub fn reactor_webrtc_rtp_transceiver_set_track(
        transceiver: *mut RtpTransceiver,
        track: *mut MediaStreamTrack,
    ) -> c_int;
    /// Set the transceiver's direction (0=sendrecv, 1=sendonly, 2=recvonly, 3=inactive).
    /// Returns 1 on success, 0 on failure.
    pub fn reactor_webrtc_rtp_transceiver_set_direction(
        transceiver: *mut RtpTransceiver,
        direction: c_int,
    ) -> c_int;
    /// Reorder a video transceiver's codec preferences: entries in
    /// `codec_names` (libwebrtc codec names such as `"VP8"`/`"VP9"`/`"AV1"`/
    /// `"H264"`/`"H265"`, most preferred first) sort ahead of every other
    /// codec, which keeps its original relative order. Nothing is dropped.
    /// Takes effect on the next create_offer()/create_answer() for this
    /// transceiver. Returns 1 on success, 0 on failure (not a video
    /// transceiver, or libwebrtc rejected the result).
    pub fn reactor_webrtc_rtp_transceiver_set_video_codec_preferences(
        transceiver: *mut RtpTransceiver,
        codec_names: *const *const c_char,
        codecs_len: c_int,
    ) -> c_int;
    /// Make this transceiver's sender actually encode with the codec
    /// [`reactor_webrtc_rtp_transceiver_set_video_codec_preferences`] put
    /// first, instead of whatever it would otherwise pick (e.g. the remote
    /// offer's own codec order). `set_video_codec_preferences` only controls
    /// SDP negotiation — it does not by itself change which negotiated codec
    /// an existing sender encodes with. Call this only after negotiation has
    /// completed (`set_local_description`), once the sender's parameters
    /// reflect the negotiated codec list. Returns 1 on success, 0 on failure
    /// (no sender, no negotiated codecs yet, or libwebrtc rejected it).
    pub fn reactor_webrtc_rtp_transceiver_lock_negotiated_send_codec(
        transceiver: *mut RtpTransceiver,
    ) -> c_int;
    /// Set this transceiver's **per-sender** bitrate bounds, on `encodings[0]`.
    ///
    /// This is not the same ceiling as
    /// [`reactor_webrtc_peer_connection_set_bitrate`]: that one bounds the
    /// aggregate congestion-control estimate for the connection, this one bounds
    /// one stream's share of it. They are conjunctive — the lower wins — and
    /// without this call the stream's ceiling is libwebrtc's resolution-keyed
    /// default (2500 kbps for anything above 960x540).
    ///
    /// Pass `-1` for either bound to leave it unset. Returns 0 on success, -1 on
    /// error, with the message written into `err`.
    pub fn reactor_webrtc_rtp_transceiver_set_send_bitrate(
        transceiver: *mut RtpTransceiver,
        min_bps: c_int,
        max_bps: c_int,
        err: *mut c_char,
        err_cap: c_int,
    ) -> c_int;
    /// Identity of the transceiver itself, as an opaque value — **not** an owning
    /// handle. Stable for the transceiver's life, unlike the handle pointer, which
    /// is a fresh allocation per `transceivers()` call. Usable as a key before any
    /// track is attached and before a mid is assigned.
    pub fn reactor_webrtc_rtp_transceiver_id(transceiver: *mut RtpTransceiver) -> usize;
    /// Identity of the track on this transceiver's sender, as an opaque value —
    /// **not** an owning handle. The value is only ever compared, never
    /// dereferenced or released, and no reference is taken. Returns 0 when the
    /// sender has no track.
    ///
    /// Two Rust wrappers around the same native track share this value, which is
    /// what makes it usable as a key for finding the wrapper's own state.
    pub fn reactor_webrtc_rtp_transceiver_sender_track_id(
        transceiver: *mut RtpTransceiver,
    ) -> usize;
    /// Identity of the track this transceiver's receiver delivers, on the same
    /// non-owning terms as [`reactor_webrtc_rtp_transceiver_sender_track_id`].
    /// Available once the remote description has been applied.
    pub fn reactor_webrtc_rtp_transceiver_receiver_track_id(
        transceiver: *mut RtpTransceiver,
    ) -> usize;
    /// Release a transceiver handle.
    pub fn reactor_webrtc_rtp_transceiver_destroy(transceiver: *mut RtpTransceiver);

    // ── Encoded-frame transform (codec bypass / forward) ─────────────────────
    /// Create an encoded-frame transformer. `on_frame(userdata, frame)` fires
    /// per encoded frame; it returns 0 to emit the frame downstream (after any
    /// [`reactor_webrtc_encoded_frame_set_data`]) or non-zero to drop it
    /// (receive: bypasses the decoder; send: nothing is sent). Returns an owned
    /// handle (free with [`reactor_webrtc_frame_transformer_destroy`]) or null.
    pub fn reactor_webrtc_frame_transformer_create(
        on_frame: extern "C" fn(userdata: *mut c_void, frame: *const ReactorEncodedFrame) -> c_int,
        userdata: *mut c_void,
        free_userdata: extern "C" fn(userdata: *mut c_void),
    ) -> *mut FrameTransformer;
    /// Replace the encoded payload of the frame currently in the callback
    /// (copies). `frame` is [`ReactorEncodedFrame::frame`].
    pub fn reactor_webrtc_encoded_frame_set_data(frame: *mut c_void, data: *const u8, len: usize);
    /// The current payload of the frame in the callback, reflecting any earlier
    /// [`reactor_webrtc_encoded_frame_set_data`]. Valid until the next `set_data`
    /// or the end of the callback.
    pub fn reactor_webrtc_encoded_frame_data(frame: *mut c_void, len: *mut usize) -> *const u8;
    /// Attach the transformer to the transceiver's **sender** (encoder →
    /// packetizer). Returns 1 on success, 0 on failure.
    pub fn reactor_webrtc_rtp_transceiver_set_sender_transform(
        transceiver: *mut RtpTransceiver,
        transformer: *mut FrameTransformer,
    ) -> c_int;
    /// Floor for the transceiver's receive jitter buffer, in seconds (clamped
    /// by libwebrtc to 0..10 s); `has_delay` 0 restores the default. May be
    /// called before the stream exists. Returns 1 on success, 0 on failure.
    pub fn reactor_webrtc_rtp_transceiver_set_jitter_buffer_minimum_delay(
        transceiver: *mut RtpTransceiver,
        has_delay: c_int,
        delay_seconds: f64,
    ) -> c_int;
    /// Attach the transformer to the transceiver's **receiver** (depacketizer →
    /// decoder). Returns 1 on success, 0 on failure.
    pub fn reactor_webrtc_rtp_transceiver_set_receiver_transform(
        transceiver: *mut RtpTransceiver,
        transformer: *mut FrameTransformer,
    ) -> c_int;
    /// Release a transformer handle (the sender/receiver keep their own ref).
    pub fn reactor_webrtc_frame_transformer_destroy(transformer: *mut FrameTransformer);
    /// Identity of the native track behind this handle, as an opaque value —
    /// **not** an owning handle, on the same terms as
    /// [`reactor_webrtc_rtp_transceiver_sender_track_id`], whose value this is
    /// comparable with. Returns 0 for a handle with no track.
    pub fn reactor_webrtc_media_stream_track_id(track: *mut MediaStreamTrack) -> usize;
    /// Destroy a track handle (detaches any sink, releases the track + source).
    pub fn reactor_webrtc_media_stream_track_destroy(track: *mut MediaStreamTrack);

    // ── Audio tracks ─────────────────────────────────────────────────────────
    /// Create a local audio track per `opts` (required; null returns null).
    /// `source = 0` sources from the factory's ADM (push PCM with
    /// [`reactor_webrtc_factory_push_audio_frame`]); `source = 1` creates a
    /// per-track local source (push with [`reactor_webrtc_audio_track_push_pcm`],
    /// independent audio per track). Returns an owned [`MediaStreamTrack`]
    /// handle or null.
    pub fn reactor_webrtc_audio_track_create(
        factory: *mut PeerConnectionFactory,
        id: *const c_char,
        opts: *const ReactorAudioTrackOptions,
    ) -> *mut MediaStreamTrack;
    /// Push interleaved i16 PCM directly to a track created with
    /// `source = 1` (a per-track local source). No-op for tracks backed by the
    /// factory ADM. `samples_per_channel` is the frame count (e.g. 480 for
    /// 10ms @ 48kHz).
    pub fn reactor_webrtc_audio_track_push_pcm(
        track: *mut MediaStreamTrack,
        pcm: *const i16,
        samples_per_channel: c_int,
        sample_rate: c_int,
        channels: c_int,
    );
    /// Like [`reactor_webrtc_audio_track_push_pcm`] but stamps the frame with a
    /// caller-supplied absolute capture time (milliseconds, same epoch as
    /// [`reactor_webrtc_time_micros`]), which reaches the encoder and lets the
    /// receiver line this audio up with video captured at the same instant.
    /// `0` leaves the capture time unknown.
    pub fn reactor_webrtc_audio_track_push_pcm_ts(
        track: *mut MediaStreamTrack,
        pcm: *const i16,
        samples_per_channel: c_int,
        sample_rate: c_int,
        channels: c_int,
        capture_time_ms: i64,
    );
    /// Deliver interleaved i16 PCM to the factory's ADM (shared by all local
    /// audio tracks). `samples_per_channel` is the frame count (e.g. 480 for
    /// 10ms @ 48kHz).
    pub fn reactor_webrtc_factory_push_audio_frame(
        factory: *mut PeerConnectionFactory,
        pcm: *const i16,
        samples_per_channel: c_int,
        sample_rate: c_int,
        channels: c_int,
    );
    /// Attach a sink to a (received) audio track. `on_audio(userdata, pcm,
    /// sample_rate, channels, frames)` fires per 10ms block — `pcm` is
    /// interleaved i16 (`frames*channels` samples, valid only during the call)
    /// — until the track is destroyed. A remote track's blocks start with its
    /// receiver's first RTP packet; from then on every block fires, all-zero
    /// ones included, while its packets reach playout. A remote that stops
    /// sending gives about 1 s of blocks after its last packet, then only
    /// blocks with signal.
    pub fn reactor_webrtc_audio_track_add_sink(
        track: *mut MediaStreamTrack,
        userdata: *mut c_void,
        on_audio: extern "C" fn(
            userdata: *mut c_void,
            pcm: *const i16,
            sample_rate: c_int,
            channels: c_int,
            frames: c_int,
        ),
    );

    // ── Audio Device Module ───────────────────────────────────────────────────
    /// Enable/disable the synthetic ADM's playout pump (no-op for the platform
    /// ADM). Disable to stay fully silent in send-only / headless scenarios.
    pub fn reactor_webrtc_factory_set_adm_playout_enabled(
        factory: *mut PeerConnectionFactory,
        enabled: c_int,
    );

    // ── Stats ────────────────────────────────────────────────────────────────
    /// Request a stats snapshot from the peer connection. `callback` fires
    /// exactly once on the WebRTC signaling thread with a pointer to a
    /// temporary `ReactorStatEntry` array (valid only for the duration of
    /// the call) and its element count. `count` is 0 when the PC is
    /// unavailable. The native call is non-blocking; the safe crate drives
    /// the blocking wait via a one-shot channel.
    pub fn reactor_webrtc_peer_connection_get_stats(
        pc: *mut PeerConnection,
        userdata: *mut c_void,
        callback: extern "C" fn(
            userdata: *mut c_void,
            entries: *const ReactorStatEntry,
            count: c_int,
        ),
    );

    /// Read the SCTP association's metrics on the network thread. `callback`
    /// fires exactly once, on that thread: with the metrics and 1, or with
    /// null and 0 when there are none (no data channel has created the
    /// association yet). Never blocks the caller; the safe crate bounds the
    /// wait.
    pub fn reactor_webrtc_peer_connection_sctp_metrics(
        pc: *mut PeerConnection,
        userdata: *mut c_void,
        callback: extern "C" fn(
            userdata: *mut c_void,
            metrics: *const ReactorSctpMetrics,
            ok: c_int,
        ),
    );

    // ── Standalone video codecs ──────────────────────────────────────────────
    /// Collect the codec backends this process can run: for H264 VideoToolbox
    /// on Apple and OpenH264 from `openh264_lib_path` when it is not null; for
    /// VP8, VP9 and AV1 libwebrtc's builtin software codecs. With `use_nvdec`
    /// nonzero, NVDEC on the first visible NVIDIA GPU is the hardware decoder
    /// of each of these codecs that GPU decodes (Linux); with `use_nvenc`
    /// nonzero, NVENC on it is the hardware encoder of each of H264, H265 and AV1
    /// it encodes. Returns null,
    /// with the reason in `err`, when that library does not load or the build
    /// has no OpenH264 support. Free with
    /// [`reactor_webrtc_codec_context_destroy`]; encoders and decoders keep
    /// what they use alive past it.
    pub fn reactor_webrtc_codec_context_create(
        openh264_lib_path: *const c_char,
        use_nvdec: c_int,
        use_nvenc: c_int,
        err: *mut c_char,
        err_cap: c_int,
    ) -> *mut CodecContext;
    pub fn reactor_webrtc_codec_context_destroy(ctx: *mut CodecContext);
    /// Write up to `cap` backends into `out` (may be null); returns how many
    /// there are in all, encoders first, each list hardware first.
    pub fn reactor_webrtc_codec_context_capabilities(
        ctx: *mut CodecContext,
        out: *mut ReactorCodecSupport,
        cap: c_int,
    ) -> c_int;

    /// Create and initialise an encoder on the first backend `config` allows
    /// that accepts it. Null, with the reason in `err`, when none does.
    pub fn reactor_webrtc_video_encoder_create(
        ctx: *mut CodecContext,
        config: *const ReactorVideoEncoderConfig,
        err: *mut c_char,
        err_cap: c_int,
    ) -> *mut StandaloneVideoEncoder;
    pub fn reactor_webrtc_video_encoder_destroy(encoder: *mut StandaloneVideoEncoder);
    /// Copy the backend's name into `name` (NUL-terminated, capped at `cap`);
    /// returns 1 when it is hardware, 0 when not.
    pub fn reactor_webrtc_video_encoder_info(
        encoder: *mut StandaloneVideoEncoder,
        name: *mut c_char,
        cap: c_int,
    ) -> c_int;
    /// Change the target bitrate and frame rate, from the next frame on.
    pub fn reactor_webrtc_video_encoder_set_rates(
        encoder: *mut StandaloneVideoEncoder,
        bitrate_bps: u32,
        framerate: f64,
    );
    /// Encode one frame of `pixel_format` and wait for its output. Returns 1
    /// with the frame in `out`, 0 when the backend dropped it, -1 on error
    /// (reason in `err`). A size other than the last one re-initialises the
    /// encoder and yields a key frame.
    pub fn reactor_webrtc_video_encoder_encode(
        encoder: *mut StandaloneVideoEncoder,
        pixels: *const u8,
        width: c_int,
        height: c_int,
        pixel_format: c_int,
        key_frame: c_int,
        out: *mut ReactorCodecEncodedFrame,
        err: *mut c_char,
        err_cap: c_int,
    ) -> c_int;

    /// Create a decoder for `codec` on the first backend `backend` (a
    /// `CODEC_BACKEND_*` value) allows that configures. Null, with the reason
    /// in `err`, when none does.
    pub fn reactor_webrtc_video_decoder_create(
        ctx: *mut CodecContext,
        codec: c_int,
        backend: c_int,
        err: *mut c_char,
        err_cap: c_int,
    ) -> *mut StandaloneVideoDecoder;
    pub fn reactor_webrtc_video_decoder_destroy(decoder: *mut StandaloneVideoDecoder);
    /// As [`reactor_webrtc_video_encoder_info`].
    pub fn reactor_webrtc_video_decoder_info(
        decoder: *mut StandaloneVideoDecoder,
        name: *mut c_char,
        cap: c_int,
    ) -> c_int;
    /// Drop the decoder's references and configure it again. Returns 1 on
    /// success, 0 when the backend refused.
    pub fn reactor_webrtc_video_decoder_reset(decoder: *mut StandaloneVideoDecoder) -> c_int;
    /// Decode one encoded frame and convert its picture once, straight into
    /// the buffer `alloc(userdata, width, height, bytes)` returns for its
    /// size: `bytes` of packed `pixel_format` pixels. `alloc` runs on the
    /// calling thread, during the call, at most once. Returns 1 with the size
    /// in `width`/`height`, 0 when the input gave no picture (`alloc` is not
    /// called), -1 on error (reason in `err`), including `alloc` returning
    /// null.
    pub fn reactor_webrtc_video_decoder_decode_into(
        decoder: *mut StandaloneVideoDecoder,
        data: *const u8,
        len: usize,
        key_frame: c_int,
        pixel_format: c_int,
        alloc: unsafe extern "C" fn(*mut c_void, i32, i32, usize) -> *mut u8,
        userdata: *mut c_void,
        width: *mut i32,
        height: *mut i32,
        err: *mut c_char,
        err_cap: c_int,
    ) -> c_int;

    // ── Platform bootstrap ───────────────────────────────────────────────────
    /// Android: hand the JavaVM to libwebrtc (call from JNI_OnLoad).
    pub fn reactor_webrtc_android_init(vm: *mut std::ffi::c_void);
    /// Android: provide the application Context (for the platform ADM).
    pub fn reactor_webrtc_android_init_context(
        vm: *mut std::ffi::c_void,
        context: *mut std::ffi::c_void,
    ) -> c_int;
}
