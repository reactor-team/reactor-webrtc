// reactor-webrtc glue — the C++ side of the FFI boundary.
//
// M1: the first real objects backed by our owned libwebrtc.a — the builtin
// codec factories, a real PeerConnectionFactory (threads + media engine), and
// PeerConnections with a callback bridge (PeerConnectionObserver +
// CreateSessionDescriptionObserver forwarded to C function pointers).
//
// The builtin codec factories live in their own gn targets that the `webrtc`
// umbrella normally omits; webrtc-build/patches/0001-* injects them into the
// umbrella's deps so these symbols resolve in libwebrtc.a.
//
// The remaining surface in `src/lib.rs` (tracks, frame I/O, ADM, set-remote-
// description / add-ice-candidate) lands next and will eventually be generated
// rather than hand-written.
//
// Android bootstrap (reactor_webrtc_android_init / _init_context): located at
// the bottom of this file, guarded by #ifdef WEBRTC_ANDROID.

#include <algorithm>
#include <atomic>
#include <chrono>
#include <cmath>
#include <condition_variable>
#include <cstddef>  // offsetof, for the ReactorStatEntry layout assertions
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <functional>
#include <initializer_list>
#include <map>
#include <memory>
#include <mutex>
#include <optional>
#include <string>
#include <thread>
#include <utility>
#include <vector>

#include <limits>

#include "api/stats/rtc_stats_collector_callback.h"
#include "api/stats/rtc_stats_report.h"
#include "api/stats/rtcstats_objects.h"
#include "api/audio/audio_device.h"
#include "api/audio/audio_device_defines.h"
#include "api/audio/audio_processing.h"
#include "api/audio/builtin_audio_processing_builder.h"
#include "api/audio_codecs/audio_encoder_factory.h"
#include "api/audio_codecs/builtin_audio_decoder_factory.h"
#include "api/audio_codecs/builtin_audio_encoder_factory.h"
#include "api/audio_options.h"
#include "api/create_peerconnection_factory.h"
#include "api/data_channel_interface.h"
#include "api/environment/environment.h"
#include "api/environment/deprecated_global_field_trials.h"
#include "api/environment/environment_factory.h"
#include "api/field_trials_view.h"
#include "api/frame_transformer_interface.h"
#include "api/jsep.h"
#include "api/make_ref_counted.h"
#include "api/media_stream_interface.h"
#include "api/media_types.h"
#include "api/peer_connection_interface.h"
#include "api/rtc_error.h"
#include "api/rtp_receiver_interface.h"
#include "api/rtp_sender_interface.h"
#include "api/rtp_transceiver_direction.h"
#include "api/rtp_transceiver_interface.h"
#include "api/scoped_refptr.h"
#include "api/set_local_description_observer_interface.h"
#include "api/set_remote_description_observer_interface.h"
#include "api/video/encoded_image.h"
#include "api/video/i420_buffer.h"
#include "api/video/video_bitrate_allocation.h"
#include "api/video/video_frame.h"
#include "api/video/video_sink_interface.h"
#include "api/video/video_source_interface.h"
#include "api/video_codecs/builtin_video_decoder_factory.h"
#include "api/video_codecs/builtin_video_encoder_factory.h"
#include "api/video_codecs/scalability_mode.h"
#include "api/video_codecs/sdp_video_format.h"
#include "api/video_codecs/simulcast_stream.h"
#include "api/video_codecs/video_codec.h"
#include "api/video_codecs/video_decoder.h"
#include "api/video_codecs/video_decoder_factory.h"
#include "api/video_codecs/video_decoder_software_fallback_wrapper.h"
#include "api/video_codecs/video_encoder.h"
#include "api/video_codecs/video_encoder_factory.h"
#include "api/video_codecs/video_encoder_software_fallback_wrapper.h"
#if defined(WEBRTC_MAC)
// Real VideoToolbox H.264 -- see
// webrtc-build/patches/0004-webrtc-add-apple-videotoolbox-h264.patch for the
// umbrella deps this needs. WEBRTC_MAC is defined for both macOS and iOS
// (mirrors the patch's `is_mac || is_ios` condition).
#include "apple_hw/apple_hw_codec.h"

#include <mach/mach_time.h>
#include <stdlib.h>  // arc4random_uniform

#include "rtc_base/system_time.h"
#endif
#include "media/base/video_broadcaster.h"
#include "media/sctp/dcsctp_transport.h"
#include "modules/audio_device/include/audio_device_default.h"
#include "modules/video_coding/codecs/interface/common_constants.h"
#include "modules/video_coding/include/video_codec_interface.h"
#include "modules/video_coding/include/video_error_codes.h"
#include "pc/sctp_transport.h"
#include "pc/video_track_source.h"
#include "rtc_base/buffer.h"
#include "rtc_base/copy_on_write_buffer.h"
#include "rtc_base/ssl_certificate.h"
#include "rtc_base/task_utils/repeating_task.h"
#include "rtc_base/thread.h"
#include "rtc_base/time_utils.h"
#include "third_party/libyuv/include/libyuv/convert.h"
#include "third_party/libyuv/include/libyuv/convert_argb.h"
#include "third_party/libyuv/include/libyuv/planar_functions.h"
#include "h265_format.h"
#include "rgb_frame_buffer.h"

#ifdef REACTOR_WEBRTC_NVDEC
#include "nvdec/nvdec_codec.h"
#include "rtc_base/logging.h"
#endif
#ifdef REACTOR_WEBRTC_NVENC
#include "nvenc/nvenc_codec.h"
#include "rtc_base/logging.h"
#endif
#ifdef REACTOR_WEBRTC_OPENH264
#include "openh264/openh264_codec.h"
#endif

// ── Engine clock (Apple) ──────────────────────────────────────────────────────

#if defined(WEBRTC_MAC)
namespace webrtc {

// libwebrtc's clock on macOS, iOS and tvOS. The archives are built with
// rtc_exclude_system_time=true (webrtc-build/build.sh), so this is the only
// definition. Every other clock in libwebrtc derives from it.
//
// Upstream's returns mach_absolute_time(), the time since the device booted,
// and libwebrtc puts values derived from it on the wire (the SCTP heartbeat,
// transport feedback), as callers do with capture times. This one counts from
// the first reading in the process, so nothing sent says how long the device
// has been up.
//
// It starts at one hour, because libwebrtc reads a zero time as "never" and
// subtracts windows from "now". Up to a minute of random offset is added
// because libwebrtc also seeds its RTP and SCTP random generators from this
// clock, and without it the seeds of two launches would be close to each other.
int64_t SystemTimeNanos() {
  struct Origin {
    mach_timebase_info_data_t timebase;
    int64_t base_ns;
    uint64_t ticks;
  };
  static const Origin origin = [] {
    Origin o;
    mach_timebase_info(&o.timebase);
    constexpr int64_t kHourNs = 3'600'000'000'000;
    constexpr uint32_t kMinuteUs = 60'000'000;
    o.base_ns = kHourNs + int64_t{arc4random_uniform(kMinuteUs)} * 1000;
    o.ticks = mach_absolute_time();
    return o;
  }();
  const uint64_t elapsed = mach_absolute_time() - origin.ticks;
  return origin.base_ns + static_cast<int64_t>(elapsed * origin.timebase.numer /
                                               origin.timebase.denom);
}

}  // namespace webrtc
#endif  // WEBRTC_MAC

// ── C ABI types (must match crates/reactor-webrtc-sys/src/lib.rs) ─────────────

extern "C" {
// A single entry in the stats snapshot delivered to
// reactor_webrtc_peer_connection_get_stats. `kind` discriminates which set of
// fields is populated; unused fields are zero-initialised.
//   kind 0 = inbound_rtp   (RTCInboundRtpStreamStats)
//   kind 1 = outbound_rtp  (RTCOutboundRtpStreamStats)
//   kind 2 = candidate_pair (RTCIceCandidatePairStats)
//   kind 3 = data_channel   (RTCDataChannelStats)
// Fields are ordered to avoid padding; the layout must match the repr(C)
// struct in reactor-webrtc-sys/src/lib.rs.
struct ReactorStatEntry {
  int32_t  kind;
  uint32_t ssrc;
  // 4-byte integer fields
  // Inbound RTP only. RTCReceivedRtpStreamStats reports this as uint32_t, so
  // 32 bits is exact here — unlike the pair's own counter below, which is 64-bit
  // and gets its own field rather than being narrowed into this one.
  uint32_t packets_received;
  int32_t  packets_lost;
  // Feedback the stream carried, kinds 0 and 1. Both directions report all
  // three, and which way they point follows from the kind: on an inbound stream
  // this endpoint sent them, and on an outbound one it received them from the
  // far end. Repair traffic moves before loss does — a retransmission that
  // arrives in time hides the loss that prompted it — so these climb while a
  // stream still plays. A NACK asks for one packet again; a PLI says the
  // decoder cannot continue and needs a fresh keyframe, which is the step from
  // a path repairing itself to a picture breaking up.
  uint32_t nack_count;
  uint32_t pli_count;
  uint32_t fir_count;
  int32_t  pair_state;  // 0=waiting 1=in_progress 2=failed 3=succeeded 4=cancelled
  // Media kind of an RTP stream (kinds 0 and 1): -1=unknown 0=audio 1=video.
  // RTCRtpStreamStats::kind. Without it a reader has only the ssrc, and cannot
  // tell which of several receive streams is the video one — which is the
  // difference between reporting "the video stream's jitter" and "the worst
  // jitter of anything arriving".
  int32_t  stream_kind;
  // Candidate pair (kind 2). RTCIceCandidatePairStats::nominated — the pair ICE
  // actually selected, rather than one a reader has to infer from priority.
  int32_t  nominated;      // 0/1
  int32_t  writable;       // 0/1
  // Local candidate of the pair, resolved through local_candidate_id:
  // -1=unknown 0=host 1=srflx 2=prflx 3=relay. This is what says whether a
  // session is being relayed through TURN.
  int32_t  local_candidate_type;
  // Transport of a relayed local candidate: -1=unknown/none 0=udp 1=tcp 2=tls.
  int32_t  local_relay_protocol;
  // Video, inbound (kind 0) and outbound (kind 1).
  uint32_t frame_width;
  uint32_t frame_height;
  uint32_t frames_decoded;   // kind 0
  uint32_t frames_dropped;   // kind 0
  uint32_t frames_sent;      // kind 1
  // 18 x 4 = 72 bytes to here, so the 8-byte block below starts aligned with no
  // padding. 8-byte fields. The static_assert below is what keeps the arithmetic in these
  // comments true, rather than the comments. Note that the count has to stay
  // even for the arithmetic to work out: one more 4-byte field on its own would
  // leave four bytes of filler here.
  uint64_t bytes_received;
  uint64_t bytes_sent;
  uint64_t priority;
  // 64-bit because libwebrtc reports them that way, and narrowing them wraps
  // silently: RTCSentRtpStreamStats::packets_sent,
  // RTCOutboundRtpStreamStats::retransmitted_packets_sent and the candidate
  // pair's packets_sent/packets_received are all std::optional<uint64_t>. At a
  // thousand packets a second a u32 wraps in about seven weeks of connection and
  // then reports a cumulative counter that went backwards.
  //
  // `packets_sent` carries the send stream's count for kind 1 and the pair's for
  // kind 2; `pair_packets_received` is separate because kind 0 already has a
  // 32-bit `packets_received` that is exact for an RTP stream.
  uint64_t packets_sent;
  uint64_t retransmitted_packets_sent;
  uint64_t pair_packets_received;
  // Seconds. Kind 0: our own receive jitter. Kind 1: the jitter the far end
  // reports in its RTCP receiver report about us, which stays 0 until one
  // arrives.
  double   jitter;
  double   total_decode_time;       // seconds
  double   target_bitrate;          // bps
  // Send-path RTT, seconds, 0 if not measured. Reached from the outbound
  // stream's remote_id: RTCOutboundRtpStreamStats lost its own round_trip_time
  // in M7907 and it now lives on RTCRemoteInboundRtpStreamStats.
  double   round_trip_time;
  double   total_round_trip_time;   // seconds, kinds 1 and 2
  double   fraction_lost;           // 0..1, kind 1, from the receiver's report
  double   current_round_trip_time; // seconds, 0 if not measured
  double   available_outgoing_bitrate; // bps, kind 2, 0 if not estimated
  double   available_incoming_bitrate; // bps, kind 2, 0 if not estimated
  double   frames_per_second;          // kinds 0 and 1, 0 if not measured
  // Strings, kinds 0 and 1, NUL-terminated; empty when absent. Fixed-size so
  // the entry stays a flat, copyable record with nothing to free.
  //
  // RTCInboundRtpStreamStats::mid / RTCOutboundRtpStreamStats::mid: the
  // transceiver the stream belongs to, which is how a reader that negotiated
  // several tracks of one kind tells them apart. A mid that does not fit is
  // left empty rather than cut, so it can never match the wrong transceiver.
  char     mid[32];
  // RTCCodecStats::mime_type, reached through the stream's codec_id, e.g.
  // "video/VP9" or "audio/opus". Empty until the stream has a codec.
  char     codec_mime_type[32];
  // Inbound (kind 0) jitter buffer, cumulative over emitted frames:
  // RTCInboundRtpStreamStats::jitter_buffer_delay / _target_delay /
  // _minimum_delay in seconds, and jitter_buffer_emitted_count. A delay divided
  // by the count is the per-frame average — for video, how long a frame waited
  // between its first packet arriving and it leaving for the decoder.
  double   jitter_buffer_delay;
  double   jitter_buffer_target_delay;
  double   jitter_buffer_minimum_delay;
  uint64_t jitter_buffer_emitted_count;
  // Where the rest of the time goes per stage, as cumulative totals: a reader
  // divides the change in a total by the change in its count to get the
  // average over an interval. Encode and the pacer are on the send side
  // (kind 1); processing delay on the receive side (kind 0).
  double   total_encode_time;          // seconds, kind 1, over frames_encoded
  // Time packets waited in the pacer before going out, summed over packets,
  // not frames: divide by packets_sent.
  double   total_packet_send_delay;    // seconds, kind 1
  // Receive to decode finished, summed over decoded frames.
  double   total_processing_delay;     // seconds, kind 0, over frames_decoded
  uint32_t frames_encoded;             // kind 1
  // A timing frame (kind 0, video): one frame libwebrtc stamped at each
  // stage, carried in the video-timing RTP header extension and reported as
  // goog_timing_frame_info — the one that took longest in the last second.
  // The stamps are on our clock, the sender's moved onto it by an estimated
  // clock offset, so only differences within one side's stamps are exact. All
  // zero when timing_frame_present is 0.
  uint32_t timing_frame_rtp_timestamp; // tells one sample from the next
  uint8_t  timing_frame_present;       // 0/1
  uint8_t  timing_is_outlier;          // 0/1: marked for its size
  uint8_t  timing_is_timer_triggered;  // 0/1: marked by the periodic timer
  // Five bytes of padding here, so the stamps below start 8-byte aligned.
  int64_t  timing_capture_ms;
  int64_t  timing_encode_start_ms;
  int64_t  timing_encode_finish_ms;
  int64_t  timing_packetization_finish_ms;
  int64_t  timing_pacer_exit_ms;
  int64_t  timing_receive_start_ms;
  int64_t  timing_receive_finish_ms;
  int64_t  timing_decode_start_ms;
  int64_t  timing_decode_finish_ms;
  // Data channel (kind 3): RTCDataChannelStats. Its byte counts ride in
  // bytes_sent and bytes_received above. A message is what the application
  // sent or received in one call, however many SCTP chunks carried it.
  int32_t  data_channel_id;     // the SCTP stream id, -1 before it is assigned
  int32_t  data_channel_state;  // 0=connecting 1=open 2=closing 3=closed
  uint32_t messages_sent;
  uint32_t messages_received;
  // RTCDataChannelStats::label, NUL-terminated. A label that does not fit is
  // left empty rather than cut, so it can never name the wrong channel.
  // data_channel_label_present tells that apart from a channel whose label is
  // the empty string, which is a valid label.
  char     data_channel_label[63];
  uint8_t  data_channel_label_present;  // 0/1
  // Video, kinds 0 and 1: the codec implementation libwebrtc reports,
  // RTCInboundRtpStreamStats::decoder_implementation for kind 0 and
  // RTCOutboundRtpStreamStats::encoder_implementation for kind 1, e.g.
  // "libvpx" or "VideoToolbox". NUL-terminated; empty when absent. A name
  // too long to fit is cut to the first 127 bytes rather than dropped:
  // libwebrtc composes names for adapted encoders, such as
  // "SimulcastEncoderAdapter (VideoToolbox, VideoToolbox, VideoToolbox)", and
  // a cut-off one still says which implementation runs.
  char     codec_implementation[128];
  // power_efficient_decoder / power_efficient_encoder: whether that
  // implementation is the hardware one. -1 unknown, 0 no, 1 yes.
  int8_t   power_efficient;
  // Seven bytes of padding, so the audio sample counters start 8-byte aligned.
  //
  // Inbound audio (kind 0): RTCInboundRtpStreamStats' sample counters, all
  // cumulative since the stream started. total_samples_received counts samples
  // the receiver played out, per channel; concealed_samples is the part of
  // them it had to make up because the real ones were lost or late, and
  // silent_concealed_samples the part of those that were silence anyway.
  // concealment_events counts the runs of concealed samples, so a burst of
  // loss is one event however long it lasts. Zero for video, and before the
  // first sample.
  uint64_t total_samples_received;
  uint64_t concealed_samples;
  uint64_t silent_concealed_samples;
  uint64_t concealment_events;
};

// The layout guard, and the reason it is a size and not a comment: this struct
// is hand-mirrored by `repr(C) struct ReactorStatEntry` in
// crates/reactor-webrtc-sys/src/lib.rs, and a field added to one copy and not
// the other shifts every field after it. Nothing else catches that — the two are
// compiled from the same checkout, so no ABI version number is involved, and the
// symptom is a plausible-looking number read out of the wrong offset.
//
// The Rust side carries the same assertion against the same number. If you are
// here because one of them failed: you changed the struct on one side only.
static_assert(sizeof(struct ReactorStatEntry) == 656,
              "ReactorStatEntry changed size — update the repr(C) mirror in "
              "reactor-webrtc-sys/src/lib.rs and both assertions");
static_assert(offsetof(struct ReactorStatEntry, bytes_received) == 72,
              "ReactorStatEntry's 4-byte block changed size — see above");
// The size alone misses a transposition: two fields of the same width swapped
// on one side only leaves it unchanged, and the symptom is one counter
// reporting another's value. The three feedback counters sit next to each other
// and share a width, so their offsets are pinned individually.
static_assert(offsetof(struct ReactorStatEntry, nack_count) == 16,
              "the feedback counters moved — see above");
static_assert(offsetof(struct ReactorStatEntry, pli_count) == 20,
              "the feedback counters moved — see above");
static_assert(offsetof(struct ReactorStatEntry, fir_count) == 24,
              "the feedback counters moved — see above");
// The two strings share a width too, and swapping them would match a mime type
// against a transceiver's mid.
static_assert(offsetof(struct ReactorStatEntry, mid) == 200,
              "the stream strings moved — see above");
static_assert(offsetof(struct ReactorStatEntry, codec_mime_type) == 232,
              "the stream strings moved — see above");
// The three jitter buffer delays share a width and a unit.
static_assert(offsetof(struct ReactorStatEntry, jitter_buffer_delay) == 264,
              "the jitter buffer delays moved — see above");
static_assert(offsetof(struct ReactorStatEntry, jitter_buffer_target_delay) == 272,
              "the jitter buffer delays moved — see above");
static_assert(offsetof(struct ReactorStatEntry, jitter_buffer_minimum_delay) == 280,
              "the jitter buffer delays moved — see above");
// The per-stage totals and the timing frame stamps are runs of same-width
// fields too, so the start of each run is pinned the same way.
static_assert(offsetof(struct ReactorStatEntry, total_encode_time) == 296,
              "the per-stage totals moved — see above");
static_assert(offsetof(struct ReactorStatEntry, frames_encoded) == 320,
              "the per-stage totals moved — see above");
static_assert(offsetof(struct ReactorStatEntry, timing_frame_present) == 328,
              "the timing frame fields moved — see above");
static_assert(offsetof(struct ReactorStatEntry, timing_capture_ms) == 336,
              "the timing frame stamps moved — see above");
static_assert(offsetof(struct ReactorStatEntry, data_channel_id) == 408,
              "the data channel fields moved — see above");
static_assert(offsetof(struct ReactorStatEntry, messages_sent) == 416,
              "the data channel counters moved — see above");
static_assert(offsetof(struct ReactorStatEntry, data_channel_label) == 424,
              "the data channel label moved — see above");
static_assert(offsetof(struct ReactorStatEntry, codec_implementation) == 488,
              "the codec implementation moved — see above");
static_assert(offsetof(struct ReactorStatEntry, power_efficient) == 616,
              "the power-efficient flag moved — see above");
// The four audio sample counters share a width, and a swap would report loss
// as playout.
static_assert(offsetof(struct ReactorStatEntry, total_samples_received) == 624,
              "the audio sample counters moved — see above");
static_assert(offsetof(struct ReactorStatEntry, concealed_samples) == 632,
              "the audio sample counters moved — see above");
static_assert(offsetof(struct ReactorStatEntry, silent_concealed_samples) == 640,
              "the audio sample counters moved — see above");
static_assert(offsetof(struct ReactorStatEntry, concealment_events) == 648,
              "the audio sample counters moved — see above");

// The SCTP association's metrics, as dcsctp tracks them (patch 0006). Handed
// to the callback of reactor_webrtc_peer_connection_sctp_metrics; mirrored by `repr(C) struct
// ReactorSctpMetrics` in crates/reactor-webrtc-sys/src/lib.rs. Counters are
// cumulative for the association; the rest are its state when read.
struct ReactorSctpMetrics {
  uint64_t tx_packets;
  uint64_t tx_messages;
  uint64_t rtx_packets;   // packets that carried a retransmitted chunk
  uint64_t rtx_bytes;     // retransmitted payload and chunk headers
  uint64_t rx_packets;
  uint64_t rx_messages;
  uint64_t cwnd_bytes;    // congestion window
  uint64_t unack_data;    // chunks in flight, not yet acknowledged
  int32_t  srtt_ms;       // smoothed round trip time
  uint32_t peer_rwnd_bytes;  // the peer's last announced receive window
  uint8_t  uses_message_interleaving;  // 0/1
  // Seven bytes of padding, so the size is a multiple of 8.
};
static_assert(sizeof(struct ReactorSctpMetrics) == 80,
              "ReactorSctpMetrics changed size — update the repr(C) mirror in "
              "crates/reactor-webrtc-sys/src/lib.rs and both assertions");

// PeerConnectionObserver events, forwarded to the safe crate. Any pointer may
// be null (the field is `Option<extern "C" fn>` on the Rust side).
struct ReactorPcCallbacks {
  void* userdata;
  void (*on_signaling_change)(void* userdata, int state);
  void (*on_connection_change)(void* userdata, int state);
  void (*on_ice_gathering_change)(void* userdata, int state);
  void (*on_ice_candidate)(void* userdata, const char* sdp_mid,
                           int sdp_mline_index, const char* candidate);
  void (*on_data_channel)(void* userdata, void* data_channel);
  void (*on_renegotiation_needed)(void* userdata);
  // A remote track was added; `track` is an owned MediaStreamTrack handle the
  // receiver must free with reactor_webrtc_media_stream_track_destroy.
  void (*on_track)(void* userdata, void* track);
};

// A single ICE (STUN/TURN) server. `urls` holds `urls_len` NUL-terminated
// strings that share the credentials in this entry. `username` and `password`
// may be null, which reads as an empty credential. Every pointer is borrowed
// for the duration of reactor_webrtc_peer_connection_create.
struct ReactorIceServer {
  const char* const* urls;
  size_t             urls_len;
  const char*        username;
  const char*        password;
};

// Peer-connection configuration. Each entry of `servers` keeps its own
// credentials, so several TURN servers with different credentials stay
// distinct. The policy fields use an explicit integer encoding, independent of
// the webrtc:: enum order:
//   ice_transport_type:         0=all 1=relay 2=no-host 3=none
//   continual_gathering_policy: 0=gather-once 1=gather-continually
//   bundle_policy:              0=balanced 1=max-bundle 2=max-compat
//   tcp_candidate_policy:       0=disabled 1=enabled
//   sctp_snap:                  0=off 1=SCTP INIT parameters in the SDP
// An unknown value falls back to 0.
struct ReactorRtcConfig {
  const ReactorIceServer* servers;
  size_t                  servers_len;
  int                     ice_transport_type;
  int                     continual_gathering_policy;
  int                     min_port;  // 0 = not specified
  int                     max_port;  // 0 = not specified
  int                     bundle_policy;
  // Milliseconds. <=0 keeps the libwebrtc default (~30 s in practice).
  int                     ice_connection_receiving_timeout_ms;
  // ICE check interval on a well-connected path in ms. <=0 = libwebrtc default.
  int                     ice_check_interval_strong_connectivity_ms;
  int                     tcp_candidate_policy;
  // SNAP (draft-hancke-tsvwg-snap): 0 = off (libwebrtc default).
  int                     sctp_snap;
  // Certificate check for TURN over TLS (turns: URLs). libwebrtc first checks
  // the server chain against the roots compiled into it (rtc_base/ssl_roots.h).
  // When that fails, it calls `tls_verify` on its network thread with the chain
  // its TLS stack built from the server's certificates, as DER: `certs[i]`
  // holds `lens[i]` bytes, leaf first. It can call it more than once in one
  // handshake. Nonzero accepts the chain. libwebrtc checks the host name itself
  // afterwards. A null `tls_verify` keeps the built-in roots only.
  //
  // The glue owns `tls_userdata`: it calls `tls_release(tls_userdata)` exactly
  // once, when libwebrtc drops the verifier, or before
  // reactor_webrtc_peer_connection_create returns when no verifier was built.
  int  (*tls_verify)(void* userdata, const uint8_t* const* certs,
                     const size_t* lens, size_t count);
  void (*tls_release)(void* userdata);
  void*                   tls_userdata;
};
}  // extern "C"

namespace {

// The MediaStream every local track we publish belongs to, signalled as the
// msid stream id. The remote libwebrtc derives each receive stream's sync group
// from that id: streams sharing one id have their audio and video aligned
// against each other's RTCP sender reports, while a track published with no
// stream ("a=msid:-") is played out as it arrives. Publishing every sender
// under one id is what keeps an audio track in sync with its video.
constexpr const char* kReactorStreamId = "reactor-stream";

// Opt-in audio path tracing (REACTOR_WEBRTC_AUDIO_DEBUG=1) → stderr. Off by
// default. Used to pinpoint capture (push) vs playout-pump vs sink delivery.
bool audio_debug() {
  static const bool on = std::getenv("REACTOR_WEBRTC_AUDIO_DEBUG") != nullptr;
  return on;
}

// A video source we can push externally-produced frames into. VideoBroadcaster
// fans frames out to the connected encoder sink(s).
class FrameSource : public webrtc::VideoTrackSource {
 public:
  FrameSource() : webrtc::VideoTrackSource(/*remote=*/false) {}
  void PushFrame(const webrtc::VideoFrame& frame) { broadcaster_.OnFrame(frame); }

 protected:
  webrtc::VideoSourceInterface<webrtc::VideoFrame>* source() override {
    return &broadcaster_;
  }

 private:
  webrtc::VideoBroadcaster broadcaster_;
};

// A custom AudioDeviceModule we push PCM into (capture) and which pumps the
// receive path (playout) so remote audio-track sinks fire — no real audio
// hardware. AudioDeviceModuleDefault stubs the ~40 ADM methods; we override the
// capture/playout bits.
class FrameAdm : public webrtc::webrtc_impl::AudioDeviceModuleDefault<
                     webrtc::AudioDeviceModule> {
 public:
  ~FrameAdm() override { StopPlayout(); }

  int32_t RegisterAudioCallback(webrtc::AudioTransport* transport) override {
    std::lock_guard<std::mutex> lock(mutex_);
    transport_ = transport;
    if (audio_debug())
      fprintf(stderr, "[reactor-webrtc] ADM RegisterAudioCallback transport=%p\n",
              static_cast<void*>(transport));
    return 0;
  }
  bool RecordingIsInitialized() const override { return true; }
  bool Recording() const override { return true; }

  // Gate the playout pump (e.g. to stay fully silent in send-only / headless
  // scenarios). Enabled by default.
  void SetPlayoutEnabled(bool enabled) { playout_enabled_.store(enabled); }

  // Playout pump: pulls (and discards) 10ms render blocks so the receive
  // pipeline runs and remote audio-track sinks are invoked.
  int32_t StartPlayout() override {
    if (audio_debug())
      fprintf(stderr, "[reactor-webrtc] ADM StartPlayout (enabled=%d already=%d)\n",
              playout_enabled_.load(), playing_.load());
    if (!playout_enabled_.load()) return 0;
    if (playing_.exchange(true)) return 0;
    play_thread_ = std::thread([this] { PlayoutLoop(); });
    return 0;
  }
  int32_t StopPlayout() override {
    if (!playing_.exchange(false)) return 0;
    if (play_thread_.joinable()) play_thread_.join();
    return 0;
  }
  bool Playing() const override { return playing_.load(); }

  // Deliver interleaved int16 PCM (samples_per_channel frames) to the engine.
  void PushPcm(const int16_t* pcm, size_t samples_per_channel,
               uint32_t sample_rate, size_t channels) {
    std::lock_guard<std::mutex> lock(mutex_);
    if (!transport_ || !pcm || channels == 0) return;
    if (audio_debug()) {
      static uint64_t n = 0;
      if (++n % 500 == 1)
        fprintf(stderr, "[reactor-webrtc] ADM PushPcm #%llu (%zu frames %u Hz %zu ch)\n",
                (unsigned long long)n, samples_per_channel, sample_rate, channels);
    }
    uint32_t new_mic_level = 0;
    transport_->RecordedDataIsAvailable(
        pcm, samples_per_channel, sizeof(int16_t) * channels, channels,
        sample_rate, /*totalDelayMS=*/0, /*clockDrift=*/0, /*currentMicLevel=*/0,
        /*keyPressed=*/false, new_mic_level);
  }

 private:
  void PlayoutLoop() {
    const uint32_t rate = 48000;
    const size_t channels = 2;
    const size_t frames = rate / 100;  // 10ms
    const auto period = std::chrono::milliseconds(10);
    // The most lateness the pump repays with back-to-back pulls.
    const auto kMaxCatchUp = std::chrono::milliseconds(100);
    std::vector<int16_t> scratch(frames * channels);
    uint64_t pulls = 0, produced = 0;

    // This pump is the clock for the whole receive path: libwebrtc feeds the
    // sinks of remote audio tracks from the render pull, so its rate is the
    // rate at which received audio reaches the application. It therefore runs
    // on absolute deadlines. Sleeping for a fixed period *after* the pull would
    // add the cost of every pull to every period, and the arrears compound into
    // a permanently slow clock, starving every consumer downstream.
    auto next = std::chrono::steady_clock::now();

    while (playing_.load()) {
      size_t out = 0;
      bool pulled = false;
      {
        std::lock_guard<std::mutex> lock(mutex_);
        if (transport_) {
          int64_t elapsed = 0, ntp = 0;
          transport_->NeedMorePlayData(frames, sizeof(int16_t) * channels,
                                       channels, rate, scratch.data(), out,
                                       &elapsed, &ntp);
          pulled = true;
        }
      }

      // scratch belongs to this thread, so the peak scan stays outside the lock
      // and cannot delay a concurrent push into the device.
      if (pulled) {
        // out is just the requested frame count echoed back; measure the
        // mixed peak to tell real incoming audio from silence.
        int16_t peak = 0;
        for (size_t i = 0; i < out * channels && i < scratch.size(); ++i) {
          int16_t v = scratch[i] < 0 ? -scratch[i] : scratch[i];
          if (v > peak) peak = v;
        }
        if (peak > 0) ++produced;
        if (audio_debug() && ++pulls % 200 == 1)
          fprintf(stderr,
                  "[reactor-webrtc] ADM playout pump: %llu pulls, %llu non-silent, "
                  "last peak=%d (out=%zu)\n",
                  (unsigned long long)pulls, (unsigned long long)produced, peak, out);
      }

      next += period;
      const auto now = std::chrono::steady_clock::now();
      // A late wake-up is repaid: the next pull comes at once and the grid
      // stays where it was. Moving the grid to every late wake-up added the
      // delay to the period, so a host whose timer wakes 20 ms late, as a macOS
      // CI virtual machine can, ran the pump at half speed. A long stall (host
      // suspend, scheduler starvation) is dropped rather than repaid as a burst
      // of back-to-back pulls, which would flood the receive path with a spike
      // of catch-up audio.
      if (now - next > kMaxCatchUp) next = now;
      std::this_thread::sleep_until(next);
    }
  }

  std::mutex mutex_;
  webrtc::AudioTransport* transport_ = nullptr;
  std::atomic<bool> playing_{false};
  std::atomic<bool> playout_enabled_{true};
  std::thread play_thread_;
};

// What the sink of a received audio track knows of its receiver's packets:
// whether the first has arrived, and when a frame decoded from a packet last
// reached playout. The receiver's observer and poll write it and the sink
// reads it; the track's handle and sink own it, so either can go first.
struct ReceivedAudio {
  std::atomic<bool> arrived{false};
  // webrtc::TimeMillis() of the last frame decoded from an RTP packet.
  std::atomic<int64_t> last_packet_ms{0};
};
using ReceivedAudioPtr = std::shared_ptr<ReceivedAudio>;

// How long a received track's all-zero blocks still pass after its last
// decoded packet. Longer than the poll period plus Opus DTX's 400 ms between
// packets in a silence, so a remote's sent silence never trips it; a remote
// that stops sending gives this much silence and then nothing.
constexpr int64_t kReceivedAudioStaleMs = 1000;
constexpr int64_t kReceivedAudioPollMs = 100;

// Marks a receiver's first RTP packet. libwebrtc calls it on the signaling
// thread when the first packet reaches the receiver's transceiver, or at once
// when the observer is set after that packet.
class FirstPacketObserver : public webrtc::RtpReceiverObserverInterface {
 public:
  explicit FirstPacketObserver(std::weak_ptr<ReceivedAudio> state)
      : state_(std::move(state)) {}
  void OnFirstPacketReceived(webrtc::MediaType /*media_type*/) override {
    if (auto s = state_.lock()) {
      // Opens the gate before the first poll: the packet's frame plays after
      // the jitter buffer's delay, well inside kReceivedAudioStaleMs.
      s->last_packet_ms.store(webrtc::TimeMillis(), std::memory_order_relaxed);
      s->arrived.store(true, std::memory_order_release);
    }
  }

 private:
  std::weak_ptr<ReceivedAudio> state_;
};

// The receivers a peer connection's observer polls, and whether it still may.
// The observer holds each receiver here, and releases them all when it goes,
// after its peer connection; a poll reads a receiver only under the lock,
// with `alive` set. A poll never holds a receiver of its own: a task still
// queued when the factory's worker thread is destroyed would release the
// last reference there, and the receiver's proxy marshals its destruction to
// a signaling thread that is gone by then.
struct ReceivedAudioPolls {
  std::mutex mu;
  bool alive = true;
  std::vector<webrtc::scoped_refptr<webrtc::RtpReceiverInterface>> receivers;
};

// Polls on the worker thread when a frame decoded from an RTP packet last
// reached playout. The receiver's source tracker records one per frame that
// carries packets; concealment (NetEq expand) and an empty jitter buffer
// carry none, so its newest SSRC entry stops moving when the packets stop.
// GetSources runs on the worker thread, where this runs, so its proxy calls
// straight through. Ends when the track's handle and sink are gone or the
// observer is.
void StartReceivedAudioPoll(webrtc::Thread* worker,
                            webrtc::RtpReceiverInterface* receiver,
                            std::weak_ptr<ReceivedAudio> state,
                            std::shared_ptr<ReceivedAudioPolls> polls) {
  worker->PostTask([worker, receiver, state = std::move(state),
                    polls = std::move(polls)]() mutable {
    webrtc::RepeatingTaskHandle::Start(
        worker, [receiver, state = std::move(state), polls = std::move(polls)]() {
          auto s = state.lock();
          if (!s) return webrtc::TimeDelta::PlusInfinity();
          int64_t latest = 0;
          {
            std::lock_guard<std::mutex> lock(polls->mu);
            if (!polls->alive) return webrtc::TimeDelta::PlusInfinity();
            for (const auto& src : receiver->GetSources())
              if (src.source_type() == webrtc::RtpSourceType::SSRC)
                latest = std::max(latest, src.timestamp().ms());
          }
          if (latest > s->last_packet_ms.load(std::memory_order_relaxed))
            s->last_packet_ms.store(latest, std::memory_order_relaxed);
          return webrtc::TimeDelta::Millis(kReceivedAudioPollMs);
        });
  });
}

// Bridges decoded frames from a (remote) audio track to a C callback. WebRTC
// audio-sink data is interleaved int16 PCM (bits_per_sample == 16).
class AudioFrameSink : public webrtc::AudioTrackSinkInterface {
 public:
  // `received` is the track's receiver state; null for a track that has no
  // receiver, whose frames all pass.
  AudioFrameSink(void* userdata,
                 void (*on_audio)(void*, const int16_t*, int, int, int),
                 ReceivedAudioPtr received)
      : userdata_(userdata),
        on_audio_(on_audio),
        received_(std::move(received)) {}
  void OnData(const void* audio_data, int /*bits_per_sample*/, int sample_rate,
              size_t number_of_channels, size_t number_of_frames) override {
    const int16_t* pcm = static_cast<const int16_t*>(audio_data);
    // The playout pump fires this sink every 10 ms for every PeerConnection,
    // even for one whose remote sends no audio, or no longer does: its jitter
    // buffer gives all-zero frames. Passing those on would feed the
    // application a stream of zeros for each such peer beside the audio of
    // the one that sends. So an all-zero frame passes only while the
    // receiver's packets reach playout, from its first packet until
    // kReceivedAudioStaleMs after its last: the remote's silence is
    // delivered, the silence of a remote that stopped or never sent is not.
    // A frame with signal always passes.
    if (received_ && !Fresh()) {
      const size_t total = number_of_frames * number_of_channels;
      bool has_signal = false;
      for (size_t i = 0; i < total && !has_signal; ++i)
        if (pcm[i] != 0) has_signal = true;
      if (!has_signal) return;
    }

    if (audio_debug()) {
      static uint64_t n = 0;
      if (++n % 100 == 1)
        fprintf(stderr, "[reactor-webrtc] audio sink OnData #%llu (%d Hz %zu ch %zu frames)\n",
                (unsigned long long)n, sample_rate, number_of_channels, number_of_frames);
    }
    if (on_audio_)
      on_audio_(userdata_, pcm, sample_rate,
                static_cast<int>(number_of_channels),
                static_cast<int>(number_of_frames));
  }

 private:
  bool Fresh() const {
    if (!received_->arrived.load(std::memory_order_acquire)) return false;
    return webrtc::TimeMillis() -
               received_->last_packet_ms.load(std::memory_order_relaxed) <=
           kReceivedAudioStaleMs;
  }

  void* userdata_;
  void (*on_audio_)(void*, const int16_t*, int, int, int);
  ReceivedAudioPtr received_;
};

// The pixel layouts a raw video frame crosses the C boundary in.
// BGRA: width*height*4 bytes, B,G,R,A in memory (libyuv "ARGB").
// RGB24: width*height*3 bytes, R,G,B in memory (libyuv "RAW"; libyuv's own
// "RGB24" is B,G,R).
constexpr int kPixelFormatBgra = 0;
constexpr int kPixelFormatRgb24 = 1;

// The bytes a `pixel_format` picture of `width` x `height` takes, rows packed.
size_t PixelBytes(int width, int height, int pixel_format) {
  return static_cast<size_t>(width) * height *
         (pixel_format == kPixelFormatRgb24 ? 3 : 4);
}

// Writes `buffer`'s picture to `dst` as packed `pixel_format` pixels: rows of
// width*3 (RGB24) or width*4 (BGRA) bytes, no padding, PixelBytes in all.
// RGB a decoder already made is copied as it is (BGRA reorders it); any other
// picture goes through I420. False when the buffer gives no I420 view of
// itself, or one of another size.
bool WritePixels(webrtc::VideoFrameBuffer& buffer, int pixel_format,
                 uint8_t* dst) {
  if (const reactor::RgbFrameBuffer* rgb =
          reactor::RgbFrameBuffer::From(&buffer)) {
    const int w = rgb->width(), h = rgb->height();
    if (pixel_format == kPixelFormatRgb24) {
      libyuv::CopyPlane(rgb->rgb(), rgb->stride(), dst, w * 3, w * 3, h);
    } else {
      libyuv::RAWToARGB(rgb->rgb(), rgb->stride(), dst, w * 4, w, h);
    }
    return true;
  }
  webrtc::scoped_refptr<webrtc::I420BufferInterface> i420 = buffer.ToI420();
  if (!i420) return false;
  // `dst` was sized from `buffer`'s dimensions; never write past it.
  if (i420->width() != buffer.width() || i420->height() != buffer.height())
    return false;
  const int w = i420->width(), h = i420->height();
  if (pixel_format == kPixelFormatRgb24) {
    // libyuv "RAW" is R,G,B in memory == our RGB24 byte order.
    libyuv::I420ToRAW(i420->DataY(), i420->StrideY(), i420->DataU(),
                      i420->StrideU(), i420->DataV(), i420->StrideV(), dst,
                      w * 3, w, h);
  } else {
    // libyuv "ARGB" is B,G,R,A in memory == our BGRA byte order.
    libyuv::I420ToARGB(i420->DataY(), i420->StrideY(), i420->DataU(),
                       i420->StrideU(), i420->DataV(), i420->StrideV(), dst,
                       w * 4, w, h);
  }
  return true;
}

// Bridges decoded frames from a (remote) video track to a C callback,
// converting to the sink's pixel format (BGRA or RGB24) on the way out. The
// frame's SSRC and RTP timestamp ride along so the binding can pair it with
// what the receive transform saw.
class FrameSink : public webrtc::VideoSinkInterface<webrtc::VideoFrame> {
 public:
  FrameSink(void* userdata,
            void (*on_frame)(void*, const uint8_t*, int, int, uint32_t, uint32_t, int64_t),
            int pixel_format)
      : userdata_(userdata), on_frame_(on_frame), pixel_format_(pixel_format) {}
  void OnFrame(const webrtc::VideoFrame& frame) override {
    if (!on_frame_) return;
    // Time this sink's own work, from libwebrtc handing the frame over to the
    // callback, on steady_clock: libwebrtc's TimeMicros is millisecond-coarse
    // on some platforms, which would read a sub-millisecond conversion as 0.
    const auto received = std::chrono::steady_clock::now();
    webrtc::scoped_refptr<webrtc::VideoFrameBuffer> buffer =
        frame.video_frame_buffer();
    const int w = buffer->width(), h = buffer->height();
    const uint8_t* pixels = nullptr;
    const reactor::RgbFrameBuffer* rgb =
        reactor::RgbFrameBuffer::From(buffer.get());
    if (rgb && pixel_format_ == kPixelFormatRgb24 && rgb->stride() == w * 3) {
      // RGB the decoder made, rows packed as the callback takes them: handed
      // over as it is, valid until the callback returns, as `pixels_` is.
      pixels = rgb->rgb();
    } else {
      pixels_.resize(PixelBytes(w, h, pixel_format_));
      if (!WritePixels(*buffer, pixel_format_, pixels_.data())) return;
      pixels = pixels_.data();
    }
    // A received frame lists the RTP packets it was built from; they share one
    // SSRC. 0 when the list is empty (a frame that did not come off the wire).
    const webrtc::RtpPacketInfos& packets = frame.packet_infos();
    const uint32_t ssrc = packets.empty() ? 0 : packets.begin()->ssrc();
    const int64_t convert_ns = std::chrono::duration_cast<std::chrono::nanoseconds>(
                                   std::chrono::steady_clock::now() - received)
                                   .count();
    on_frame_(userdata_, pixels, w, h, ssrc, frame.rtp_timestamp(), convert_ns);
  }

 private:
  void* userdata_;
  void (*on_frame_)(void*, const uint8_t*, int, int, uint32_t, uint32_t, int64_t);
  int pixel_format_;
  std::vector<uint8_t> pixels_;
};

// A per-track audio source that bypasses the shared ADM.  Each instance
// maintains the sinks registered by the VoiceEngine send channel for a
// specific peer connection and delivers PCM to those sinks directly, so
// different audio can be routed to different peers independently.
//
// PushPcm() is called from each peer's dedicated _audio_feed_loop Python
// thread.  Because each LocalAudioSource is owned by exactly one peer and
// its _audio_feed_loop is the only caller, the ChannelSend's serialised-call
// requirement is satisfied by construction — no PostTask to the shared worker
// thread is needed.  Routing through the worker thread adds latency and
// contention when multiple peers are active; calling directly keeps each
// peer's audio path independent and low-latency.
class LocalAudioSource
    : public webrtc::Notifier<webrtc::AudioSourceInterface> {
 public:
  static webrtc::scoped_refptr<LocalAudioSource> Create() {
    return webrtc::make_ref_counted<LocalAudioSource>();
  }

  webrtc::MediaSourceInterface::SourceState state() const override {
    return kLive;
  }
  bool remote() const override { return false; }

  void AddSink(webrtc::AudioTrackSinkInterface* sink) override {
    std::lock_guard<std::mutex> lock(sinks_mutex_);
    sinks_.push_back(sink);
  }
  void RemoveSink(webrtc::AudioTrackSinkInterface* sink) override {
    std::lock_guard<std::mutex> lock(sinks_mutex_);
    sinks_.erase(std::remove(sinks_.begin(), sinks_.end(), sink), sinks_.end());
  }

  // Deliver PCM directly to the registered sinks on the calling thread.
  // A positive capture_time_ms reaches the encoder as the frame's absolute
  // capture time, which is what lets a caller align this audio with video it
  // captured at the same instant. Non-positive means "unknown": the send
  // channel then times the frame by when it arrived, as it does for a live
  // microphone.
  void PushPcm(const int16_t* pcm, int samples_per_channel,
               int sample_rate, int channels, int64_t capture_time_ms) {
    std::optional<int64_t> capture;
    if (capture_time_ms > 0) capture = capture_time_ms;
    std::lock_guard<std::mutex> lock(sinks_mutex_);
    for (auto* sink : sinks_) {
      sink->OnData(pcm, /*bits_per_sample=*/16, sample_rate,
                   static_cast<size_t>(channels),
                   static_cast<size_t>(samples_per_channel), capture);
    }
  }

 private:
  std::mutex sinks_mutex_;
  std::vector<webrtc::AudioTrackSinkInterface*> sinks_;
};

// A track handle (the `MediaStreamTrack` in the Rust API). For a local track
// `source` or `audio_source` is set and frames can be pushed; for a remote
// track (from OnTrack) both sources are null and `sink`/`audio_sink` are used.
struct ReactorMediaStreamTrack {
  webrtc::scoped_refptr<FrameSource> source;              // local video
  webrtc::scoped_refptr<LocalAudioSource> audio_source;  // local audio (per-track)
  webrtc::scoped_refptr<webrtc::MediaStreamTrackInterface> track;
  std::unique_ptr<FrameSink> sink;
  std::unique_ptr<AudioFrameSink> audio_sink;
  // Remote audio track: what its sink knows of the receiver's packets.
  ReceivedAudioPtr received_audio;
};

// Bridges data-channel events to C callbacks.
// State int values: 0=Connecting 1=Open 2=Closing 3=Closed.
class ReactorDcObserver : public webrtc::DataChannelObserver {
 public:
  ReactorDcObserver(webrtc::DataChannelInterface* channel, void* userdata,
                    void (*on_message)(void*, const uint8_t*, size_t, int),
                    void (*on_state_change)(void*, int),
                    void (*on_buffered_amount_low)(void*),
                    uint64_t low_threshold, bool on_network_thread)
      : channel_(channel),
        userdata_(userdata),
        on_message_(on_message),
        on_state_change_(on_state_change),
        on_buffered_amount_low_(on_buffered_amount_low),
        low_threshold_(low_threshold),
        on_network_thread_(on_network_thread) {}

  void SetLowThreshold(uint64_t t) { low_threshold_ = t; }

  // True: libwebrtc calls this observer on its network thread, where the
  // event happens. False (upstream's default): it posts every event to the
  // signaling thread first, one thread hop per message. Read once, when the
  // observer is registered.
  bool IsOkToCallOnTheNetworkThread() override { return on_network_thread_; }

  void OnStateChange() override {
    if (!on_state_change_) return;
    int s;
    switch (channel_->state()) {
      case webrtc::DataChannelInterface::kConnecting: s = 0; break;
      case webrtc::DataChannelInterface::kOpen:       s = 1; break;
      case webrtc::DataChannelInterface::kClosing:    s = 2; break;
      default:                                        s = 3; break;
    }
    on_state_change_(userdata_, s);
  }
  void OnMessage(const webrtc::DataBuffer& buffer) override {
    if (on_message_)
      on_message_(userdata_, buffer.data.cdata(), buffer.data.size(),
                  buffer.binary ? 1 : 0);
  }
  // M7907 removed buffered_amount_low_threshold() from the public API;
  // we track the threshold ourselves and fire on crossing it.
  void OnBufferedAmountChange(uint64_t /*previous_amount*/) override {
    if (on_buffered_amount_low_ &&
        channel_->buffered_amount() <= low_threshold_)
      on_buffered_amount_low_(userdata_);
  }

 private:
  webrtc::DataChannelInterface* channel_;  // not owned
  void* userdata_;
  void (*on_message_)(void*, const uint8_t*, size_t, int);
  void (*on_state_change_)(void*, int);
  void (*on_buffered_amount_low_)(void*);
  uint64_t low_threshold_;
  bool on_network_thread_;
};

// A data-channel handle (the `DataChannel` in the Rust API): the channel plus
// its (optional) registered observer.
struct ReactorDataChannel {
  webrtc::scoped_refptr<webrtc::DataChannelInterface> channel;
  std::unique_ptr<ReactorDcObserver> observer;
  uint64_t low_threshold = 0;  // persisted across observer re-registrations
  // The factory's network thread, where the channel's Send and
  // buffered_amount run. Null when unknown; the measured send then takes the
  // proxy's two hops instead of one.
  webrtc::Thread* network_thread = nullptr;
};

// A transceiver handle (the `RtpTransceiver` in the Rust API).
struct ReactorTransceiver {
  webrtc::scoped_refptr<webrtc::RtpTransceiverInterface> tc;
  // Kept alive (ref-counted) so codec-preference queries can reach
  // GetRtpSenderCapabilities/GetRtpReceiverCapabilities from the transceiver
  // handle alone, independent of whether the owning ReactorPeerConnection has
  // since been destroyed.
  webrtc::scoped_refptr<webrtc::PeerConnectionFactoryInterface> factory;
  // The factory's video encoder factory (see ReactorFactory::video_encoders),
  // alive as long as `factory` is.
  const webrtc::VideoEncoderFactory* video_encoders = nullptr;
};

// Owns the three WebRTC threads alongside the factory. The threads must outlive
// the factory, so declare `factory` last: members are destroyed in reverse
// declaration order, releasing the factory before the threads stop.
struct ReactorFactory {
  std::unique_ptr<webrtc::Thread> network_thread;
  std::unique_ptr<webrtc::Thread> worker_thread;
  std::unique_ptr<webrtc::Thread> signaling_thread;
  webrtc::scoped_refptr<FrameAdm> adm;
  webrtc::scoped_refptr<webrtc::PeerConnectionFactoryInterface> factory;
  // The video encoder factory `factory` was created with. Its media engine
  // owns it, so it lives as long as `factory` does. Unlike the factory's
  // GetRtpSenderCapabilities, which libwebrtc lists once when the factory is
  // created, it answers with the codecs available now: the H264 and H265 a
  // custom encoder slot adds once it exists.
  const webrtc::VideoEncoderFactory* video_encoders = nullptr;
};

// Bridges PeerConnectionObserver callbacks to the C function pointers.
class ReactorPcObserver : public webrtc::PeerConnectionObserver {
 public:
  explicit ReactorPcObserver(const ReactorPcCallbacks& cb) : cb_(cb) {}
  // Runs after the peer connection is gone: stops the polls, then releases
  // their receivers outside the lock, as a release can wait on the signaling
  // thread.
  ~ReactorPcObserver() override {
    std::vector<webrtc::scoped_refptr<webrtc::RtpReceiverInterface>> receivers;
    {
      std::lock_guard<std::mutex> lock(polls_->mu);
      polls_->alive = false;
      receivers.swap(polls_->receivers);
    }
  }

  // Set right after construction, before any callback can fire.
  void SetNetworkThread(webrtc::Thread* t) { network_thread_ = t; }
  void SetWorkerThread(webrtc::Thread* t) { worker_thread_ = t; }

  void OnSignalingChange(
      webrtc::PeerConnectionInterface::SignalingState new_state) override {
    if (cb_.on_signaling_change)
      cb_.on_signaling_change(cb_.userdata, static_cast<int>(new_state));
  }
  void OnConnectionChange(
      webrtc::PeerConnectionInterface::PeerConnectionState new_state) override {
    if (cb_.on_connection_change)
      cb_.on_connection_change(cb_.userdata, static_cast<int>(new_state));
  }
  void OnIceGatheringChange(
      webrtc::PeerConnectionInterface::IceGatheringState new_state) override {
    if (cb_.on_ice_gathering_change)
      cb_.on_ice_gathering_change(cb_.userdata, static_cast<int>(new_state));
  }
  void OnIceCandidate(const webrtc::IceCandidate* candidate) override {
    if (!cb_.on_ice_candidate || !candidate) return;
    std::string sdp;
    candidate->ToString(&sdp);
    cb_.on_ice_candidate(cb_.userdata, candidate->sdp_mid().c_str(),
                         candidate->sdp_mline_index(), sdp.c_str());
  }
  void OnDataChannel(
      webrtc::scoped_refptr<webrtc::DataChannelInterface> dc) override {
    if (!cb_.on_data_channel) return;
    auto* h = new ReactorDataChannel{std::move(dc), nullptr};
    h->network_thread = network_thread_;
    cb_.on_data_channel(cb_.userdata, h);
  }
  // Forward both the legacy and the spec-compliant negotiation signals.
  void OnRenegotiationNeeded() override { fire_renegotiation(); }
  void OnNegotiationNeededEvent(uint32_t /*event_id*/) override {
    fire_renegotiation();
  }
  void OnTrack(
      webrtc::scoped_refptr<webrtc::RtpTransceiverInterface> transceiver)
      override {
    if (!cb_.on_track || !transceiver) return;
    webrtc::scoped_refptr<webrtc::RtpReceiverInterface> receiver =
        transceiver->receiver();
    if (!receiver) return;
    webrtc::scoped_refptr<webrtc::MediaStreamTrackInterface> track =
        receiver->track();
    if (!track) return;
    auto* handle = new ReactorMediaStreamTrack();
    handle->track = std::move(track);
    if (handle->track->kind() == webrtc::MediaStreamTrackInterface::kAudioKind) {
      handle->received_audio = std::make_shared<ReceivedAudio>();
      first_packet_observers_.push_back(
          std::make_unique<FirstPacketObserver>(handle->received_audio));
      receiver->SetObserver(first_packet_observers_.back().get());
      if (worker_thread_) {
        {
          std::lock_guard<std::mutex> lock(polls_->mu);
          polls_->receivers.push_back(receiver);
        }
        StartReceivedAudioPoll(worker_thread_, receiver.get(),
                               handle->received_audio, polls_);
      }
    }
    cb_.on_track(cb_.userdata, handle);
  }

 private:
  void fire_renegotiation() {
    if (cb_.on_renegotiation_needed) cb_.on_renegotiation_needed(cb_.userdata);
  }
  ReactorPcCallbacks cb_;
  webrtc::Thread* network_thread_ = nullptr;
  webrtc::Thread* worker_thread_ = nullptr;
  // The receivers of this peer connection's received-audio polls.
  std::shared_ptr<ReceivedAudioPolls> polls_ =
      std::make_shared<ReceivedAudioPolls>();
  // One per OnTrack, touched only on the signaling thread. Each receiver
  // holds a raw pointer to its own, and this observer outlives the peer
  // connection and so every receiver it made.
  std::vector<std::unique_ptr<FirstPacketObserver>> first_packet_observers_;
};

// Holds the observer alongside the peer connection. The PC holds a raw pointer
// to the observer, so the observer must outlive it: declare `pc` last so it is
// released first.
struct ReactorPeerConnection {
  std::unique_ptr<ReactorPcObserver> observer;
  webrtc::scoped_refptr<webrtc::PeerConnectionInterface> pc;
  // The factory this connection was created from. GetRtpSenderCapabilities /
  // GetRtpReceiverCapabilities (codec-preference queries) live on the factory,
  // not the connection, so transceiver handles need it too — see
  // ReactorTransceiver::factory.
  webrtc::scoped_refptr<webrtc::PeerConnectionFactoryInterface> factory;
  // The factory's video encoder factory (see ReactorFactory::video_encoders).
  const webrtc::VideoEncoderFactory* video_encoders = nullptr;
  // The factory's network thread, where the SCTP transport lives. The safe
  // crate keeps the factory, and so this thread, alive as long as the
  // connection.
  webrtc::Thread* network_thread = nullptr;
};

// Forwards CreateOffer/CreateAnswer results to C callbacks.
class CreateSdpObserver : public webrtc::CreateSessionDescriptionObserver {
 public:
  CreateSdpObserver(void* userdata,
                    void (*on_success)(void*, const char*, const char*),
                    void (*on_error)(void*, const char*))
      : userdata_(userdata), on_success_(on_success), on_error_(on_error) {}

  void OnSuccess(webrtc::SessionDescriptionInterface* desc) override {
    std::string sdp;
    desc->ToString(&sdp);
    if (on_success_) on_success_(userdata_, desc->type().c_str(), sdp.c_str());
    // OnSuccess transfers ownership of `desc` to us; we don't keep it here.
    delete desc;
  }
  void OnFailure(webrtc::RTCError error) override {
    if (on_error_) on_error_(userdata_, error.message());
  }

 private:
  void* userdata_;
  void (*on_success_)(void*, const char*, const char*);
  void (*on_error_)(void*, const char*);
};

// Forwards SetLocalDescription completion to a C callback (null error = ok).
class SetLocalDescObserver
    : public webrtc::SetLocalDescriptionObserverInterface {
 public:
  SetLocalDescObserver(void* userdata, void (*on_complete)(void*, const char*))
      : userdata_(userdata), on_complete_(on_complete) {}
  void OnSetLocalDescriptionComplete(webrtc::RTCError error) override {
    if (on_complete_)
      on_complete_(userdata_, error.ok() ? nullptr : error.message());
  }

 private:
  void* userdata_;
  void (*on_complete_)(void*, const char*);
};

// Forwards SetRemoteDescription completion to a C callback (null error = ok).
class SetRemoteDescObserver
    : public webrtc::SetRemoteDescriptionObserverInterface {
 public:
  SetRemoteDescObserver(void* userdata, void (*on_complete)(void*, const char*))
      : userdata_(userdata), on_complete_(on_complete) {}
  void OnSetRemoteDescriptionComplete(webrtc::RTCError error) override {
    if (on_complete_)
      on_complete_(userdata_, error.ok() ? nullptr : error.message());
  }

 private:
  void* userdata_;
  void (*on_complete_)(void*, const char*);
};

// Copy a borrowed C string, mapping null to empty.
std::string str_or_empty(const char* s) { return s ? std::string(s) : std::string(); }

// Checks the chain of a TURN-over-TLS server with the caller's `tls_verify`
// (see ReactorRtcConfig). libwebrtc owns it through
// PeerConnectionDependencies::tls_cert_verifier and calls it on the network
// thread when its built-in roots do not verify the chain.
class ReactorTlsCertVerifier : public webrtc::SSLCertificateVerifier {
 public:
  ReactorTlsCertVerifier(int (*verify)(void*, const uint8_t* const*,
                                       const size_t*, size_t),
                         void (*release)(void*), void* userdata)
      : verify_(verify), release_(release), userdata_(userdata) {}
  ~ReactorTlsCertVerifier() override {
    if (release_) release_(userdata_);
  }
  ReactorTlsCertVerifier(const ReactorTlsCertVerifier&) = delete;
  ReactorTlsCertVerifier& operator=(const ReactorTlsCertVerifier&) = delete;

  bool Verify(const webrtc::SSLCertificate& certificate) override {
    webrtc::Buffer der;
    certificate.ToDER(&der);
    // ToDER leaves the buffer empty when the encoding fails.
    if (der.empty()) return false;
    const uint8_t* data = der.data();
    const size_t len = der.size();
    return verify_(userdata_, &data, &len, 1) != 0;
  }

  bool VerifyChain(const webrtc::SSLCertChain& chain) override {
    const size_t count = chain.GetSize();
    if (count == 0) return false;
    std::vector<webrtc::Buffer> ders(count);
    std::vector<const uint8_t*> data(count);
    std::vector<size_t> lens(count);
    for (size_t i = 0; i < count; ++i) {
      chain.Get(i).ToDER(&ders[i]);
      // ToDER leaves the buffer empty when the encoding fails.
      if (ders[i].empty()) return false;
      data[i] = ders[i].data();
      lens[i] = ders[i].size();
    }
    return verify_(userdata_, data.data(), lens.data(), count) != 0;
  }

 private:
  int (*verify_)(void*, const uint8_t* const*, const size_t*, size_t);
  void (*release_)(void*);
  void* userdata_;
};

// Give the caller's TURN-over-TLS verifier to `deps`, or release its userdata
// when there is none to build (see ReactorRtcConfig::tls_release).
void attach_tls_verifier(const ReactorRtcConfig* in,
                         webrtc::PeerConnectionDependencies& deps) {
  if (!in) return;
  if (in->tls_verify) {
    deps.tls_cert_verifier = std::make_unique<ReactorTlsCertVerifier>(
        in->tls_verify, in->tls_release, in->tls_userdata);
  } else if (in->tls_release) {
    in->tls_release(in->tls_userdata);
  }
}

// Release the userdata of a TURN-over-TLS verifier that was never built.
void release_tls_verifier(const ReactorRtcConfig* in) {
  if (in && in->tls_release) in->tls_release(in->tls_userdata);
}

// Apply the caller's configuration to a libwebrtc RTCConfiguration. A null
// `in` keeps the libwebrtc defaults. Credentials travel per server entry, so a
// turn:/turns: URL reaches ice_server_parsing.cc with its username and
// password attached.
void apply_rtc_config(const ReactorRtcConfig* in,
                      webrtc::PeerConnectionInterface::RTCConfiguration& cfg) {
  if (!in) return;

  for (size_t i = 0; i < in->servers_len; ++i) {
    const ReactorIceServer& src = in->servers[i];
    webrtc::PeerConnectionInterface::IceServer srv;
    for (size_t u = 0; u < src.urls_len; ++u) {
      if (src.urls && src.urls[u]) srv.urls.push_back(src.urls[u]);
    }
    if (srv.urls.empty()) continue;
    srv.username = str_or_empty(src.username);
    srv.password = str_or_empty(src.password);
    cfg.servers.push_back(std::move(srv));
  }

  switch (in->ice_transport_type) {
    case 1:  cfg.type = webrtc::PeerConnectionInterface::kRelay;  break;
    case 2:  cfg.type = webrtc::PeerConnectionInterface::kNoHost; break;
    case 3:  cfg.type = webrtc::PeerConnectionInterface::kNone;   break;
    default: cfg.type = webrtc::PeerConnectionInterface::kAll;    break;
  }

  cfg.continual_gathering_policy =
      in->continual_gathering_policy == 1
          ? webrtc::PeerConnectionInterface::GATHER_CONTINUALLY
          : webrtc::PeerConnectionInterface::GATHER_ONCE;

  if (in->min_port > 0 && in->max_port > 0) {
    cfg.set_min_port(in->min_port);
    cfg.set_max_port(in->max_port);
  }

  switch (in->bundle_policy) {
    case 1: cfg.bundle_policy =
                webrtc::PeerConnectionInterface::kBundlePolicyMaxBundle; break;
    case 2: cfg.bundle_policy =
                webrtc::PeerConnectionInterface::kBundlePolicyMaxCompat; break;
    default: break;  // 0 = balanced (libwebrtc default)
  }

  if (in->ice_connection_receiving_timeout_ms > 0)
    cfg.ice_connection_receiving_timeout =
        in->ice_connection_receiving_timeout_ms;

  if (in->ice_check_interval_strong_connectivity_ms > 0)
    cfg.ice_check_interval_strong_connectivity =
        in->ice_check_interval_strong_connectivity_ms;

  switch (in->tcp_candidate_policy) {
    case 1: cfg.tcp_candidate_policy =
                webrtc::PeerConnectionInterface::kTcpCandidatePolicyEnabled;
            break;
    default: break;  // 0 = disabled (libwebrtc default)
  }

  // SNAP (draft-hancke-tsvwg-snap): both ends must set it — the offerer puts
  // its SCTP INIT parameters in the data m-section ("a=sctp-init:"), and the
  // answerer only mirrors them when its own flag is on. With it, the data
  // channel skips the SCTP cookie exchange (two round trips).
  cfg.enable_sctp_snap = in->sctp_snap != 0;
}

// Write a NUL-terminated copy of `msg` into `out`, truncated to `cap` bytes.
// Does nothing when `out` is null or `cap` is not positive. Templated on the
// message type: RTCError::message() returns const char* on some milestones and
// a string_view on others, and both convert to std::string.
template <typename S>
static void write_error(char* out, int cap, const S& msg) {
  if (!out || cap <= 0) return;
  const std::string s(msg);
  const size_t n = std::min(s.size(), static_cast<size_t>(cap) - 1);
  std::memcpy(out, s.data(), n);
  out[n] = '\0';
}

// Safely dereference any optional-like field (absl::optional<T>, std::optional<T>,
// or any bool-convertible + dereferenceable type). Returns a zero-constructed T
// when the field has no value. Avoids naming the concrete optional type, which
// changed from RTCStatsMember<T> to absl::optional<T> in M7907.
template <typename M>
static auto stat_val(const M& m) -> std::decay_t<decltype(*m)> {
  using T = std::decay_t<decltype(*m)>;
  return m ? static_cast<T>(*m) : T{};
}

// Copy an optional stats string into one of ReactorStatEntry's fixed buffers.
// Absent, or too long to fit with its NUL, leaves the buffer empty: a reader
// matches these values against others (a mid against a transceiver's), and a
// truncated one could match something it isn't.
template <size_t N>
static void stat_str(const std::optional<std::string>& m, char (&out)[N]) {
  if (!m || m->size() >= N) return;
  std::memcpy(out, m->data(), m->size());
  out[m->size()] = '\0';
}

// Copy an optional stats string into one of ReactorStatEntry's fixed buffers,
// keeping the first N - 1 bytes of a value too long to fit. Only for a value a
// reader groups by or reads, never one it matches against another, where
// stat_str's drop is the safe choice. The cut counts bytes, so it can split a
// UTF-8 character; the Rust side drops a character split that way.
template <size_t N>
static void stat_str_prefix(const std::optional<std::string>& m, char (&out)[N]) {
  if (!m) return;
  const size_t n = std::min(m->size(), N - 1);
  std::memcpy(out, m->data(), n);
  out[n] = '\0';
}

// Copy the mime type of the codec *codec_id* names. Checked rather than
// assumed, like the other lookups by id: cast_to asserts on the type.
template <size_t N>
static void stat_codec(const webrtc::RTCStatsReport& report,
                       const std::optional<std::string>& codec_id,
                       char (&out)[N]) {
  if (!codec_id) return;
  const webrtc::RTCStats* codec = report.Get(*codec_id);
  if (codec != nullptr && codec->type() == webrtc::RTCCodecStats::kType) {
    stat_str(codec->cast_to<webrtc::RTCCodecStats>().mime_type, out);
  }
}

// Parse the string ICE-pair state to the integer encoding used in
// ReactorStatEntry::pair_state.
template <typename S>
static int parse_pair_state(const S& m) {
  if (!m) return 0;
  const std::string& s = *m;
  if (s == "in-progress") return 1;
  if (s == "failed")      return 2;
  if (s == "succeeded")   return 3;
  if (s == "cancelled")   return 4;
  return 0;  // "waiting" or unknown
}

// Parse RTCDataChannelStats::state to the integer encoding used in
// ReactorStatEntry::data_channel_state, which is the one DataChannelState uses.
template <typename S>
static int parse_data_channel_state(const S& m) {
  if (!m) return 3;
  const std::string& s = *m;
  if (s == "connecting") return 0;
  if (s == "open")       return 1;
  if (s == "closing")    return 2;
  return 3;  // "closed" or unknown
}

// Parse RTCRtpStreamStats::kind to the integer encoding used in
// ReactorStatEntry::stream_kind.
template <typename S>
static int parse_stream_kind(const S& m) {
  if (!m) return -1;
  const std::string& s = *m;
  if (s == "audio") return 0;
  if (s == "video") return 1;
  return -1;
}

// Parse RTCInboundRtpStreamStats::goog_timing_frame_info into the timing_*
// fields. libwebrtc only reports it as the string TimingFrameInfo::ToString()
// writes: fifteen comma-separated integers, in this order —
//   rtp_timestamp, capture_time, encode_start, encode_finish,
//   packetization_finish, pacer_exit, network_timestamp, network2_timestamp,
//   receive_start, receive_finish, decode_start, decode_finish, render_time,
//   is_outlier, is_timer_triggered
// Anything that doesn't parse leaves the entry's timing fields at zero with
// timing_frame_present 0, so a format change shows up as "no timing frame"
// rather than as numbers read from the wrong column.
static void parse_timing_frame_info(const std::string& s, ReactorStatEntry& e) {
  constexpr size_t kFields = 15;
  int64_t v[kFields];
  size_t n = 0;
  const char* p = s.c_str();
  while (n < kFields) {
    char* end = nullptr;
    const long long x = std::strtoll(p, &end, 10);
    if (end == p) return;
    v[n++] = static_cast<int64_t>(x);
    if (*end != ',') break;
    p = end + 1;
  }
  if (n != kFields) return;
  e.timing_frame_present           = 1;
  e.timing_frame_rtp_timestamp     = static_cast<uint32_t>(v[0]);
  e.timing_is_outlier              = v[13] != 0;
  e.timing_is_timer_triggered      = v[14] != 0;
  e.timing_capture_ms              = v[1];
  e.timing_encode_start_ms         = v[2];
  e.timing_encode_finish_ms        = v[3];
  e.timing_packetization_finish_ms = v[4];
  e.timing_pacer_exit_ms           = v[5];
  e.timing_receive_start_ms        = v[8];
  e.timing_receive_finish_ms       = v[9];
  e.timing_decode_start_ms         = v[10];
  e.timing_decode_finish_ms        = v[11];
}

// Parse RTCIceCandidateStats::candidate_type to
// ReactorStatEntry::local_candidate_type.
template <typename S>
static int parse_candidate_type(const S& m) {
  if (!m) return -1;
  const std::string& s = *m;
  if (s == "host")  return 0;
  if (s == "srflx") return 1;
  if (s == "prflx") return 2;
  if (s == "relay") return 3;
  return -1;
}

// Parse RTCIceCandidateStats::relay_protocol to
// ReactorStatEntry::local_relay_protocol. Absent on a candidate that is not
// relayed, which is -1 rather than a protocol nobody is using.
template <typename S>
static int parse_relay_protocol(const S& m) {
  if (!m) return -1;
  const std::string& s = *m;
  if (s == "udp") return 0;
  if (s == "tcp") return 1;
  if (s == "tls") return 2;
  return -1;
}

// Collects a WebRTC stats report and serialises the RTCInboundRtpStreamStats,
// RTCOutboundRtpStreamStats, and RTCIceCandidatePairStats entries into the
// flat C ABI array expected by the safe crate.
//
// Two of the fields are not on the stat being visited and are resolved through
// the report by id: a candidate pair's local candidate type, and an outbound
// stream's round-trip time. Both are flattened onto the entry rather than
// exposed as their own `kind`, so a reader never has to perform the join —
// there is exactly one sensible way to do it and the C ABI is a bad place to
// make a caller express it.
class StatsCallback : public webrtc::RTCStatsCollectorCallback {
 public:
  StatsCallback(void* userdata,
                void (*callback)(void*, const ReactorStatEntry*, int))
      : userdata_(userdata), callback_(callback) {}

  void OnStatsDelivered(
      const webrtc::scoped_refptr<const webrtc::RTCStatsReport>& report)
      override {
    std::vector<ReactorStatEntry> entries;
    if (report) {
      for (const webrtc::RTCStats& stats : *report) {
        ReactorStatEntry e{};
        // `e{}` zeroes everything, and zero is a *meaningful value* for the
        // three enum fields — audio, host, udp. Unknown is -1, so they have to
        // start there or an entry that never learned its kind claims to be an
        // audio stream over a host candidate.
        e.stream_kind          = -1;
        e.local_candidate_type = -1;
        e.local_relay_protocol = -1;
        e.power_efficient      = -1;
        if (stats.type() == webrtc::RTCInboundRtpStreamStats::kType) {
          const auto& s = stats.cast_to<webrtc::RTCInboundRtpStreamStats>();
          e.kind              = 0;
          e.ssrc              = stat_val(s.ssrc);
          e.stream_kind       = parse_stream_kind(s.kind);
          stat_str(s.mid, e.mid);
          stat_codec(*report, s.codec_id, e.codec_mime_type);
          e.packets_received  = stat_val(s.packets_received);
          e.bytes_received    = stat_val(s.bytes_received);
          e.jitter            = stat_val(s.jitter);
          e.packets_lost      = stat_val(s.packets_lost);
          // Feedback this endpoint sent about what it was not receiving.
          e.nack_count        = stat_val(s.nack_count);
          e.pli_count         = stat_val(s.pli_count);
          e.fir_count         = stat_val(s.fir_count);
          e.total_decode_time = stat_val(s.total_decode_time);
          e.frames_per_second = stat_val(s.frames_per_second);
          e.frames_decoded    = stat_val(s.frames_decoded);
          e.frames_dropped    = stat_val(s.frames_dropped);
          e.frame_width       = stat_val(s.frame_width);
          e.frame_height      = stat_val(s.frame_height);
          e.jitter_buffer_delay         = stat_val(s.jitter_buffer_delay);
          e.jitter_buffer_target_delay  = stat_val(s.jitter_buffer_target_delay);
          e.jitter_buffer_minimum_delay = stat_val(s.jitter_buffer_minimum_delay);
          e.jitter_buffer_emitted_count = stat_val(s.jitter_buffer_emitted_count);
          e.total_processing_delay      = stat_val(s.total_processing_delay);
          e.total_samples_received      = stat_val(s.total_samples_received);
          e.concealed_samples           = stat_val(s.concealed_samples);
          e.silent_concealed_samples    = stat_val(s.silent_concealed_samples);
          e.concealment_events          = stat_val(s.concealment_events);
          stat_str_prefix(s.decoder_implementation, e.codec_implementation);
          e.power_efficient = s.power_efficient_decoder
                                  ? (*s.power_efficient_decoder ? 1 : 0)
                                  : -1;
          if (s.goog_timing_frame_info) {
            parse_timing_frame_info(*s.goog_timing_frame_info, e);
          }
          entries.push_back(e);
        } else if (stats.type() == webrtc::RTCOutboundRtpStreamStats::kType) {
          const auto& s = stats.cast_to<webrtc::RTCOutboundRtpStreamStats>();
          e.kind                       = 1;
          e.ssrc                       = stat_val(s.ssrc);
          e.stream_kind                = parse_stream_kind(s.kind);
          stat_str(s.mid, e.mid);
          stat_codec(*report, s.codec_id, e.codec_mime_type);
          e.packets_sent               = stat_val(s.packets_sent);
          e.bytes_sent                 = stat_val(s.bytes_sent);
          e.target_bitrate             = stat_val(s.target_bitrate);
          e.retransmitted_packets_sent = stat_val(s.retransmitted_packets_sent);
          // Feedback the far end sent about what it was not receiving from us.
          // These live on the outbound stats themselves rather than on the
          // remote report below: the sender counts the RTCP it was handed.
          e.nack_count                 = stat_val(s.nack_count);
          e.pli_count                  = stat_val(s.pli_count);
          e.fir_count                  = stat_val(s.fir_count);
          e.frames_per_second          = stat_val(s.frames_per_second);
          e.frames_sent                = stat_val(s.frames_sent);
          e.frame_width                = stat_val(s.frame_width);
          e.frame_height               = stat_val(s.frame_height);
          e.frames_encoded             = stat_val(s.frames_encoded);
          e.total_encode_time          = stat_val(s.total_encode_time);
          e.total_packet_send_delay    = stat_val(s.total_packet_send_delay);
          stat_str_prefix(s.encoder_implementation, e.codec_implementation);
          e.power_efficient = s.power_efficient_encoder
                                  ? (*s.power_efficient_encoder ? 1 : 0)
                                  : -1;
          // round_trip_time was removed from RTCOutboundRtpStreamStats in M7907
          // and the send path's RTT moved to RTCRemoteInboundRtpStreamStats —
          // the receiver's report about us. remote_id points straight at it, so
          // this is a lookup rather than a second pass over the report.
          //
          // It stays absent until the far end has sent an RTCP receiver report,
          // so a zero here means "not measured yet", exactly as it does on the
          // candidate pair.
          if (s.remote_id) {
            const webrtc::RTCStats* remote = report->Get(*s.remote_id);
            if (remote != nullptr &&
                remote->type() == webrtc::RTCRemoteInboundRtpStreamStats::kType) {
              const auto& r =
                  remote->cast_to<webrtc::RTCRemoteInboundRtpStreamStats>();
              e.round_trip_time       = stat_val(r.round_trip_time);
              e.total_round_trip_time = stat_val(r.total_round_trip_time);
              e.fraction_lost         = stat_val(r.fraction_lost);
              // The receiver's own loss count and jitter, which are the send
              // path's. The inbound branch above fills the same fields from
              // our side.
              e.packets_lost          = stat_val(r.packets_lost);
              e.jitter                = stat_val(r.jitter);
            }
          }
          entries.push_back(e);
        } else if (stats.type() == webrtc::RTCIceCandidatePairStats::kType) {
          const auto& s = stats.cast_to<webrtc::RTCIceCandidatePairStats>();
          e.kind                    = 2;
          e.current_round_trip_time = stat_val(s.current_round_trip_time);
          e.total_round_trip_time   = stat_val(s.total_round_trip_time);
          e.priority                = stat_val(s.priority);
          e.pair_state              = parse_pair_state(s.state);
          e.nominated               = stat_val(s.nominated) ? 1 : 0;
          e.writable                = stat_val(s.writable) ? 1 : 0;
          e.available_outgoing_bitrate = stat_val(s.available_outgoing_bitrate);
          e.available_incoming_bitrate = stat_val(s.available_incoming_bitrate);
          // Everything the pair carried, RTCP and data channel included — a
          // wider measure than the per-stream RTP counters, and the one the
          // browser's getStats() derives its bitrates from.
          e.bytes_sent              = stat_val(s.bytes_sent);
          e.bytes_received          = stat_val(s.bytes_received);
          e.packets_sent            = stat_val(s.packets_sent);
          e.pair_packets_received   = stat_val(s.packets_received);
          // The candidate type lives on a separate stat, reached by id. It is
          // what says whether this session is relayed through TURN.
          if (s.local_candidate_id) {
            const webrtc::RTCStats* cand = report->Get(*s.local_candidate_id);
            // Checked, not assumed: cast_to asserts on the type, so an id that
            // named something else would abort the process rather than leave the
            // field unknown.
            if (cand != nullptr &&
                cand->type() == webrtc::RTCLocalIceCandidateStats::kType) {
              const auto& c = cand->cast_to<webrtc::RTCLocalIceCandidateStats>();
              e.local_candidate_type = parse_candidate_type(c.candidate_type);
              e.local_relay_protocol = parse_relay_protocol(c.relay_protocol);
            }
          }
          entries.push_back(e);
        } else if (stats.type() == webrtc::RTCDataChannelStats::kType) {
          const auto& s = stats.cast_to<webrtc::RTCDataChannelStats>();
          e.kind               = 3;
          e.data_channel_id    = s.data_channel_identifier
                                     ? *s.data_channel_identifier
                                     : -1;
          e.data_channel_state = parse_data_channel_state(s.state);
          e.messages_sent      = stat_val(s.messages_sent);
          e.messages_received  = stat_val(s.messages_received);
          e.bytes_sent         = stat_val(s.bytes_sent);
          e.bytes_received     = stat_val(s.bytes_received);
          stat_str(s.label, e.data_channel_label);
          e.data_channel_label_present =
              s.label && s.label->size() < sizeof(e.data_channel_label) ? 1 : 0;
          entries.push_back(e);
        }
      }
    }
    if (callback_)
      callback_(userdata_, entries.data(), static_cast<int>(entries.size()));

    // Matches the extra AddRef taken in reactor_webrtc_peer_connection_get_stats
    // before this object was handed to GetStats(). GetStats() is proxied onto
    // the signaling thread, and nothing in the public API guarantees the real
    // PeerConnection::GetStats body (which takes its own ref) has run by the
    // time GetStats() returns to the caller. Without this extra ref, the
    // caller's local scoped_refptr can drop the last reference and delete
    // `this` before the queued call ever reaches the signaling thread — a
    // use-after-free that only shows up as a rare, timing-dependent segfault.
    Release();
  }

 private:
  void* userdata_;
  void (*callback_)(void*, const ReactorStatEntry*, int);
};

}  // namespace

// APM flags bitmask (OR together to enable processing stages):
//   0x01  echo_canceller (AEC3)
//   0x02  noise_suppression (kHigh when enabled)
//   0x04  gain_controller1 (AGC)
//   0x08  high_pass_filter
//
// Declared outside extern "C": returns a C++ type (scoped_refptr), which MSVC
// rejects inside extern "C" blocks even for static helper functions.
static webrtc::scoped_refptr<webrtc::AudioProcessing> build_apm(int apm_flags) {
  if (apm_flags == 0) return nullptr;  // no processing → true passthrough
  webrtc::AudioProcessing::Config cfg;
  cfg.echo_canceller.enabled    = (apm_flags & 0x01) != 0;
  cfg.noise_suppression.enabled = (apm_flags & 0x02) != 0;
  if (cfg.noise_suppression.enabled)
    cfg.noise_suppression.level =
        webrtc::AudioProcessing::Config::NoiseSuppression::kHigh;
  cfg.gain_controller1.enabled = (apm_flags & 0x04) != 0;
  cfg.high_pass_filter.enabled = (apm_flags & 0x08) != 0;
  return webrtc::BuiltinAudioProcessingBuilder(cfg)
      .Build(webrtc::CreateEnvironment());
}

extern "C" {

// ABI version of this native build. The safe crate asserts compatibility.
unsigned int reactor_webrtc_abi_version() { return 5; }

// Link/run self-test: build the builtin audio + video encoder factories and
// enumerate the codecs they support. Writes a comma-separated, NUL-terminated
// list of codec names into `out` (truncated to `cap`) and returns the total
// count. A non-zero return means real libwebrtc code linked and executed.
int reactor_webrtc_selftest(char* out, int cap) {
  std::string names;
  int count = 0;

  webrtc::scoped_refptr<webrtc::AudioEncoderFactory> audio =
      webrtc::CreateBuiltinAudioEncoderFactory();
  for (const webrtc::AudioCodecSpec& spec : audio->GetSupportedEncoders()) {
    if (!names.empty()) names += ",";
    names += spec.format.name;
    ++count;
  }

  std::unique_ptr<webrtc::VideoEncoderFactory> video =
      webrtc::CreateBuiltinVideoEncoderFactory();
  for (const webrtc::SdpVideoFormat& fmt : video->GetSupportedFormats()) {
    if (!names.empty()) names += ",";
    names += fmt.name;
    ++count;
  }

  if (out && cap > 0) {
    std::strncpy(out, names.c_str(), static_cast<size_t>(cap) - 1);
    out[cap - 1] = '\0';
  }
  return count;
}

// Enable/disable the synthetic ADM's playout pump (no-op for the platform ADM).
void reactor_webrtc_factory_set_adm_playout_enabled(void* factory, int enabled) {
  auto* rf = reinterpret_cast<ReactorFactory*>(factory);
  if (rf && rf->adm) rf->adm->SetPlayoutEnabled(enabled != 0);
}

// Destroy a factory created by reactor_webrtc_factory_create (releases the
// factory, then stops + joins the threads).
void reactor_webrtc_factory_destroy(void* factory) {
  delete reinterpret_cast<ReactorFactory*>(factory);
}

// Create a PeerConnection on `factory`. `config` may be null (libwebrtc
// defaults). `callbacks` may be null. Returns an opaque ReactorPeerConnection*
// (the `PeerConnection` handle), or nullptr. On failure the reason from
// libwebrtc goes into `err` (NUL-terminated, truncated to `err_cap`).
void* reactor_webrtc_peer_connection_create(void* factory,
                                            const ReactorRtcConfig* config,
                                            const ReactorPcCallbacks* callbacks,
                                            char* err, int err_cap) {
  auto* rf = reinterpret_cast<ReactorFactory*>(factory);
  if (!rf || !rf->factory) {
    release_tls_verifier(config);
    write_error(err, err_cap, "invalid peer connection factory");
    return nullptr;
  }

  auto rpc = std::make_unique<ReactorPeerConnection>();
  rpc->factory = rf->factory;
  rpc->video_encoders = rf->video_encoders;
  rpc->network_thread = rf->network_thread.get();
  ReactorPcCallbacks cb{};
  if (callbacks) cb = *callbacks;
  rpc->observer = std::make_unique<ReactorPcObserver>(cb);
  rpc->observer->SetNetworkThread(rpc->network_thread);
  rpc->observer->SetWorkerThread(rf->worker_thread.get());

  webrtc::PeerConnectionInterface::RTCConfiguration rtc_config;
  rtc_config.sdp_semantics = webrtc::SdpSemantics::kUnifiedPlan;
  apply_rtc_config(config, rtc_config);

  webrtc::PeerConnectionDependencies deps(rpc->observer.get());
  // From here libwebrtc owns the verifier, and drops it with `deps` when the
  // create call fails.
  attach_tls_verifier(config, deps);
  auto result =
      rf->factory->CreatePeerConnectionOrError(rtc_config, std::move(deps));
  if (!result.ok()) {
    write_error(err, err_cap, result.error().message());
    return nullptr;
  }
  rpc->pc = result.MoveValue();
  return rpc.release();
}

// Close + destroy a PeerConnection.
void reactor_webrtc_peer_connection_destroy(void* pc) {
  auto* rpc = reinterpret_cast<ReactorPeerConnection*>(pc);
  if (rpc && rpc->pc) rpc->pc->Close();
  delete rpc;
}

// Set aggregate bitrate limits on the peer connection. Use -1 for any field
// that should keep the libwebrtc default.
//
//   min_bps   — floor handed to the congestion controller; it will not drop
//               below this even when the network estimate is very low.
//   start_bps — initial encoder target; libwebrtc defaults to ~300 kbps,
//               which causes a slow ramp-up; set to your expected steady-state
//               for streaming (e.g. 4 000 000 for 4 Mbps targets).
//   max_bps   — ceiling; the GCC algorithm will not allocate above this.
//
// All values are in bits per second.
// Returns 0 on success, -1 on error (message written to err/err_cap).
int reactor_webrtc_peer_connection_set_bitrate(void* pc,
                                               int min_bps,
                                               int start_bps,
                                               int max_bps,
                                               char* err,
                                               int err_cap) {
  auto* rpc = reinterpret_cast<ReactorPeerConnection*>(pc);
  if (!rpc || !rpc->pc) {
    write_error(err, err_cap, "no peer connection");
    return -1;
  }
  webrtc::BitrateSettings s;
  if (min_bps   > 0) s.min_bitrate_bps   = min_bps;
  if (start_bps > 0) s.start_bitrate_bps = start_bps;
  if (max_bps   > 0) s.max_bitrate_bps   = max_bps;
  auto result = rpc->pc->SetBitrate(s);
  if (!result.ok()) {
    write_error(err, err_cap, result.message());
    return -1;
  }
  return 0;
}

// Create an offer. The result is delivered asynchronously on the signaling
// thread to exactly one of the callbacks.
void reactor_webrtc_peer_connection_create_offer(
    void* pc, void* userdata,
    void (*on_success)(void* userdata, const char* type, const char* sdp),
    void (*on_error)(void* userdata, const char* message)) {
  auto* rpc = reinterpret_cast<ReactorPeerConnection*>(pc);
  if (!rpc || !rpc->pc) {
    if (on_error) on_error(userdata, "no peer connection");
    return;
  }
  auto observer =
      webrtc::make_ref_counted<CreateSdpObserver>(userdata, on_success, on_error);
  webrtc::PeerConnectionInterface::RTCOfferAnswerOptions options;
  rpc->pc->CreateOffer(observer.get(), options);
}

// Create an answer (current signaling state must have a remote offer). Result
// delivered like create_offer.
void reactor_webrtc_peer_connection_create_answer(
    void* pc, void* userdata,
    void (*on_success)(void* userdata, const char* type, const char* sdp),
    void (*on_error)(void* userdata, const char* message)) {
  auto* rpc = reinterpret_cast<ReactorPeerConnection*>(pc);
  if (!rpc || !rpc->pc) {
    if (on_error) on_error(userdata, "no peer connection");
    return;
  }
  auto observer =
      webrtc::make_ref_counted<CreateSdpObserver>(userdata, on_success, on_error);
  webrtc::PeerConnectionInterface::RTCOfferAnswerOptions options;
  rpc->pc->CreateAnswer(observer.get(), options);
}

// Parse (type, sdp) and apply it as the local description. `on_complete` fires
// once with a null error on success.
void reactor_webrtc_peer_connection_set_local_description(
    void* pc, const char* type, const char* sdp, void* userdata,
    void (*on_complete)(void* userdata, const char* error)) {
  auto* rpc = reinterpret_cast<ReactorPeerConnection*>(pc);
  if (!rpc || !rpc->pc) {
    if (on_complete) on_complete(userdata, "no peer connection");
    return;
  }
  const std::optional<webrtc::SdpType> t =
      webrtc::SdpTypeFromString(type ? type : "");
  if (!t) {
    if (on_complete) on_complete(userdata, "invalid sdp type");
    return;
  }
  std::unique_ptr<webrtc::SessionDescriptionInterface> desc =
      webrtc::CreateSessionDescription(*t, sdp ? sdp : "");
  if (!desc) {
    if (on_complete) on_complete(userdata, "failed to parse sdp");
    return;
  }
  rpc->pc->SetLocalDescription(
      std::move(desc),
      webrtc::make_ref_counted<SetLocalDescObserver>(userdata, on_complete));
}

// Parse (type, sdp) and apply it as the remote description.
void reactor_webrtc_peer_connection_set_remote_description(
    void* pc, const char* type, const char* sdp, void* userdata,
    void (*on_complete)(void* userdata, const char* error)) {
  auto* rpc = reinterpret_cast<ReactorPeerConnection*>(pc);
  if (!rpc || !rpc->pc) {
    if (on_complete) on_complete(userdata, "no peer connection");
    return;
  }
  const std::optional<webrtc::SdpType> t =
      webrtc::SdpTypeFromString(type ? type : "");
  if (!t) {
    if (on_complete) on_complete(userdata, "invalid sdp type");
    return;
  }
  std::unique_ptr<webrtc::SessionDescriptionInterface> desc =
      webrtc::CreateSessionDescription(*t, sdp ? sdp : "");
  if (!desc) {
    if (on_complete) on_complete(userdata, "failed to parse sdp");
    return;
  }
  rpc->pc->SetRemoteDescription(
      std::move(desc),
      webrtc::make_ref_counted<SetRemoteDescObserver>(userdata, on_complete));
}

// Add a remote ICE candidate (from the peer's OnIceCandidate). `on_complete`
// fires once with a null error on success. An empty `candidate` string is the
// end-of-candidates marker (RFC 8838): it succeeds without reaching
// CreateIceCandidate, which rejects it, and this libwebrtc has nothing that
// consumes a remote end-of-candidates indication (crbug.com/935898) — so the
// marker is a no-op at the ICE layer.
void reactor_webrtc_peer_connection_add_ice_candidate(
    void* pc, const char* sdp_mid, int sdp_mline_index, const char* candidate,
    void* userdata, void (*on_complete)(void* userdata, const char* error)) {
  auto* rpc = reinterpret_cast<ReactorPeerConnection*>(pc);
  if (!rpc || !rpc->pc) {
    if (on_complete) on_complete(userdata, "no peer connection");
    return;
  }
  const std::string cand_str(candidate ? candidate : "");
  if (cand_str.empty()) {
    if (on_complete) on_complete(userdata, nullptr);
    return;
  }
  webrtc::SdpParseError err;
  std::unique_ptr<webrtc::IceCandidate> cand(webrtc::CreateIceCandidate(
      sdp_mid ? sdp_mid : "", sdp_mline_index, cand_str, &err));
  if (!cand) {
    if (on_complete) on_complete(userdata, err.description.c_str());
    return;
  }
  rpc->pc->AddIceCandidate(
      std::move(cand), [userdata, on_complete](webrtc::RTCError error) {
        if (on_complete)
          on_complete(userdata, error.ok() ? nullptr : error.message());
      });
}

// Create a (negotiated-by-SDP) data channel. Returns an opaque DataChannel
// handle (a heap scoped_refptr) or nullptr.
void* reactor_webrtc_peer_connection_create_data_channel(void* pc,
                                                         const char* label) {
  auto* rpc = reinterpret_cast<ReactorPeerConnection*>(pc);
  if (!rpc || !rpc->pc) return nullptr;
  webrtc::DataChannelInit init;
  auto result = rpc->pc->CreateDataChannelOrError(label ? label : "", &init);
  if (!result.ok()) return nullptr;
  auto* h = new ReactorDataChannel{result.MoveValue(), nullptr};
  h->network_thread = rpc->network_thread;
  return h;
}

// Send bytes over a data channel. Returns 1 on success, 0 on failure.
int reactor_webrtc_data_channel_send(void* data_channel, const uint8_t* data,
                                     size_t len, int binary) {
  auto* h = reinterpret_cast<ReactorDataChannel*>(data_channel);
  if (!h || !h->channel) return 0;
  webrtc::CopyOnWriteBuffer buffer(data, len);
  return h->channel->Send(webrtc::DataBuffer(buffer, binary != 0)) ? 1 : 0;
}

// Send bytes and read the channel's buffered amount after the send, in one
// trip to the network thread. Through the proxy each is its own blocking call;
// called on the network thread, both run inline. Returns 1 on success, 0 on
// failure; `buffered_after` (may be null) receives the amount either way.
int reactor_webrtc_data_channel_send_measured(void* data_channel, const uint8_t* data,
                                              size_t len, int binary,
                                              uint64_t* buffered_after) {
  auto* h = reinterpret_cast<ReactorDataChannel*>(data_channel);
  if (!h || !h->channel) return 0;
  webrtc::CopyOnWriteBuffer buffer(data, len);
  bool ok = false;
  uint64_t amount = 0;
  auto send = [&] {
    ok = h->channel->Send(webrtc::DataBuffer(buffer, binary != 0));
    amount = h->channel->buffered_amount();
  };
  // Already on the network thread (the pump of a channel whose callbacks run
  // there), run inline, as libwebrtc's own proxy does: a BlockingCall from a
  // thread to itself trips IsInvokeToThreadAllowed in builds with DCHECKs.
  if (h->network_thread && !h->network_thread->IsCurrent()) {
    h->network_thread->BlockingCall(send);
  } else {
    send();
  }
  if (buffered_after) *buffered_after = amount;
  return ok ? 1 : 0;
}

// Register callbacks for a data channel.
// `on_message(userdata, data, len, binary)` fires per message.
// `on_state_change(userdata, state)` fires on all state transitions;
//   state: 0=Connecting 1=Open 2=Closing 3=Closed.
// `on_buffered_amount_low(userdata)` fires when buffered_amount drops at or
//   below the threshold set by reactor_webrtc_data_channel_set_low_threshold.
// Any pointer may be null. Replaces any previously registered observer.
// `on_network_thread` nonzero: the callbacks run on the network thread, where
// the events happen; 0: on the signaling thread, as upstream does by default.
void reactor_webrtc_data_channel_register_observer(
    void* data_channel, void* userdata,
    void (*on_message)(void*, const uint8_t*, size_t, int),
    void (*on_state_change)(void*, int),
    void (*on_buffered_amount_low)(void*), int on_network_thread) {
  auto* h = reinterpret_cast<ReactorDataChannel*>(data_channel);
  if (!h || !h->channel) return;
  if (h->observer) h->channel->UnregisterObserver();
  h->observer = std::make_unique<ReactorDcObserver>(
      h->channel.get(), userdata, on_message, on_state_change,
      on_buffered_amount_low, h->low_threshold, on_network_thread != 0);
  h->channel->RegisterObserver(h->observer.get());
}

// Returns the number of bytes currently queued for sending.
uint64_t reactor_webrtc_data_channel_buffered_amount(void* data_channel) {
  auto* h = reinterpret_cast<ReactorDataChannel*>(data_channel);
  if (!h || !h->channel) return 0;
  return h->channel->buffered_amount();
}

// Copies the channel label into `out` (NUL-terminated, capped at `cap`).
// Returns the label length (may exceed cap if truncated), or -1 on error.
int reactor_webrtc_data_channel_label(void* data_channel, char* out, int cap) {
  auto* h = reinterpret_cast<ReactorDataChannel*>(data_channel);
  if (!h || !h->channel || !out || cap <= 0) return -1;
  const std::string& label = h->channel->label();
  int n = static_cast<int>(label.size());
  int copy = std::min(n, cap - 1);
  std::memcpy(out, label.data(), copy);
  out[copy] = '\0';
  return n;
}

// Returns the current channel state: 0=Connecting 1=Open 2=Closing 3=Closed.
int reactor_webrtc_data_channel_state(void* data_channel) {
  auto* h = reinterpret_cast<ReactorDataChannel*>(data_channel);
  if (!h || !h->channel) return 3;
  switch (h->channel->state()) {
    case webrtc::DataChannelInterface::kConnecting: return 0;
    case webrtc::DataChannelInterface::kOpen:       return 1;
    case webrtc::DataChannelInterface::kClosing:    return 2;
    default:                                        return 3;
  }
}

// 1 when the channel delivers in order, 0 when unordered (or on error).
int reactor_webrtc_data_channel_ordered(void* data_channel) {
  auto* h = reinterpret_cast<ReactorDataChannel*>(data_channel);
  if (!h || !h->channel) return 0;
  return h->channel->ordered() ? 1 : 0;
}

// 1 when the channel retransmits until delivery: neither maxRetransmits nor
// maxPacketLifeTime is set. 0 when partially reliable (or on error).
int reactor_webrtc_data_channel_reliable(void* data_channel) {
  auto* h = reinterpret_cast<ReactorDataChannel*>(data_channel);
  if (!h || !h->channel) return 0;
  return (!h->channel->maxRetransmitsOpt() && !h->channel->maxPacketLifeTime())
             ? 1
             : 0;
}

// Start closing the channel. libwebrtc still sends what it has buffered.
void reactor_webrtc_data_channel_close(void* data_channel) {
  auto* h = reinterpret_cast<ReactorDataChannel*>(data_channel);
  if (h && h->channel) h->channel->Close();
}

// Sets the buffered-amount-low threshold. on_buffered_amount_low fires when
// the buffered amount drops to this value or below after a send.
// M7907 removed SetBufferedAmountLowThreshold from the public API; the
// threshold is tracked in ReactorDataChannel/ReactorDcObserver instead.
void reactor_webrtc_data_channel_set_low_threshold(void* data_channel,
                                                    uint64_t threshold) {
  auto* h = reinterpret_cast<ReactorDataChannel*>(data_channel);
  if (!h) return;
  h->low_threshold = threshold;
  if (h->observer) h->observer->SetLowThreshold(threshold);
}

// Destroy a DataChannel handle (unregisters its observer, releases the channel).
void reactor_webrtc_data_channel_destroy(void* data_channel) {
  auto* h = reinterpret_cast<ReactorDataChannel*>(data_channel);
  if (h && h->channel && h->observer) h->channel->UnregisterObserver();
  delete h;
}

// ── Video tracks ──────────────────────────────────────────────────────────────

// Create a local video track backed by a push-able source. Returns an opaque
// MediaStreamTrack handle (free with reactor_webrtc_media_stream_track_destroy)
// or nullptr.
void* reactor_webrtc_video_track_create(void* factory, const char* id) {
  auto* rf = reinterpret_cast<ReactorFactory*>(factory);
  if (!rf || !rf->factory) return nullptr;
  auto handle = std::make_unique<ReactorMediaStreamTrack>();
  handle->source = webrtc::make_ref_counted<FrameSource>();
  handle->track = rf->factory->CreateVideoTrack(handle->source, id ? id : "");
  if (!handle->track) return nullptr;
  return handle.release();
}

// Push a BGRA frame (width*height*4 bytes) into a local video track's source.
// Converted to I420 and timestamped here.
// Returns the current monotonic clock in microseconds — the same epoch used
// by VideoFrame::set_timestamp_us and EncodedImage::CaptureTime(). On Apple
// platforms it counts from the process's first reading (SystemTimeNanos above).
int64_t reactor_webrtc_time_micros() { return webrtc::TimeMicros(); }

// Push a frame of `pixel_format` (0 = BGRA, width*height*4 bytes; 1 = RGB24,
// width*height*3 bytes, R,G,B in memory) with a caller-supplied capture
// timestamp, so Rust can key per-frame metadata by that timestamp. Converted
// to I420 here; an unknown format pushes nothing.
void reactor_webrtc_video_track_push_frame_format_ts(void* track,
                                                     const uint8_t* pixels,
                                                     int width, int height,
                                                     int64_t capture_time_us,
                                                     int pixel_format) {
  auto* h = reinterpret_cast<ReactorMediaStreamTrack*>(track);
  if (!h || !h->source || !pixels || width <= 0 || height <= 0) return;
  if (pixel_format != kPixelFormatBgra && pixel_format != kPixelFormatRgb24)
    return;
  webrtc::scoped_refptr<webrtc::I420Buffer> buffer =
      webrtc::I420Buffer::Create(width, height);
  if (pixel_format == kPixelFormatRgb24) {
    // libyuv "RAW" is R,G,B in memory == our RGB24 byte order. Expanded to
    // BGRA first: the libyuv built into libwebrtc reads RAWToI420's input as
    // B,G,R, which turns red into blue, while RAWToARGB reads it as R,G,B.
    std::vector<uint8_t> bgra(static_cast<size_t>(width) * height * 4);
    libyuv::RAWToARGB(pixels, width * 3, bgra.data(), width * 4, width, height);
    libyuv::ARGBToI420(bgra.data(), width * 4, buffer->MutableDataY(),
                       buffer->StrideY(), buffer->MutableDataU(),
                       buffer->StrideU(), buffer->MutableDataV(),
                       buffer->StrideV(), width, height);
  } else {
    // libyuv "ARGB" is B,G,R,A in memory == our BGRA byte order.
    libyuv::ARGBToI420(pixels, width * 4, buffer->MutableDataY(),
                       buffer->StrideY(), buffer->MutableDataU(),
                       buffer->StrideU(), buffer->MutableDataV(),
                       buffer->StrideV(), width, height);
  }
  webrtc::VideoFrame frame = webrtc::VideoFrame::Builder()
                                 .set_video_frame_buffer(buffer)
                                 .set_timestamp_us(capture_time_us)
                                 .build();
  h->source->PushFrame(frame);
}

// Like reactor_webrtc_video_track_push_frame but uses a caller-supplied
// capture timestamp so Rust can key per-frame metadata by that timestamp.
void reactor_webrtc_video_track_push_frame_ts(void* track, const uint8_t* bgra,
                                              int width, int height,
                                              int64_t capture_time_us) {
  reactor_webrtc_video_track_push_frame_format_ts(
      track, bgra, width, height, capture_time_us, kPixelFormatBgra);
}

void reactor_webrtc_video_track_push_frame(void* track, const uint8_t* bgra,
                                           int width, int height) {
  reactor_webrtc_video_track_push_frame_ts(track, bgra, width, height,
                                           webrtc::TimeMicros());
}

// Add a (local) audio or video track to the peer connection, creating a
// sendrecv transceiver. Returns 1 on success, 0 on failure.
int reactor_webrtc_peer_connection_add_track(void* pc, void* track) {
  auto* rpc = reinterpret_cast<ReactorPeerConnection*>(pc);
  auto* h = reinterpret_cast<ReactorMediaStreamTrack*>(track);
  if (!rpc || !rpc->pc || !h || !h->track) return 0;
  return rpc->pc->AddTrack(h->track, {kReactorStreamId}).ok() ? 1 : 0;
}

// Per-track audio-creation options. ABI-versioned: `size` MUST be
// sizeof(ReactorAudioTrackOptions); future fields only ever get appended
// (callers zero-fill, so appended defaults are the zero value).
//
// `source`: 0 = the factory's ADM — the platform mic, or the synthetic pipe
//   shared by all ADM-sourced tracks (feed with
//   reactor_webrtc_factory_push_audio_frame);
//           1 = a per-track LocalAudioSource, independent of the ADM — feed
//   with reactor_webrtc_audio_track_push_pcm. (The mic-vs-push
//   coexistence scenario is this: platform ADM track for the mic next to a
//   LocalAudioSource track for the music.)
// The processing flags are constraints on the created source, tri-state:
// -1 leaves the libwebrtc/APM default, 0 forces off, 1 forces on. They map
// to cricket::AudioOptions and are meaningful only for ADM sources — a
// LocalAudioSource never hears the room, so they are not applied there.
struct ReactorAudioTrackOptions {
  uint32_t size;
  int      source;             // 0 = factory ADM, 1 = per-track local source
  int      echo_cancellation;  // -1 unset | 0 off | 1 on
  int      noise_suppression;  // -1 unset | 0 off | 1 on
  int      auto_gain_control;  // -1 unset | 0 off | 1 on
  int      high_pass_filter;   // -1 unset | 0 off | 1 on
};

// Create a local audio track per `opts` (required; returns nullptr on a null
// or undersized struct — there is no error channel here by design).
void* reactor_webrtc_audio_track_create(void* factory, const char* id,
                                         const ReactorAudioTrackOptions* opts) {
  auto* rf = reinterpret_cast<ReactorFactory*>(factory);
  if (!rf || !rf->factory) return nullptr;
  if (!opts || opts->size < sizeof(ReactorAudioTrackOptions)) return nullptr;
  if (opts->source < 0 || opts->source > 1) return nullptr;

  webrtc::AudioOptions ao;
  auto tristate = [](int v) -> std::optional<bool> {
    return v < 0 ? std::nullopt : std::optional<bool>(v != 0);
  };
  ao.echo_cancellation = tristate(opts->echo_cancellation);
  ao.noise_suppression = tristate(opts->noise_suppression);
  ao.auto_gain_control = tristate(opts->auto_gain_control);
  ao.highpass_filter   = tristate(opts->high_pass_filter);

  auto handle = std::make_unique<ReactorMediaStreamTrack>();
  webrtc::scoped_refptr<webrtc::AudioSourceInterface> source;
  if (opts->source == 1) {
    auto local = LocalAudioSource::Create();
    handle->audio_source = local;
    source = local;
  } else {
    source = rf->factory->CreateAudioSource(ao);
  }
  handle->track = rf->factory->CreateAudioTrack(id ? id : "", source.get());
  if (!handle->track) return nullptr;
  return handle.release();
}

// Like reactor_webrtc_audio_track_push_pcm but stamps the frame with a
// caller-supplied absolute capture time (ms, same epoch as
// reactor_webrtc_time_micros), so audio and video captured together can be
// timestamped together. Pass 0 to leave the capture time unknown.
void reactor_webrtc_audio_track_push_pcm_ts(void* track, const int16_t* pcm,
                                            int samples_per_channel,
                                            int sample_rate, int channels,
                                            int64_t capture_time_ms) {
  auto* h = reinterpret_cast<ReactorMediaStreamTrack*>(track);
  if (!h || !h->audio_source || !pcm || samples_per_channel <= 0 || channels <= 0)
    return;
  h->audio_source->PushPcm(pcm, samples_per_channel, sample_rate, channels,
                           capture_time_ms);
}

// Push interleaved int16 PCM directly to a local audio track that was created
// with a LocalAudioSource (ReactorAudioTrackOptions.source == 1). No-op on tracks
// backed by the factory ADM.
void reactor_webrtc_audio_track_push_pcm(void* track, const int16_t* pcm,
                                         int samples_per_channel,
                                         int sample_rate, int channels) {
  reactor_webrtc_audio_track_push_pcm_ts(track, pcm, samples_per_channel,
                                         sample_rate, channels,
                                         /*capture_time_ms=*/0);
}

// Deliver interleaved int16 PCM to the factory's ADM (shared by all local audio
// tracks). `samples_per_channel` is the frame count (e.g. 480 for 10ms@48kHz).
void reactor_webrtc_factory_push_audio_frame(void* factory, const int16_t* pcm,
                                             int samples_per_channel,
                                             int sample_rate, int channels) {
  auto* rf = reinterpret_cast<ReactorFactory*>(factory);
  if (!rf || !rf->adm || samples_per_channel <= 0 || channels <= 0) return;
  rf->adm->PushPcm(pcm, static_cast<size_t>(samples_per_channel),
                   static_cast<uint32_t>(sample_rate),
                   static_cast<size_t>(channels));
}

// Attach a frame sink to a (received) audio track. `on_audio(userdata,
// sample_rate, channels, frames)` fires per 10ms block until destroyed.
//
// Removes any previously registered sink from the track *before* destroying
// it: AddSink for a new pointer does not implicitly detach a different one
// already registered, so replacing `h->audio_sink` first and adding the new
// sink after would leave the broadcaster holding a dangling pointer to the
// just-freed old `AudioFrameSink` — a use-after-free the next time it fires,
// reachable even from one caller re-attaching sequentially, no concurrency
// required. `RemoveSink` shares the broadcaster's own lock with delivery, so
// it also waits out any delivery already in progress on the old sink.
void reactor_webrtc_audio_track_add_sink(
    void* track, void* userdata,
    void (*on_audio)(void*, const int16_t*, int, int, int)) {
  auto* h = reinterpret_cast<ReactorMediaStreamTrack*>(track);
  if (!h || !h->track) {
    if (audio_debug()) fprintf(stderr, "[reactor-webrtc] add_audio_sink: null track\n");
    return;
  }
  if (h->track->kind() != "audio") {
    if (audio_debug())
      fprintf(stderr, "[reactor-webrtc] add_audio_sink: track kind=%s (not audio) — skipped\n",
              h->track->kind().c_str());
    return;
  }
  auto* at = static_cast<webrtc::AudioTrackInterface*>(h->track.get());
  if (h->audio_sink) at->RemoveSink(h->audio_sink.get());
  h->audio_sink =
      std::make_unique<AudioFrameSink>(userdata, on_audio, h->received_audio);
  at->AddSink(h->audio_sink.get());
  if (audio_debug())
    fprintf(stderr,
            "[reactor-webrtc] add_audio_sink: AddSink OK (track=%p enabled=%d state=%d)\n",
            static_cast<void*>(at), at->enabled(), static_cast<int>(at->state()));
}

// Attach a frame sink to a (video) track. `on_frame(userdata, pixels, width,
// height, ssrc, rtp_timestamp, convert_ns)` fires per decoded frame, its
// pixels in `pixel_format` (0 = BGRA, width*height*4 bytes; 1 = RGB24,
// width*height*3 bytes, R,G,B in memory); `convert_ns` is how long the sink
// took from libwebrtc handing it the frame to the call, its conversion to that
// format included, in nanoseconds. The sink lives until the track handle is
// destroyed.
//
// Same ordering requirement as the audio sink above: `AddOrUpdateSink` only
// updates in place when the pointer already registered is the *same*
// pointer; for a fresh `FrameSink` it is added alongside whatever is already
// there. Detach the old one first, or replacing `h->sink` destroys a
// `FrameSink` the broadcaster still holds and calls into.
void reactor_webrtc_video_track_add_sink_format(
    void* track, void* userdata,
    void (*on_frame)(void*, const uint8_t*, int, int, uint32_t, uint32_t, int64_t),
    int pixel_format) {
  auto* h = reinterpret_cast<ReactorMediaStreamTrack*>(track);
  if (!h || !h->track || h->track->kind() != "video") return;
  auto* vt = static_cast<webrtc::VideoTrackInterface*>(h->track.get());
  if (h->sink) vt->RemoveSink(h->sink.get());
  h->sink = std::make_unique<FrameSink>(userdata, on_frame, pixel_format);
  vt->AddOrUpdateSink(h->sink.get(), webrtc::VideoSinkWants());
}

// reactor_webrtc_video_track_add_sink_format with BGRA frames.
void reactor_webrtc_video_track_add_sink(
    void* track, void* userdata,
    void (*on_frame)(void*, const uint8_t*, int, int, uint32_t, uint32_t, int64_t)) {
  reactor_webrtc_video_track_add_sink_format(track, userdata, on_frame,
                                             kPixelFormatBgra);
}

// Kind of a track handle: 0 = audio, 1 = video, -1 = unknown.
int reactor_webrtc_media_stream_track_kind(void* track) {
  auto* h = reinterpret_cast<ReactorMediaStreamTrack*>(track);
  if (!h || !h->track) return -1;
  const std::string kind = h->track->kind();
  if (kind == "audio") return 0;
  if (kind == "video") return 1;
  return -1;
}

// ── Transceivers ──────────────────────────────────────────────────────────────

// Add a transceiver of `media_kind` (0=audio, 1=video) with `direction`
// (0=sendrecv, 1=sendonly, 2=recvonly, 3=inactive). Returns an opaque
// RtpTransceiver handle (free with reactor_webrtc_rtp_transceiver_destroy).
void* reactor_webrtc_peer_connection_add_transceiver(void* pc, int media_kind,
                                                     int direction) {
  auto* rpc = reinterpret_cast<ReactorPeerConnection*>(pc);
  if (!rpc || !rpc->pc) return nullptr;
  webrtc::MediaType mt =
      media_kind == 0 ? webrtc::MediaType::AUDIO : webrtc::MediaType::VIDEO;
  webrtc::RtpTransceiverInit init;
  init.direction = static_cast<webrtc::RtpTransceiverDirection>(direction);
  auto result = rpc->pc->AddTransceiver(mt, init);
  if (!result.ok()) return nullptr;
  return new ReactorTransceiver{result.MoveValue(), rpc->factory,
                                rpc->video_encoders};
}

// Number of transceivers on the peer connection (post-negotiation this
// includes ones auto-created from the remote description).
int reactor_webrtc_peer_connection_transceiver_count(void* pc) {
  auto* rpc = reinterpret_cast<ReactorPeerConnection*>(pc);
  if (!rpc || !rpc->pc) return 0;
  return static_cast<int>(rpc->pc->GetTransceivers().size());
}

// Return a new owned handle to the transceiver at `index`
// (free with reactor_webrtc_rtp_transceiver_destroy), or null if out of range.
void* reactor_webrtc_peer_connection_get_transceiver(void* pc, int index) {
  auto* rpc = reinterpret_cast<ReactorPeerConnection*>(pc);
  if (!rpc || !rpc->pc || index < 0) return nullptr;
  auto tcs = rpc->pc->GetTransceivers();
  if (static_cast<size_t>(index) >= tcs.size()) return nullptr;
  return new ReactorTransceiver{tcs[static_cast<size_t>(index)], rpc->factory,
                                rpc->video_encoders};
}

// Media kind of a transceiver: 0 = audio, 1 = video, -1 = unknown.
int reactor_webrtc_rtp_transceiver_media_kind(void* transceiver) {
  auto* h = reinterpret_cast<ReactorTransceiver*>(transceiver);
  if (!h || !h->tc) return -1;
  switch (h->tc->media_type()) {
    case webrtc::MediaType::AUDIO:
      return 0;
    case webrtc::MediaType::VIDEO:
      return 1;
    default:
      return -1;
  }
}

// Write the transceiver's mid into `out` (NUL-terminated, capped at `cap`).
// Returns the mid length, or -1 if there is no mid yet (before SLD).
int reactor_webrtc_rtp_transceiver_mid(void* transceiver, char* out, int cap) {
  auto* h = reinterpret_cast<ReactorTransceiver*>(transceiver);
  if (!h || !h->tc) return -1;
  const std::optional<std::string> mid = h->tc->mid();
  if (!mid) return -1;
  if (out && cap > 0) {
    std::strncpy(out, mid->c_str(), static_cast<size_t>(cap) - 1);
    out[cap - 1] = '\0';
  }
  return static_cast<int>(mid->size());
}

// Attach (or clear, with null) a local track on the transceiver's sender.
// Returns 1 on success, 0 on failure.
//
// An attached track joins kReactorStreamId, matching what AddTrack publishes,
// so a sender wired up through a transceiver signals a real msid instead of
// "a=msid:-". The next create_offer/create_answer carries it. SetStreams shares
// SetTrack's signaling-thread contract, so it adds no threading obligation of
// its own.
int reactor_webrtc_rtp_transceiver_set_track(void* transceiver, void* track) {
  auto* h = reinterpret_cast<ReactorTransceiver*>(transceiver);
  if (!h || !h->tc) return 0;
  auto* t = reinterpret_cast<ReactorMediaStreamTrack*>(track);
  webrtc::MediaStreamTrackInterface* raw = (t && t->track) ? t->track.get() : nullptr;
  auto sender = h->tc->sender();
  if (!sender || !sender->SetTrack(raw)) return 0;
  if (raw) {
    // Only when it would change something: SetStreams signals
    // negotiation-needed, and a replaceTrack on an established connection
    // already carries the id its predecessor was published under.
    const std::vector<std::string> ids = sender->stream_ids();
    if (ids.size() != 1 || ids[0] != kReactorStreamId) {
      sender->SetStreams({kReactorStreamId});
    }
  }
  return 1;
}

// Set the transceiver's direction. direction: 0=sendrecv, 1=sendonly,
// 2=recvonly, 3=inactive. Returns 1 on success, 0 on failure.
int reactor_webrtc_rtp_transceiver_set_direction(void* transceiver, int direction) {
  auto* h = reinterpret_cast<ReactorTransceiver*>(transceiver);
  if (!h || !h->tc) return 0;
  auto dir = static_cast<webrtc::RtpTransceiverDirection>(direction);
  auto err = h->tc->SetDirectionWithError(dir);
  return err.ok() ? 1 : 0;
}

// Reorder this video transceiver's codec preferences so entries matching
// `codec_names` (libwebrtc codec names such as "VP8"/"VP9"/"AV1"/"H264"/
// "H265", most preferred first) sort ahead of every other codec. Nothing is
// dropped: codecs not named in the list, and every retransmission/RED/FEC
// entry, keep their original relative order after the preferred ones — so
// retransmission stays associated with its codec and negotiation never
// loses a capability the endpoint actually has. Takes effect on the next
// create_offer()/create_answer() for this transceiver's m-section. Returns
// 1 on success, 0 on failure (not a video transceiver, or libwebrtc
// rejected the result).
int reactor_webrtc_rtp_transceiver_set_video_codec_preferences(
    void* transceiver, const char* const* codec_names, int codecs_len) {
  auto* h = reinterpret_cast<ReactorTransceiver*>(transceiver);
  if (!h || !h->tc || !h->factory) return 0;
  if (h->tc->media_type() != webrtc::MediaType::VIDEO) return 0;

  // Sender capabilities alone, not a union with GetRtpReceiverCapabilities:
  // the two lists can carry the *same* codec with different
  // `scalability_modes` (an encode-only concept), which compare unequal under
  // RtpCodecCapability::operator==. Unioning them would let one codec's
  // sender and receiver variants both through, and libwebrtc can assign them
  // the same payload type — a real "Duplicate payload type in codec list"
  // negotiation failure, not just a cosmetic one.
  webrtc::RtpCapabilities caps =
      h->factory->GetRtpSenderCapabilities(webrtc::MediaType::VIDEO);

  std::vector<webrtc::RtpCodecCapability> ordered;
  ordered.reserve(caps.codecs.size());
  std::vector<bool> used(caps.codecs.size(), false);
  // A named codec the factory's list lacks may still be one the connection
  // offers: libwebrtc lists the factory's capabilities once, when the factory
  // is created, and the H264 and H265 a custom encoder slot adds exist only
  // once the slot does. The connection lists its codecs when it is created,
  // so it has them if the slot existed by then. Each such codec is taken from
  // the encoder factory's current formats, which libwebrtc matches against
  // the connection's codecs by name and codec-specific parameters.
  std::vector<webrtc::RtpCodecCapability> late;
  for (int i = 0; i < codecs_len && codec_names; ++i) {
    const char* name = codec_names[i];
    if (!name) continue;
    bool listed = false;
    for (size_t j = 0; j < caps.codecs.size(); ++j) {
      if (caps.codecs[j].name != name) continue;
      listed = true;
      if (!used[j]) {
        ordered.push_back(caps.codecs[j]);
        used[j] = true;
      }
    }
    if (listed || !h->video_encoders) continue;
    for (const auto& format : h->video_encoders->GetSupportedFormats()) {
      if (format.name != name) continue;
      webrtc::RtpCodecCapability codec;
      codec.kind = webrtc::MediaType::VIDEO;
      codec.name = format.name;
      codec.clock_rate = 90000;
      codec.parameters = format.parameters;
      late.push_back(codec);
      ordered.push_back(std::move(codec));
    }
  }
  for (size_t j = 0; j < caps.codecs.size(); ++j) {
    if (!used[j]) ordered.push_back(caps.codecs[j]);
  }

  if (h->tc->SetCodecPreferences(ordered).ok()) return 1;
  if (late.empty()) return 0;
  // The connection does not have them either (the slot came after it): the
  // preferences without them, as before.
  ordered.erase(std::remove_if(ordered.begin(), ordered.end(),
                               [&](const webrtc::RtpCodecCapability& c) {
                                 return std::find(late.begin(), late.end(), c) !=
                                        late.end();
                               }),
                ordered.end());
  return h->tc->SetCodecPreferences(ordered).ok() ? 1 : 0;
}

// SetCodecPreferences only controls SDP negotiation — what gets offered/
// answered, and in what order. It does *not* determine which of the
// negotiated codecs this transceiver's own sender actually encodes with;
// that is a separate, later decision (libwebrtc's "codec switching":
// RtpParameters::encodings[].codec). Call this once negotiation has
// completed (after set_local_description) to make the sender's first
// negotiated codec — the one set_codec_preferences put first — the one it
// actually uses, instead of whatever it would otherwise have picked (e.g.
// the remote offer's own original order). Returns 1 on success, 0 on
// failure (no sender, no negotiated codecs yet, or libwebrtc rejected it).
int reactor_webrtc_rtp_transceiver_lock_negotiated_send_codec(void* transceiver) {
  auto* h = reinterpret_cast<ReactorTransceiver*>(transceiver);
  if (!h || !h->tc) return 0;

  // codec_preferences() is what set_codec_preferences configured — the
  // source of truth for "most preferred", in name-only terms (it is a
  // capability, not a negotiated payload type). RtpParameters::codecs (from
  // GetParameters() below) is NOT in this order — empirically it stays in a
  // fixed, implementation-determined order regardless of codec_preferences(),
  // so codecs[0] cannot be assumed to be the preferred one. Matching by name
  // against the actual negotiated list is what makes this correct.
  //
  // Walk the whole preference order, not just the first entry: the most
  // preferred codec can be configured but not actually negotiated with this
  // peer (unsupported on their end, dropped during offer/answer), in which
  // case the next-preferred one that *did* get negotiated is still a better
  // choice than silently giving up and leaving the sender on whatever
  // codec it would otherwise have picked.
  auto preferences = h->tc->codec_preferences();
  if (preferences.empty()) return 0;

  auto sender = h->tc->sender();
  if (!sender) return 0;

  webrtc::RtpParameters params = sender->GetParameters();
  if (params.encodings.empty()) return 0;

  for (auto& pref : preferences) {
    for (auto& c : params.codecs) {
      if (c.name == pref.name) {
        params.encodings[0].codec = webrtc::RtpCodec(c);
        return sender->SetParameters(params).ok() ? 1 : 0;
      }
    }
  }
  return 0;  // none of the preferred codecs were actually negotiated for this sender
}

// Set this transceiver's *per-sender* bitrate bounds — the ceiling that
// actually caps the video encoder, which is NOT the same knob as
// reactor_webrtc_peer_connection_set_bitrate.
//
// The two are conjunctive and the lower one wins:
//
//   - PeerConnection::SetBitrate (BitrateSettings) bounds the aggregate
//     congestion-control estimate for the whole connection — how much
//     bandwidth GCC believes it may allocate.
//   - RtpEncodingParameters::max_bitrate_bps, set here, bounds this one
//     stream's share of that allocation.
//
// Without this call the stream's ceiling is libwebrtc's resolution-keyed
// default (GetMaxDefaultVideoBitrateKbps in webrtc_video_engine.cc), which is
// 2500 kbps for anything above 960x540 — so 720p, 1080p and 4K all cap at
// 2.5 Mbps no matter how high the congestion-control ceiling is raised.
// Setting max_bps here is the only way to lift that.
//
// Use -1 for either bound to leave it unset (libwebrtc default). Values are in
// bits per second and apply to encodings[0]; simulcast senders are out of
// scope here — this deliberately touches only the first encoding, which is the
// single-stream case every caller has today.
//
// When the sender has encodings to write depends on where the transceiver came
// from. AddTransceiver seeds a default encoding, so both kinds are writable at
// once; one materialised from a remote description does not get one for AUDIO
// until the local description is applied, though VIDEO does. Called before
// that, this reports "sender has no encodings".
//
// Only the *default* being lifted is video-specific (it is keyed on frame
// size); the bounds themselves apply to an audio sender too, capping its
// allocation. So an answerer wanting only to clear that default can bound its
// video senders while building the answer, and one that also wants an audio
// bound applies it after set_local_description.
//
// Can be called again at any point; libwebrtc applies new bounds to a running
// encoder.
//
// Returns 0 on success, -1 on error (message written to err/err_cap).
int reactor_webrtc_rtp_transceiver_set_send_bitrate(void* transceiver,
                                                    int min_bps,
                                                    int max_bps,
                                                    char* err,
                                                    int err_cap) {
  auto* h = reinterpret_cast<ReactorTransceiver*>(transceiver);
  if (!h || !h->tc) {
    write_error(err, err_cap, "no transceiver");
    return -1;
  }
  auto sender = h->tc->sender();
  if (!sender) {
    write_error(err, err_cap, "transceiver has no sender");
    return -1;
  }

  // -1 is the ABI's only spelling of "leave this bound at the libwebrtc
  // default". Any other negative is a caller error — a typo, or an arithmetic
  // slip like `budget - overhead` going below zero — and must not be read as
  // "clear the cap": silently removing a limit somebody set is the opposite of
  // what was asked, and it reports success while doing it.
  if (min_bps < -1 || max_bps < -1) {
    write_error(err, err_cap,
                std::string{"a bitrate bound must be >= 0, or -1 to leave it at the libwebrtc "
                            "default (got min_bps="} +
                    std::to_string(min_bps) + ", max_bps=" + std::to_string(max_bps) + ")");
    return -1;
  }

  // libwebrtc rejects the whole SetParameters call when min > max, with a
  // message that does not name the offending pair. Catch it here so the caller
  // gets something actionable.
  if (min_bps >= 0 && max_bps >= 0 && min_bps > max_bps) {
    write_error(err, err_cap, "min_bps exceeds max_bps");
    return -1;
  }

  // GetParameters() must be the immediate source of the struct handed back to
  // SetParameters() — libwebrtc stamps it with a transaction id and rejects
  // anything stale or synthesized.
  webrtc::RtpParameters params = sender->GetParameters();
  if (params.encodings.empty()) {
    // Almost always one specific mistake, so the message names it rather than
    // leaving the caller to find out what "no encodings" means: an audio sender
    // has none until the local description is applied, where a video one has
    // them as soon as the transceiver exists.
    write_error(err, err_cap,
                h->tc->media_type() == webrtc::MediaType::AUDIO
                    ? "sender has no encodings: an audio transceiver from a remote description "
                      "has none until the local description is applied. Call this again after "
                      "set_local_description"
                    : "sender has no encodings");
    return -1;
  }

  // Only -1 becomes nullopt, and nullopt is what restores the libwebrtc
  // default. Zero is a value like any other and goes through: a caller who
  // wrote 0 asked for something, and libwebrtc's own answer to it says more
  // than a reinterpretation here would.
  const auto bound = [](int v) { return v < 0 ? std::nullopt : std::optional<int>(v); };
  params.encodings[0].min_bitrate_bps = bound(min_bps);
  params.encodings[0].max_bitrate_bps = bound(max_bps);

  auto result = sender->SetParameters(params);
  if (!result.ok()) {
    write_error(err, err_cap, result.message());
    return -1;
  }
  return 0;
}

// Identity of the *transceiver* itself, as an opaque value — not an owning
// handle.
//
// Unlike the ReactorTransceiver handle, which is a fresh heap object on every
// transceivers() call, the native RtpTransceiverInterface behind it is stable for
// the life of the transceiver. That makes this usable as a key from the moment the
// transceiver exists — before any track is attached, and before the first SDP
// exchange assigns a mid.
uintptr_t reactor_webrtc_rtp_transceiver_id(void* transceiver) {
  auto* h = reinterpret_cast<ReactorTransceiver*>(transceiver);
  if (!h || !h->tc) return 0;
  return reinterpret_cast<uintptr_t>(h->tc.get());
}

// Identity of the track currently attached to this transceiver's sender, as an
// opaque value — NOT an owning handle.
//
// The pointer is only ever compared, never dereferenced or released, and no
// reference is taken: the caller uses it to recognise which of its own tracks
// this transceiver is sending. Returns 0 when the sender has no track.
//
// A `void*` rather than a ReactorMediaStreamTrack: the native
// MediaStreamTrackInterface is what two Rust wrappers around the same track have
// in common, which is exactly the identity being asked for. Wrapping it in a new
// handle would produce an object with its own state and defeat the purpose.
uintptr_t reactor_webrtc_rtp_transceiver_sender_track_id(void* transceiver) {
  auto* h = reinterpret_cast<ReactorTransceiver*>(transceiver);
  if (!h || !h->tc || !h->tc->sender()) return 0;
  auto track = h->tc->sender()->track();
  return reinterpret_cast<uintptr_t>(track.get());
}

// Identity of the track this transceiver's receiver delivers, on the same
// non-owning terms as reactor_webrtc_rtp_transceiver_sender_track_id.
//
// Available once the remote description has been applied — the receiver's track
// is created while applying it, which is the same point on_track fires.
uintptr_t reactor_webrtc_rtp_transceiver_receiver_track_id(void* transceiver) {
  auto* h = reinterpret_cast<ReactorTransceiver*>(transceiver);
  if (!h || !h->tc || !h->tc->receiver()) return 0;
  auto track = h->tc->receiver()->track();
  return reinterpret_cast<uintptr_t>(track.get());
}

// Destroy a transceiver handle (releases our reference).
void reactor_webrtc_rtp_transceiver_destroy(void* transceiver) {
  delete reinterpret_cast<ReactorTransceiver*>(transceiver);
}

// ── Encoded-frame transform (codec bypass / forward) ─────────────────────────
//
// WebRTC's Insertable Streams / Encoded Transform: a FrameTransformerInterface
// attached to a sender (SetFrameTransformer via
// SetEncoderToPacketizerFrameTransformer) sees each *encoded* frame after the
// encoder and before packetization; on a receiver
// (SetDepacketizerToDecoderFrameTransformer) it sees each encoded frame after
// depacketization and before the decoder. The bindings can read the encoded
// payload (to forward it elsewhere), optionally replace it, and choose whether
// to emit it downstream — dropping it on the receive side bypasses the decoder.

extern "C" {
// Encoded frame handed to the callback. `data`/`mime_type` are valid only for
// the duration of the call. `frame` is an opaque handle for set_data.
struct ReactorEncodedFrame {
  int direction;           // 0 = send (egress), 1 = receive (ingress)
  int is_audio;            // 1 = audio, 0 = video
  int is_key_frame;        // video only (0 for audio)
  uint8_t payload_type;
  uint32_t ssrc;
  uint32_t timestamp;      // RTP timestamp
  int64_t capture_time_ms; // capture timestamp in ms (same epoch as TimeMicros); 0 if unavailable
  const uint8_t* data;     // encoded payload
  size_t data_len;
  const char* mime_type;   // e.g. "video/VP8", "audio/opus"
  void* frame;             // opaque -> reactor_webrtc_encoded_frame_set_data
};
// Return 0 to emit the frame downstream (after any set_data), non-zero to drop
// it (receive side: bypasses the decoder; send side: nothing is sent).
typedef int (*reactor_webrtc_encoded_frame_cb)(void* userdata,
                                               const ReactorEncodedFrame* frame);
// Called once when the transformer is finally destroyed (all refs dropped) so
// the binding can free `userdata`. May be null.
typedef void (*reactor_webrtc_userdata_free)(void* userdata);
}

// ── Custom video encoder (encoder bypass) ────────────────────────────────────
//
// Raw I420 frame delivered to Rust for encoding. Planes are valid only for
// the duration of the Encode() call — copy if encoding is asynchronous.
//
// `codec` mirrors webrtc::VideoCodecType: VP8=1, VP9=2, AV1=3, H264=4, H265=5.
// It tells the callback which codec was negotiated for this session so the
// application can produce the right bitstream.
extern "C" {
struct ReactorRawVideoFrame {
  const uint8_t* y;
  int            y_stride;
  const uint8_t* u;
  int            u_stride;
  const uint8_t* v;
  int            v_stride;
  uint32_t       width;
  uint32_t       height;
  uint32_t       rtp_timestamp;
  int            request_key_frame; // 1 = IDR/keyframe requested
  uint32_t       codec;             // VideoCodecType value (VP8=1 … H265=5)
  uint64_t       encoder_id;       // unique per ReactorVideoEncoder instance
};
// Filled by the Rust callback to deliver an encoded frame back.
// Set data=nullptr (or return non-zero) to drop the frame (nothing is sent).
// `free_data` is called after the encoded bytes are copied; allows the caller
// to free the buffer. May be null if the buffer has static/frame lifetime.
struct ReactorEncodedVideoOutput {
  const uint8_t* data;
  size_t         len;
  int            is_key_frame;
  uint32_t       width;         // 0 = inherit from raw frame
  uint32_t       height;        // 0 = inherit from raw frame
  uint32_t       rtp_timestamp; // 0 = inherit from raw frame
  void           (*free_data)(const uint8_t* data, size_t len); // may be null
};
// Return 0 to forward the encoded frame, non-zero to drop it.
typedef int (*reactor_video_encode_cb)(void*                      userdata,
                                       const ReactorRawVideoFrame* raw,
                                       ReactorEncodedVideoOutput*  out);
// Optional: called by the factory before creating each VideoEncoder instance.
// Return non-zero to delegate to the builtin VP8/VP9/AV1 encoder instead of
// the custom one. May be null (always use custom). `encoder_id` matches the
// value stamped on every subsequent ReactorRawVideoFrame from that encoder.
typedef int (*reactor_use_builtin_cb)(void* userdata, uint64_t encoder_id);

// Called when the factory enumerates the advertised video codecs
// (Video{En,De}coderFactory::GetSupportedFormats). Return nonzero while any
// custom (pre-encoded / inline) slot exists — pending OR already assigned —
// so H264/H265 are claimed only when user code may actually produce those
// bitstreams; a factory without custom slots keeps the plain builtin
// advertisement. May be null (never claim via custom plumbing).
typedef int (*reactor_has_custom_slots_cb)(void* userdata);

// Called when an H264 encoder is built for a backend-routed (non-custom)
// encoder instance. Return which H264 backend the track prefers:
//   0 = platform default (VideoToolbox on Apple, OpenH264 elsewhere),
//   1 = VideoToolbox,  2 = OpenH264.
// A forced preference for an unavailable backend falls back to the platform
// default; when no backend can encode H264 at all the encoder factory
// returns null (H264 simply can't be used then). May be null (always auto).
typedef int (*reactor_video_backend_cb)(void* userdata, uint64_t encoder_id);

// Called on every rate-control update for a custom-slotted encoder instance —
// this is the bandwidth estimation feedback custom encoders need to adapt
// their own bitrate targeting (ReactorVideoEncoder's builtin counterpart
// receives the same call internally). Routed by `encoder_id` like every other
// encoder hook. May be null.
typedef void (*reactor_rate_update_cb)(void* userdata, uint64_t encoder_id,
                                       uint32_t bitrate_bps,
                                       double framerate_fps);

// Unified factory-create options. ABI-versioned: `size` MUST be
// sizeof(ReactorFactoryOptions) as known to the caller; the glue rejects
// undersized structs, and future fields only ever get appended at the end
// (callers zero-fill, so appended defaults are the zero value).
struct ReactorFactoryOptions {
  uint32_t size;                 // sizeof(ReactorFactoryOptions)
  int      use_platform_adm;     // 0 → synthetic FrameAdm, nonzero → platform ADM
  int      apm_flags;            // REACTOR_APM_* bitmask (0 = all processing off)
  // OpenH264 backend (real H.264 encode/decode): dlopen'd once by the create.
  // null = no OpenH264. A library that fails to load degrades to "no OpenH264
  // backend" (H264 simply not offered by it) rather than failing the create.
  // Builds without REACTOR_WEBRTC_OPENH264 reject a non-null path via `err`.
  const char* openh264_lib_path;
  // Custom video-encode plumbing (registry / inline encoder). Encode falls
  // back to the composite's backend routing per encoder instance when
  // `encode_use_builtin` says so. All null = encode via backends only.
  reactor_video_encode_cb      encode_cb;
  void*                        encode_userdata;
  reactor_webrtc_userdata_free encode_free_ud;      // may be null
  reactor_use_builtin_cb       encode_use_builtin;  // null = always custom
  // Gates the H264/H265 advertisement on custom slots existing (see the
  // typedef). May be null — then H264/H265 are never claimed via custom
  // plumbing regardless of `encode_cb`.
  reactor_has_custom_slots_cb  encode_has_custom_slots;
  // Per-encoder-instance H264 backend preference (0 = auto, 1 = VideoToolbox,
  // 2 = OpenH264). May be null — all instances use the platform default.
  reactor_video_backend_cb     encode_video_backend_for;
  // Rate-control (BWE) updates for custom-slotted encoder instances — the
  // bitrate/framerate the congestion controller wants. May be null.
  reactor_rate_update_cb       encode_rate_update;
  // SPED (draft-hancke-webrtc-sped): nonzero runs the DTLS handshake inside
  // the ICE binding requests, saving a round trip. libwebrtc gates it on the
  // WebRTC-IceHandshakeDtls field trial, which only the factory's Environment
  // can carry — hence a factory option rather than a per-connection one.
  int                          dtls_in_stun;
  // > 0: dcsctp's max_burst for every data channel of the factory, answered
  // as the WebRTC-DcSctp-MaxBurst field trial (patch 0005). 0: upstream's 4.
  int                          sctp_max_burst;
  // Nonzero `_set`: every video stream this factory sends carries the
  // playout-delay RTP header extension with these limits, answered as the
  // WebRTC-ForceSendPlayoutDelay field trial. 0 <= min <= max <= 40950 ms.
  int                          send_playout_delay_set;
  int                          send_playout_delay_min_ms;
  int                          send_playout_delay_max_ms;
  // Nonzero `_set`: every video stream this factory receives is played out
  // with these limits, whatever the sender's extension says, answered as the
  // WebRTC-ForcePlayoutDelay field trial. Same bounds.
  int                          recv_playout_delay_set;
  int                          recv_playout_delay_min_ms;
  int                          recv_playout_delay_max_ms;
  // dcsctp congestion control and timers for every data channel of the
  // factory, answered as the WebRTC-DcSctp-* field trials of patch 0011. Each
  // > 0 overrides upstream's default; 0 keeps it.
  int                          sctp_initial_cwnd_mtus;      // default 10
  int                          sctp_min_cwnd_mtus;          // default 4
  int                          sctp_rto_initial_ms;         // default 500
  int                          sctp_rto_min_ms;             // default 400
  int                          sctp_delayed_ack_max_ms;     // default 200
  int                          sctp_immediate_sack_under_cwnd_mtus;  // default 10
  // Tests only. > 0: each transformed video frame keeps the sender's transform
  // delegate alive this many ms longer on its queue, answered as the
  // Reactor-SenderTransformHoldMs field trial (patch 0012).
  int                          sender_transform_hold_ms;
  // Nonzero: decode video on the first visible NVIDIA GPU with NVDEC, ahead
  // of the software decoders, for each of H.264, H.265, VP8, VP9 and AV1 it decodes
  // (Linux). Otherwise video decodes as it would without it.
  int                          use_nvdec;
  // Nonzero: encode video on the first visible NVIDIA GPU with NVENC, ahead
  // of the software encoders, for each of H.264, H.265 and AV1 it encodes (Linux).
  // Otherwise video encodes as it would without it.
  int                          use_nvenc;
};
}

// Pins the layout against the repr(C) mirror in reactor-webrtc-sys/src/lib.rs,
// which carries the same numbers. Both build from one checkout, so no ABI
// version guards this struct; it only grows at its end, behind `size`. The
// offsets catch a field added on one side only within a run of ints.
static_assert(sizeof(void*) != 8 || sizeof(ReactorFactoryOptions) == 152,
              "ReactorFactoryOptions changed size — update the repr(C) mirror "
              "in reactor-webrtc-sys/src/lib.rs and both assertions");
static_assert(sizeof(void*) != 8 ||
              offsetof(ReactorFactoryOptions, dtls_in_stun) == 80);
static_assert(sizeof(void*) != 8 ||
              offsetof(ReactorFactoryOptions, sctp_initial_cwnd_mtus) == 112);
static_assert(sizeof(void*) != 8 ||
              offsetof(ReactorFactoryOptions, sender_transform_hold_ms) == 136);
static_assert(sizeof(void*) != 8 ||
              offsetof(ReactorFactoryOptions, use_nvdec) == 140);
static_assert(sizeof(void*) != 8 ||
              offsetof(ReactorFactoryOptions, use_nvenc) == 144);

struct ReactorEncoderState {
  reactor_video_encode_cb        cb;
  void*                          userdata;
  reactor_webrtc_userdata_free   free_ud;
  reactor_use_builtin_cb         use_builtin;      // null = always use custom
  reactor_has_custom_slots_cb    has_custom_slots; // null = never claim custom codecs
  reactor_video_backend_cb       video_backend_for; // null = all instances auto
  reactor_rate_update_cb         rate_update;       // null = suppress rate feedback

  ReactorEncoderState(reactor_video_encode_cb c, void* u, reactor_webrtc_userdata_free f,
                      reactor_use_builtin_cb ub = nullptr,
                      reactor_has_custom_slots_cb hcs = nullptr,
                      reactor_video_backend_cb vbf = nullptr,
                      reactor_rate_update_cb ru = nullptr)
      : cb(c), userdata(u), free_ud(f), use_builtin(ub),
        has_custom_slots(hcs), video_backend_for(vbf), rate_update(ru) {}
  ~ReactorEncoderState() { if (free_ud) free_ud(userdata); }
  // Disable copy+move: free_ud would fire twice (once on the copy, once on
  // the original) which would double-free `userdata`.
  ReactorEncoderState(const ReactorEncoderState&) = delete;
  ReactorEncoderState(ReactorEncoderState&&)      = delete;
};

class ReactorVideoEncoder : public webrtc::VideoEncoder {
  std::shared_ptr<ReactorEncoderState> state_;
  webrtc::EncodedImageCallback*        callback_   = nullptr;
  uint32_t                             width_      = 0;
  uint32_t                             height_     = 0;
  webrtc::VideoCodecType               codec_type_ = webrtc::kVideoCodecGeneric;
  uint64_t                             id_         = 0;

 public:
  explicit ReactorVideoEncoder(std::shared_ptr<ReactorEncoderState> state,
                               uint64_t id = 0)
      : state_(std::move(state)), id_(id) {}

  int InitEncode(const webrtc::VideoCodec* settings,
                 const Settings&) override {
    if (settings) {
      width_      = static_cast<uint32_t>(settings->width);
      height_     = static_cast<uint32_t>(settings->height);
      codec_type_ = settings->codecType;
    }
    return WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t RegisterEncodeCompleteCallback(
      webrtc::EncodedImageCallback* cb) override {
    callback_ = cb;
    return WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t Release() override {
    callback_ = nullptr;
    return WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t Encode(
      const webrtc::VideoFrame&                  frame,
      const std::vector<webrtc::VideoFrameType>* frame_types) override {
    // Convert to I420 (handles any input format including NV12).
    webrtc::scoped_refptr<webrtc::I420BufferInterface> i420 =
        frame.video_frame_buffer()->ToI420();

    bool want_key = false;
    if (frame_types) {
      for (auto ft : *frame_types)
        if (ft == webrtc::VideoFrameType::kVideoFrameKey) want_key = true;
    }

    ReactorRawVideoFrame raw{};
    raw.y                 = i420->DataY();
    raw.y_stride          = i420->StrideY();
    raw.u                 = i420->DataU();
    raw.u_stride          = i420->StrideU();
    raw.v                 = i420->DataV();
    raw.v_stride          = i420->StrideV();
    raw.width             = static_cast<uint32_t>(i420->width());
    raw.height            = static_cast<uint32_t>(i420->height());
    raw.rtp_timestamp     = frame.rtp_timestamp();
    raw.request_key_frame = want_key ? 1 : 0;
    raw.codec             = static_cast<uint32_t>(codec_type_);
    raw.encoder_id        = id_;

    ReactorEncodedVideoOutput out{};
    int drop = state_->cb(state_->userdata, &raw, &out);
    if (drop || !out.data || out.len == 0 || !callback_) {
      return WEBRTC_VIDEO_CODEC_OK;
    }

    webrtc::EncodedImage img;
    img.SetEncodedData(webrtc::EncodedImageBuffer::Create(out.data, out.len));
    img.SetFrameType(out.is_key_frame ? webrtc::VideoFrameType::kVideoFrameKey
                                       : webrtc::VideoFrameType::kVideoFrameDelta);
    img._encodedWidth  = out.width  ? out.width  : raw.width;
    img._encodedHeight = out.height ? out.height : raw.height;
    img.SetRtpTimestamp(out.rtp_timestamp ? out.rtp_timestamp : raw.rtp_timestamp);

    // Build codec-specific metadata that the RTP packetizer needs.
    webrtc::CodecSpecificInfo info;
    info.codecType = codec_type_;
    switch (codec_type_) {
      case webrtc::kVideoCodecH264:
        info.codecSpecific.H264.packetization_mode =
            webrtc::H264PacketizationMode::NonInterleaved;
        info.codecSpecific.H264.temporal_idx  = webrtc::kNoTemporalIdx;
        info.codecSpecific.H264.idr_frame     = (out.is_key_frame != 0);
        info.codecSpecific.H264.base_layer_sync = false;
        break;
      case webrtc::kVideoCodecVP8:
        // keyIdx<0 means "don't include in RTP header"; temporalIdx=0 = base layer.
        info.codecSpecific.VP8.keyIdx      = -1;
        info.codecSpecific.VP8.temporalIdx = webrtc::kNoTemporalIdx;
        info.codecSpecific.VP8.layerSync   = false;
        info.codecSpecific.VP8.nonReference = false;
        break;
      case webrtc::kVideoCodecVP9:
        info.codecSpecific.VP9.inter_pic_predicted   = !out.is_key_frame;
        info.codecSpecific.VP9.first_frame_in_picture = true;
        info.codecSpecific.VP9.num_spatial_layers     = 1;
        info.codecSpecific.VP9.temporal_idx           = webrtc::kNoTemporalIdx;
        info.codecSpecific.VP9.temporal_up_switch     = false;
        info.codecSpecific.VP9.ss_data_available      = false;
        break;
      default:
        // AV1, H265, Generic: codecType is sufficient; no union fields needed.
        break;
    }

    callback_->OnEncodedImage(img, &info);
    // Release the encoded buffer now that OnEncodedImage has copied it.
    if (out.free_data) out.free_data(out.data, out.len);
    return WEBRTC_VIDEO_CODEC_OK;
  }

  void SetRates(const RateControlParameters& parameters) override {
    // The congestion controller's current estimate. Custom encoders own their
    // bitrate adaptation; without this they encode blind to BWE (the builtin
    // encoders take the same call and adjust internally).
    if (!state_->rate_update) return;
    state_->rate_update(state_->userdata, id_,
                        parameters.target_bitrate.get_sum_bps(),
                        parameters.framerate_fps);
  }

  EncoderInfo GetEncoderInfo() const override {
    EncoderInfo info;
    info.implementation_name     = "ReactorCustom";
    info.is_hardware_accelerated = true;
    return info;
  }
};

// The single video encoder factory every PeerConnectionFactory gets. Routes
// per encoder instance first, then per format:
//   1. custom slot (registry / inline encoder) → ReactorVideoEncoder;
//   2. NVENC, where the factory was asked for it and its GPU encodes the
//      format (H264, AV1), unless the instance asked for a named H264
//      backend; it falls back to the software encoder of step 3 or 4;
//   3. H264 with a real backend → OpenH264, then Apple VideoToolbox;
//   4. everything else → the builtin VP8/VP9/AV1 encoder.
// `openh264` is only non-null when the library actually loaded; `apple_h264`
// only on Apple platforms; `nvenc` only when NVENC opened.
class ReactorCompositeVideoEncoderFactory : public webrtc::VideoEncoderFactory {
  std::shared_ptr<ReactorEncoderState>       state_;  // may be null
  std::unique_ptr<webrtc::VideoEncoderFactory> builtin_;
  std::unique_ptr<webrtc::VideoEncoderFactory> nvenc_;       // may be null
  std::unique_ptr<webrtc::VideoEncoderFactory> openh264_;    // may be null
  std::unique_ptr<webrtc::VideoEncoderFactory> apple_h264_;  // may be null
  std::atomic<uint64_t>                       next_id_{0};

  static bool HasFormat(const std::vector<webrtc::SdpVideoFormat>& formats,
                        const webrtc::SdpVideoFormat& f) {
    for (const auto& x : formats)
      if (x.IsSameCodec(f)) return true;
    return false;
  }

 public:
  ReactorCompositeVideoEncoderFactory(
      std::shared_ptr<ReactorEncoderState> state,
      std::unique_ptr<webrtc::VideoEncoderFactory> nvenc,
      std::unique_ptr<webrtc::VideoEncoderFactory> openh264,
      std::unique_ptr<webrtc::VideoEncoderFactory> apple_h264)
      : state_(std::move(state)),
        builtin_(webrtc::CreateBuiltinVideoEncoderFactory()),
        nvenc_(std::move(nvenc)),
        openh264_(std::move(openh264)),
        apple_h264_(std::move(apple_h264)) {}

  std::vector<webrtc::SdpVideoFormat> GetSupportedFormats() const override {
    auto formats = builtin_->GetSupportedFormats();
    auto merge = [&](const webrtc::VideoEncoderFactory* f) {
      for (const auto& fmt : f->GetSupportedFormats())
        if (!HasFormat(formats, fmt)) formats.push_back(fmt);
    };
    if (nvenc_) merge(nvenc_.get());
    if (openh264_) merge(openh264_.get());
    if (apple_h264_) merge(apple_h264_.get());
    // Custom slots deliver their own bitstream: advertise H264 (and H265, as
    // the historical custom path did) so negotiation can select them — but
    // only while a custom slot exists; a factory with none keeps the plain
    // builtin advertisement.
    if (state_ && state_->has_custom_slots &&
        state_->has_custom_slots(state_->userdata) != 0) {
      const webrtc::SdpVideoFormat h264(
          "H264", {{"level-asymmetry-allowed", "1"},
                   {"packetization-mode", "1"},
                   {"profile-level-id", "42e01f"}});
      if (!HasFormat(formats, h264)) formats.push_back(h264);
      const webrtc::SdpVideoFormat h265 = webrtc::SdpVideoFormat::H265();
      if (!HasFormat(formats, h265)) formats.push_back(h265);
    }
    return formats;
  }

  std::unique_ptr<webrtc::VideoEncoder> Create(
      const webrtc::Environment& env,
      const webrtc::SdpVideoFormat& format) override {
    uint64_t id = next_id_.fetch_add(1, std::memory_order_relaxed);
    if (state_ &&
        !(state_->use_builtin && state_->use_builtin(state_->userdata, id))) {
      return std::make_unique<ReactorVideoEncoder>(state_, id);
    }
    int pref = 0;  // H264 only: 0 = auto, 1 = VideoToolbox, 2 = OpenH264
    if (format.name == "H264" && state_ && state_->video_backend_for) {
      pref = state_->video_backend_for(state_->userdata, id);
    }
    // Hardware first: NVENC, unless the instance named an H264 backend, with
    // the format's software encoder behind it. It takes over when NVENC does
    // not initialise (a size the GPU does not encode, no session left) or
    // fails mid-stream.
    if (pref == 0 && nvenc_ && HasFormat(nvenc_->GetSupportedFormats(), format)) {
      if (auto hardware = nvenc_->Create(env, format)) {
        std::unique_ptr<webrtc::VideoEncoder> software =
            CreateSoftware(env, format, pref);
        if (!software) return hardware;
        return webrtc::CreateVideoEncoderSoftwareFallbackWrapper(
            env, std::move(software), std::move(hardware),
            /*prefer_temporal_support=*/false);
      }
    }
    return CreateSoftware(env, format, pref);
  }

 private:
  // The software (or, for H264 on Apple, VideoToolbox) encoder of `format`,
  // H264 on the backend `pref` names where it is available; null when there
  // is none.
  std::unique_ptr<webrtc::VideoEncoder> CreateSoftware(
      const webrtc::Environment& env, const webrtc::SdpVideoFormat& format,
      int pref) {
    if (format.name == "H264") {
      std::unique_ptr<webrtc::VideoEncoder> enc;
      if (pref == 1 && apple_h264_) enc = apple_h264_->Create(env, format);
      if (pref == 2 && openh264_) enc = openh264_->Create(env, format);
      if (enc) return enc;
      // Auto (or an unavailable forced backend): platform default chain —
      // VideoToolbox on Apple, OpenH264 elsewhere. Nothing available → the
      // builtin factory returns null (H264 can't be encoded this session).
#if defined(WEBRTC_MAC)
      if (apple_h264_) return apple_h264_->Create(env, format);
      if (openh264_) return openh264_->Create(env, format);
#else
      if (openh264_) return openh264_->Create(env, format);
      if (apple_h264_) return apple_h264_->Create(env, format);
#endif
    }
    return builtin_->Create(env, format);
  }
};

// A no-op decoder for codecs not present in the builtin factory (H264, H265 in
// this build which was compiled without WEBRTC_USE_H264). It claims support so
// that SDP negotiation succeeds with peers that only advertise those codecs, but
// discards every received frame. Right for send-only sessions or media servers.
class ReactorNullVideoDecoder : public webrtc::VideoDecoder {
  std::string name_;
 public:
  explicit ReactorNullVideoDecoder(std::string name) : name_(std::move(name)) {}
  bool Configure(const Settings&) override { return true; }
  int32_t Decode(const webrtc::EncodedImage&, int64_t) override { return 0; }
  int32_t RegisterDecodeCompleteCallback(webrtc::DecodedImageCallback*) override {
    return 0;
  }
  int32_t Release() override { return 0; }
  DecoderInfo GetDecoderInfo() const override {
    return {name_, /*is_hardware_accelerated=*/false};
  }
};

// The single video decoder factory every PeerConnectionFactory gets. VP8/VP9/
// AV1 stay builtin; H264 decodes for real via OpenH264 (when the library
// loaded) or Apple VideoToolbox; anything else falls to the null decoder,
// which is only *advertised* under `allow_null_h26x` — the historical custom
// path behavior that lets SDP negotiation succeed with peers that only offer
// H264/H265 (received frames are discarded). Backend-only factories do not
// advertise backend-less codecs, so nothing silently goes black.
class ReactorCompositeVideoDecoderFactory : public webrtc::VideoDecoderFactory {
  std::unique_ptr<webrtc::VideoDecoderFactory> builtin_;
  std::unique_ptr<webrtc::VideoDecoderFactory> nvdec_;       // may be null
  std::unique_ptr<webrtc::VideoDecoderFactory> openh264_;    // may be null
  std::unique_ptr<webrtc::VideoDecoderFactory> apple_h264_;  // may be null
  std::shared_ptr<ReactorEncoderState> state_;               // may be null

  static bool IsBuiltinCodec(const webrtc::SdpVideoFormat& f) {
    return f.name == "VP8" || f.name == "VP9" || f.name == "AV1";
  }

  static bool HasFormat(const std::vector<webrtc::SdpVideoFormat>& formats,
                        const webrtc::SdpVideoFormat& f) {
    for (const auto& x : formats)
      if (x.IsSameCodec(f)) return true;
    return false;
  }

 public:
  ReactorCompositeVideoDecoderFactory(
      std::unique_ptr<webrtc::VideoDecoderFactory> nvdec,
      std::unique_ptr<webrtc::VideoDecoderFactory> openh264,
      std::unique_ptr<webrtc::VideoDecoderFactory> apple_h264,
      std::shared_ptr<ReactorEncoderState> state)
      : builtin_(webrtc::CreateBuiltinVideoDecoderFactory()),
        nvdec_(std::move(nvdec)),
        openh264_(std::move(openh264)),
        apple_h264_(std::move(apple_h264)),
        state_(std::move(state)) {}

  std::vector<webrtc::SdpVideoFormat> GetSupportedFormats() const override {
    auto formats = builtin_->GetSupportedFormats();
    auto merge = [&](const webrtc::VideoDecoderFactory* f) {
      for (const auto& fmt : f->GetSupportedFormats())
        if (!HasFormat(formats, fmt)) formats.push_back(fmt);
    };
    if (nvdec_) merge(nvdec_.get());
    if (openh264_) merge(openh264_.get());
    if (apple_h264_) merge(apple_h264_.get());
    // Historical custom-path behavior: claim H264 (even backend-less) and
    // H265 so offers listing only those codecs still negotiate, discarding
    // received frames — but only while a custom slot exists.
    if (state_ && state_->has_custom_slots &&
        state_->has_custom_slots(state_->userdata) != 0) {
      const webrtc::SdpVideoFormat h264(
          "H264", {{"level-asymmetry-allowed", "1"},
                   {"packetization-mode", "1"},
                   {"profile-level-id", "42e01f"}});
      if (!HasFormat(formats, h264)) formats.push_back(h264);
      const webrtc::SdpVideoFormat h265 = webrtc::SdpVideoFormat::H265();
      if (!HasFormat(formats, h265)) formats.push_back(h265);
    }
    return formats;
  }

  std::unique_ptr<webrtc::VideoDecoder> Create(
      const webrtc::Environment& env,
      const webrtc::SdpVideoFormat& format) override {
    // Hardware first: NVDEC where the factory was asked for it and its GPU
    // decodes the format (it lists only those), then the other decoders. NVDEC
    // falls back to the software decoder of the format on a stream it does
    // not decode (a size, bit depth or decoder the GPU does not have).
    std::unique_ptr<webrtc::VideoDecoder> software = CreateSoftware(env, format);
    if (nvdec_ && HasFormat(nvdec_->GetSupportedFormats(), format)) {
      if (auto decoder = nvdec_->Create(env, format)) {
        if (!software) return decoder;
        return webrtc::CreateVideoDecoderSoftwareFallbackWrapper(
            env, std::move(software), std::move(decoder));
      }
    }
    if (software) return software;
    return std::make_unique<ReactorNullVideoDecoder>("ReactorNull_" + format.name);
  }

 private:
  // The software (or, for H264 on Apple, VideoToolbox) decoder of `format`;
  // null when there is none.
  std::unique_ptr<webrtc::VideoDecoder> CreateSoftware(
      const webrtc::Environment& env,
      const webrtc::SdpVideoFormat& format) {
    if (IsBuiltinCodec(format)) return builtin_->Create(env, format);
    if (format.name == "H264") {
      if (openh264_) return openh264_->Create(env, format);
      if (apple_h264_) return apple_h264_->Create(env, format);
    }
    return nullptr;
  }
};

// The field trials this binding can turn on, as a FieldTrialsView the factory
// Environment owns. webrtc::FieldTrials::Create would parse an equivalent
// string, but that symbol is not exported by the packaged static lib — the
// interface is, and it is one method.
//
// Everything this class does not own is delegated to the view the factory
// would have used anyway: with no view of our own, EnvironmentFactory installs
// a DeprecatedGlobalFieldTrials (see CreateWithDefaults), which reads the
// process-global trial string. Answering "" for unknown keys instead would
// make enabling one knob silently disable every trial the host configured —
// so this view only ever *adds* a key.
class ReactorFieldTrials : public webrtc::FieldTrialsView {
 public:
  // The trials a factory's options turn on. An empty playout-delay string
  // leaves that trial to the process-global view.
  struct Settings {
    bool dtls_in_stun = false;
    int sctp_max_burst = 0;
    std::string send_playout_delay;
    std::string recv_playout_delay;
    // Patch 0011: WebRTC-DcSctp-<name> → value, only for the options set.
    std::map<std::string, int> sctp_tuning;
    // Patch 0012, tests only: Reactor-SenderTransformHoldMs.
    int sender_transform_hold_ms = 0;

    bool any() const {
      return dtls_in_stun || sctp_max_burst > 0 || !send_playout_delay.empty() ||
             !recv_playout_delay.empty() || !sctp_tuning.empty() ||
             sender_transform_hold_ms > 0;
    }
  };

  explicit ReactorFieldTrials(Settings settings) : s_(std::move(settings)) {}

  std::string Lookup(absl::string_view key) const override {
    // SPED: piggyback the DTLS handshake on the ICE binding requests.
    if (s_.dtls_in_stun && key == "WebRTC-IceHandshakeDtls") return "Enabled";
    // Patch 0011: dcsctp congestion control and timers.
    if (auto it = s_.sctp_tuning.find(std::string(key)); it != s_.sctp_tuning.end()) {
      return std::to_string(it->second);
    }
    // Patch 0005: dcsctp packets per Send() and per SACK.
    if (s_.sctp_max_burst > 0 && key == "WebRTC-DcSctp-MaxBurst") {
      return std::to_string(s_.sctp_max_burst);
    }
    // Patch 0012, tests only: hold the sender transform delegate on its queue.
    if (s_.sender_transform_hold_ms > 0 && key == "Reactor-SenderTransformHoldMs") {
      return std::to_string(s_.sender_transform_hold_ms);
    }
    // RTPSenderVideo stamps these limits on every frame it sends, in place of
    // whatever the encoder asked for (which, for libwebrtc's own encoders, is
    // nothing — so without this the extension is never sent).
    if (!s_.send_playout_delay.empty() && key == "WebRTC-ForceSendPlayoutDelay") {
      return s_.send_playout_delay;
    }
    // RtpVideoStreamReceiver2 applies these to every frame it receives, in
    // place of the sender's extension.
    if (!s_.recv_playout_delay.empty() && key == "WebRTC-ForcePlayoutDelay") {
      return s_.recv_playout_delay;
    }
    return global_.Lookup(key);
  }

  std::unique_ptr<webrtc::FieldTrialsView> CreateCopy() const override {
    return std::make_unique<ReactorFieldTrials>(s_);
  }

  // The value both playout-delay trials parse: "min_ms:<n>,max_ms:<n>".
  static std::string PlayoutDelay(int min_ms, int max_ms) {
    return "min_ms:" + std::to_string(min_ms) + ",max_ms:" + std::to_string(max_ms);
  }

 private:
  const Settings s_;
  // The process-global trials, i.e. exactly the view the factory installs when
  // the binding passes none. Stateless; it reads the global string on lookup.
  webrtc::DeprecatedGlobalFieldTrials global_;
};

// The single factory-create entry point. Threads, ADM, APM and the audio
// codec factories are identical for every configuration; the video codec
// surface is always the composite pair (see above), configured by:
//   - `opts->openh264_lib_path` — dlopen'd once here when built with OpenH264.
//     A failed load degrades to "no OpenH264 backend" (H264 simply not
//     offered by it) instead of failing the create — the previous
//     with_openh264 semantic, asserted by tests/link.rs.
//   - `opts->encode_cb` — custom encode plumbing; per-instance builtin
//     delegation via `encode_use_builtin`.
// Errors (null `opts`/undersized `size`, or an openh264 path in a build
// without OpenH264 support) are written to `err` and return nullptr.
void* reactor_webrtc_factory_create(const ReactorFactoryOptions* opts,
                                    char* err, int err_cap) {
  if (!opts || opts->size < sizeof(ReactorFactoryOptions)) {
    write_error(err, err_cap,
                "invalid ReactorFactoryOptions (null or undersized)");
    return nullptr;
  }

  // SPED (draft-hancke-webrtc-sped): the DTLS handshake rides inside the ICE
  // binding requests instead of waiting for ICE to finish. libwebrtc reads the
  // switch off the factory's Environment, so it is decided here, once, for
  // every peer connection this factory makes.
  //
  // The dcsctp max_burst (patch 0005) is read from the same Environment when
  // each SCTP transport is created, so it is a factory decision too.
  //
  // So are the playout-delay overrides: RTPSenderVideo and
  // RtpVideoStreamReceiver2 each read theirs once, when a stream is created.
  ReactorFieldTrials::Settings trial_settings;
  trial_settings.dtls_in_stun = opts->dtls_in_stun != 0;
  trial_settings.sctp_max_burst = opts->sctp_max_burst;
  trial_settings.sender_transform_hold_ms = opts->sender_transform_hold_ms;
  for (const auto& [key, value] : std::initializer_list<std::pair<const char*, int>>{
           {"WebRTC-DcSctp-InitialCwndMtus", opts->sctp_initial_cwnd_mtus},
           {"WebRTC-DcSctp-MinCwndMtus", opts->sctp_min_cwnd_mtus},
           {"WebRTC-DcSctp-RtoInitialMs", opts->sctp_rto_initial_ms},
           {"WebRTC-DcSctp-RtoMinMs", opts->sctp_rto_min_ms},
           {"WebRTC-DcSctp-DelayedAckMaxTimeoutMs", opts->sctp_delayed_ack_max_ms},
           {"WebRTC-DcSctp-ImmediateSackUnderCwndMtus",
            opts->sctp_immediate_sack_under_cwnd_mtus}}) {
    if (value > 0) trial_settings.sctp_tuning[key] = value;
  }
  if (opts->send_playout_delay_set) {
    trial_settings.send_playout_delay = ReactorFieldTrials::PlayoutDelay(
        opts->send_playout_delay_min_ms, opts->send_playout_delay_max_ms);
  }
  if (opts->recv_playout_delay_set) {
    trial_settings.recv_playout_delay = ReactorFieldTrials::PlayoutDelay(
        opts->recv_playout_delay_min_ms, opts->recv_playout_delay_max_ms);
  }
  std::unique_ptr<webrtc::FieldTrialsView> trials;
  if (trial_settings.any()) {
    trials = std::make_unique<ReactorFieldTrials>(std::move(trial_settings));
  }

  std::unique_ptr<webrtc::VideoEncoderFactory> openh264_enc;
  std::unique_ptr<webrtc::VideoDecoderFactory> openh264_dec;
#ifdef REACTOR_WEBRTC_OPENH264
  if (opts->openh264_lib_path) {
    std::shared_ptr<reactor::OpenH264Library> oh_lib(
        reactor::OpenH264Library::Open(opts->openh264_lib_path).release());
    if (oh_lib && oh_lib->ok()) {
      openh264_enc = reactor::CreateOpenH264VideoEncoderFactory(oh_lib);
      openh264_dec = reactor::CreateOpenH264VideoDecoderFactory(oh_lib);
    }
    // !ok(): degrade to "no OpenH264 backend"; SDP-side asserted by link.rs.
  }
#else
  if (opts->openh264_lib_path) {
    write_error(err, err_cap,
                "openh264_lib_path set but this build lacks OpenH264 support");
    return nullptr;
  }
#endif

  std::unique_ptr<webrtc::VideoEncoderFactory> apple_enc;
  std::unique_ptr<webrtc::VideoDecoderFactory> apple_dec;
#if defined(WEBRTC_MAC)
  apple_enc = reactor::CreateAppleHwVideoEncoderFactory();
  apple_dec = reactor::CreateAppleHwVideoDecoderFactory();
#endif

  std::unique_ptr<webrtc::VideoDecoderFactory> nvdec_dec;
#ifdef REACTOR_WEBRTC_NVDEC
  if (opts->use_nvdec) {
    std::string why;
    if (auto lib = reactor::OpenNvdec(/*device=*/0, &why)) {
      nvdec_dec = reactor::CreateNvdecVideoDecoderFactory(std::move(lib));
    } else {
      RTC_LOG(LS_INFO) << "NVDEC is not available, video decodes in software: "
                       << why;
    }
  }
#endif

  std::unique_ptr<webrtc::VideoEncoderFactory> nvenc_enc;
#ifdef REACTOR_WEBRTC_NVENC
  if (opts->use_nvenc) {
    std::string why;
    if (auto lib = reactor::OpenNvenc(/*device=*/0, &why)) {
      nvenc_enc = reactor::CreateNvencVideoEncoderFactory(std::move(lib));
    } else {
      RTC_LOG(LS_INFO) << "NVENC is not available, video encodes in software: "
                       << why;
    }
  }
#endif

  // Encoder-callback ownership is taken HERE — after every fallible step
  // above: an earlier return (bad options, OpenH264 path in a non-OpenH264
  // build, thread start) never constructs the state and never frees its
  // userdata, so the binding's own error cleanup owns exactly that region.
  // From here on, any failure destroys `state`, whose destructor is the one
  // place userdata gets freed — the binding must not free it a second time.
  std::shared_ptr<ReactorEncoderState> state;
  if (opts->encode_cb) {
    state = std::make_shared<ReactorEncoderState>(
        opts->encode_cb, opts->encode_userdata, opts->encode_free_ud,
        opts->encode_use_builtin, opts->encode_has_custom_slots,
        opts->encode_video_backend_for, opts->encode_rate_update);
  }

  auto f = std::make_unique<ReactorFactory>();
  f->network_thread   = webrtc::Thread::CreateWithSocketServer();
  f->worker_thread    = webrtc::Thread::Create();
  f->signaling_thread = webrtc::Thread::Create();
  if (!f->network_thread->Start() || !f->worker_thread->Start() ||
      !f->signaling_thread->Start()) {
    write_error(err, err_cap, "failed to start network/worker/signaling threads");
    return nullptr;
  }

  webrtc::scoped_refptr<webrtc::AudioDeviceModule> adm;
  if (!opts->use_platform_adm) {
    f->adm = webrtc::make_ref_counted<FrameAdm>();
    adm    = f->adm;
  }

  auto apm = build_apm(opts->apm_flags);

  auto video_encoders = std::make_unique<ReactorCompositeVideoEncoderFactory>(
      state, std::move(nvenc_enc), std::move(openh264_enc),
      std::move(apple_enc));
  f->video_encoders = video_encoders.get();
  f->factory = webrtc::CreatePeerConnectionFactory(
      f->network_thread.get(), f->worker_thread.get(),
      f->signaling_thread.get(), adm,
      webrtc::CreateBuiltinAudioEncoderFactory(),
      webrtc::CreateBuiltinAudioDecoderFactory(),
      std::move(video_encoders),
      std::make_unique<ReactorCompositeVideoDecoderFactory>(
          std::move(nvdec_dec), std::move(openh264_dec), std::move(apple_dec),
          state),
      /*audio_mixer=*/nullptr, /*audio_processing=*/apm,
      /*audio_frame_processor=*/nullptr, std::move(trials));
  if (!f->factory) {
    f->video_encoders = nullptr;
    write_error(err, err_cap, "CreatePeerConnectionFactory returned null");
    return nullptr;
  }
  return f.release();
}

// The current encoded payload of the frame in the callback — what an earlier
// set_data left, not the bytes the callback was first handed. Valid until the
// next set_data or the end of the callback.
const uint8_t* reactor_webrtc_encoded_frame_data(void* frame, size_t* len) {
  *len = 0;
  if (!frame) return nullptr;
  auto data = reinterpret_cast<webrtc::TransformableFrameInterface*>(frame)->GetData();
  *len = data.size();
  return data.data();
}

// Replace the encoded payload of the frame currently in the callback. Copies.
void reactor_webrtc_encoded_frame_set_data(void* frame, const uint8_t* data,
                                           size_t len) {
  if (!frame || !data) return;
  auto* f = reinterpret_cast<webrtc::TransformableFrameInterface*>(frame);
  f->SetData(std::span<const uint8_t>(data, len));
}

class ReactorFrameTransformer : public webrtc::FrameTransformerInterface {
 public:
  ReactorFrameTransformer(reactor_webrtc_encoded_frame_cb cb, void* userdata,
                          reactor_webrtc_userdata_free free_ud)
      : cb_(cb), userdata_(userdata), free_ud_(free_ud) {}
  // Runs when the last ref drops (senders/receivers hold their own), so the
  // binding's userdata outlives every possible callback.
  ~ReactorFrameTransformer() override {
    if (free_ud_) free_ud_(userdata_);
  }

  // Single callback: used by senders (one transform per sender).
  void RegisterTransformedFrameCallback(
      webrtc::scoped_refptr<webrtc::TransformedFrameCallback> cb) override {
    std::lock_guard<std::mutex> lock(mu_);
    send_sink_ = std::move(cb);
  }
  void UnregisterTransformedFrameCallback() override {
    std::lock_guard<std::mutex> lock(mu_);
    send_sink_ = nullptr;
  }
  // Per-ssrc callback: used by receivers (one transform can serve many ssrcs).
  void RegisterTransformedFrameSinkCallback(
      webrtc::scoped_refptr<webrtc::TransformedFrameCallback> cb,
      uint32_t ssrc) override {
    std::lock_guard<std::mutex> lock(mu_);
    recv_sinks_[ssrc] = std::move(cb);
  }
  void UnregisterTransformedFrameSinkCallback(uint32_t ssrc) override {
    std::lock_guard<std::mutex> lock(mu_);
    recv_sinks_.erase(ssrc);
  }

  void Transform(
      std::unique_ptr<webrtc::TransformableFrameInterface> frame) override {
    if (!frame) return;
    // Pick the sink for this frame: receive frames route by ssrc, send frames
    // use the single sender sink.
    webrtc::scoped_refptr<webrtc::TransformedFrameCallback> sink;
    {
      std::lock_guard<std::mutex> lock(mu_);
      auto it = recv_sinks_.find(frame->GetSsrc());
      if (it != recv_sinks_.end())
        sink = it->second;
      else
        sink = send_sink_;
    }

    int emit = 0;
    if (cb_) {
      // RTTI is on (use_rtti=true), so dynamic_cast distinguishes video/audio
      // and exposes IsKeyFrame.
      int is_audio = 0, is_key = 0;
      if (auto* v = dynamic_cast<webrtc::TransformableVideoFrameInterface*>(
              frame.get())) {
        is_key = v->IsKeyFrame() ? 1 : 0;
      } else if (dynamic_cast<webrtc::TransformableAudioFrameInterface*>(
                     frame.get())) {
        is_audio = 1;
      }
      const std::span<const uint8_t> data = frame->GetData();
      const std::string mime = frame->GetMimeType();
      const int direction =
          frame->GetDirection() ==
                  webrtc::TransformableFrameInterface::Direction::kReceiver
              ? 1
              : 0;
      auto ct = frame->CaptureTime();
      int64_t capture_ms = ct.has_value() ? ct->ms() : 0;
      ReactorEncodedFrame ef{
          direction,
          is_audio,
          is_key,
          frame->GetPayloadType(),
          frame->GetSsrc(),
          frame->GetTimestamp(),
          capture_ms,
          data.data(),
          data.size(),
          mime.c_str(),
          frame.get(),
      };
      emit = cb_(userdata_, &ef);
    }

    if (emit == 0 && sink) sink->OnTransformedFrame(std::move(frame));
    // else: dropped (decoder bypassed on receive; nothing sent on egress).
  }

 private:
  reactor_webrtc_encoded_frame_cb cb_;
  void* userdata_;
  reactor_webrtc_userdata_free free_ud_;
  std::mutex mu_;
  webrtc::scoped_refptr<webrtc::TransformedFrameCallback> send_sink_;
  std::map<uint32_t, webrtc::scoped_refptr<webrtc::TransformedFrameCallback>>
      recv_sinks_;
};

// Owns one reference to the transformer (the sender/receiver keep their own).
struct ReactorTransformerHandle {
  webrtc::scoped_refptr<ReactorFrameTransformer> t;
};

// Create an encoded-frame transformer. `cb` fires per encoded frame (see
// ReactorEncodedFrame); `free_ud` (nullable) frees `userdata` when the
// transformer is finally destroyed. Returns an owned handle
// (free with reactor_webrtc_frame_transformer_destroy) or null.
void* reactor_webrtc_frame_transformer_create(
    reactor_webrtc_encoded_frame_cb cb, void* userdata,
    reactor_webrtc_userdata_free free_ud) {
  auto t = webrtc::make_ref_counted<ReactorFrameTransformer>(cb, userdata,
                                                             free_ud);
  return new ReactorTransformerHandle{std::move(t)};
}

// Attach the transformer to the transceiver's sender (encoder -> packetizer).
// Returns 1 on success, 0 on failure.
int reactor_webrtc_rtp_transceiver_set_sender_transform(void* transceiver,
                                                        void* transformer) {
  auto* h = reinterpret_cast<ReactorTransceiver*>(transceiver);
  auto* th = reinterpret_cast<ReactorTransformerHandle*>(transformer);
  if (!h || !h->tc || !th || !h->tc->sender()) return 0;
  h->tc->sender()->SetFrameTransformer(th->t);
  return 1;
}

// Floor for the receiver's jitter buffer, in seconds (libwebrtc clamps it to
// 0..10 s); `has_delay` 0 returns it to the default. Cached by the receiver
// when it has no stream yet, so it can be set before the first frame.
// Returns 1 on success, 0 on failure.
int reactor_webrtc_rtp_transceiver_set_jitter_buffer_minimum_delay(
    void* transceiver, int has_delay, double delay_seconds) {
  auto* h = reinterpret_cast<ReactorTransceiver*>(transceiver);
  if (!h || !h->tc || !h->tc->receiver()) return 0;
  h->tc->receiver()->SetJitterBufferMinimumDelay(
      has_delay ? std::optional<double>(delay_seconds) : std::nullopt);
  return 1;
}

// Attach the transformer to the transceiver's receiver (depacketizer ->
// decoder). Returns 1 on success, 0 on failure.
int reactor_webrtc_rtp_transceiver_set_receiver_transform(void* transceiver,
                                                          void* transformer) {
  auto* h = reinterpret_cast<ReactorTransceiver*>(transceiver);
  auto* th = reinterpret_cast<ReactorTransformerHandle*>(transformer);
  if (!h || !h->tc || !th || !h->tc->receiver()) return 0;
  h->tc->receiver()->SetFrameTransformer(th->t);
  return 1;
}

// Release a transformer handle (our reference; sender/receiver keep theirs).
void reactor_webrtc_frame_transformer_destroy(void* transformer) {
  delete reinterpret_cast<ReactorTransformerHandle*>(transformer);
}

// Identity of the native track behind this handle, as an opaque value — not an
// owning handle, on the same terms as
// reactor_webrtc_rtp_transceiver_sender_track_id, whose value this is comparable
// with. Returns 0 for a handle with no track.
uintptr_t reactor_webrtc_media_stream_track_id(void* track) {
  auto* h = reinterpret_cast<ReactorMediaStreamTrack*>(track);
  if (!h) return 0;
  return reinterpret_cast<uintptr_t>(h->track.get());
}

// Destroy a track handle (detaches any sink and releases the track + source).
void reactor_webrtc_media_stream_track_destroy(void* track) {
  auto* h = reinterpret_cast<ReactorMediaStreamTrack*>(track);
  if (h && h->track) {
    if (h->sink && h->track->kind() == "video") {
      static_cast<webrtc::VideoTrackInterface*>(h->track.get())
          ->RemoveSink(h->sink.get());
    }
    if (h->audio_sink && h->track->kind() == "audio") {
      static_cast<webrtc::AudioTrackInterface*>(h->track.get())
          ->RemoveSink(h->audio_sink.get());
    }
  }
  delete h;
}

// ── Stats ─────────────────────────────────────────────────────────────────────

// Request a stats snapshot from the peer connection. `callback(userdata,
// entries, count)` fires once on the WebRTC signaling thread — `entries` is a
// pointer to a temporary array valid only for the duration of the call. If
// the peer connection is closed or not set, `callback` is called with count=0.
void reactor_webrtc_peer_connection_get_stats(
    void* pc, void* userdata,
    void (*callback)(void* userdata, const ReactorStatEntry* entries, int count)) {
  auto* rpc = reinterpret_cast<ReactorPeerConnection*>(pc);
  if (!rpc || !rpc->pc) {
    if (callback) callback(userdata, nullptr, 0);
    return;
  }
  // Take an extra ref before GetStats() sees this object, released at the end
  // of OnStatsDelivered — see the comment there for why. `cb` itself is a
  // second, independent reference that still unwinds normally at the end of
  // this function.
  webrtc::scoped_refptr<StatsCallback> cb =
      webrtc::make_ref_counted<StatsCallback>(userdata, callback);
  cb->AddRef();
  rpc->pc->GetStats(cb.get());
}

// Read the SCTP association's metrics on the network thread and hand them to
// `callback` exactly once: with the metrics and 1, or with null and 0 when
// there are none (no data channel has created the association yet, or it is
// not a dcsctp one). Never blocks the caller; `callback` runs on the network
// thread, and the metrics pointer is valid only during the call.
void reactor_webrtc_peer_connection_sctp_metrics(
    void* pc, void* userdata,
    void (*callback)(void* userdata, const ReactorSctpMetrics* metrics, int ok)) {
  auto* rpc = reinterpret_cast<ReactorPeerConnection*>(pc);
  if (!rpc || !rpc->pc || !rpc->network_thread) {
    if (callback) callback(userdata, nullptr, 0);
    return;
  }
  webrtc::scoped_refptr<webrtc::PeerConnectionInterface> conn = rpc->pc;
  rpc->network_thread->PostTask([conn, userdata, callback] {
    // Already on the network thread: the proxy runs GetSctpTransport() here
    // directly, internal() may be read here, and the patch's own hop in
    // GetMetrics() is for callers on other threads. Two hops are kept on
    // purpose: this one, so the caller never blocks, and the patch's, so the
    // method stays safe to call from anywhere.
    std::optional<dcsctp::Metrics> metrics;
    webrtc::scoped_refptr<webrtc::SctpTransportInterface> transport =
        conn->GetSctpTransport();
    // GetSctpTransport hands back the concrete transport, not a proxy.
    if (auto* sctp = dynamic_cast<webrtc::SctpTransport*>(transport.get())) {
      if (auto* dc = dynamic_cast<webrtc::DcSctpTransport*>(sctp->internal())) {
        metrics = dc->GetMetrics();
      }
    }
    if (!metrics) {
      if (callback) callback(userdata, nullptr, 0);
      return;
    }
    ReactorSctpMetrics out{};
    out.tx_packets                = metrics->tx_packets_count;
    out.tx_messages               = metrics->tx_messages_count;
    out.rtx_packets               = metrics->rtx_packets_count;
    out.rtx_bytes                 = metrics->rtx_bytes_count;
    out.rx_packets                = metrics->rx_packets_count;
    out.rx_messages               = metrics->rx_messages_count;
    out.cwnd_bytes                = metrics->cwnd_bytes;
    out.unack_data                = metrics->unack_data_count;
    out.srtt_ms                   = metrics->srtt_ms;
    out.peer_rwnd_bytes           = metrics->peer_rwnd_bytes;
    out.uses_message_interleaving = metrics->uses_message_interleaving ? 1 : 0;
    if (callback) callback(userdata, &out, 1);
  });
}

}  // extern "C"

// ── Standalone video codecs ───────────────────────────────────────────────────
// libwebrtc's video encoders and decoders, driven directly instead of through a
// PeerConnection: one frame in, its output back before the call returns. The
// backends are the ones the PeerConnectionFactory routes each codec to: for
// H264 VideoToolbox on Apple and a loaded OpenH264; for VP8, VP9 and AV1
// libwebrtc's builtin software codecs (libvpx, libaom, dav1d). Each codec's
// backends are listed hardware first.
//
// Each encoder or decoder is driven by one thread at a time (the Rust wrapper
// takes `&mut self`). Backends that call back on a thread of their own
// (VideoToolbox) are waited for, matched by the RTP timestamp the wrapper
// stamps on each frame, so an output that arrives after its call gave up is
// dropped rather than handed to the next call.

extern "C" {
// Layouts must match the repr(C) structs in reactor-webrtc-sys/src/lib.rs.
struct ReactorCodecSupport {
  int32_t direction;  // 0 = encode, 1 = decode
  int32_t codec;      // webrtc::VideoCodecType value (H264 = 4)
  int32_t hardware;   // 1 = hardware-backed
  char implementation[64];
};

struct ReactorVideoEncoderConfig {
  uint32_t size;  // sizeof(ReactorVideoEncoderConfig)
  int32_t codec;
  int32_t width;
  int32_t height;
  uint32_t bitrate_bps;
  double framerate;
  int32_t backend;  // 0 = hardware first, 1 = hardware only, 2 = software only
};

struct ReactorCodecEncodedFrame {
  const uint8_t* data;
  size_t len;
  int32_t is_key_frame;
  int32_t width;
  int32_t height;
};

}  // extern "C"

static_assert(sizeof(ReactorCodecSupport) == 76,
              "ReactorCodecSupport changed size — update lib.rs too");
static_assert(sizeof(ReactorVideoEncoderConfig) == 40,
              "ReactorVideoEncoderConfig changed size — update lib.rs too");
static_assert(sizeof(void*) != 8 || sizeof(ReactorCodecEncodedFrame) == 32,
              "ReactorCodecEncodedFrame changed size — update lib.rs too");

namespace {

constexpr int kCodecBackendAuto = 0;
constexpr int kCodecBackendHardware = 1;
constexpr int kCodecBackendSoftware = 2;

// The frame rates an encoder takes. The frame interval is turned into whole
// RTP ticks and microseconds, and the rate into a whole maxFramerate; inside
// this range every one of those conversions fits its integer type. Keep in
// step with the range in reactor-webrtc's codec/encoder.rs.
constexpr double kMinFramerate = 0.01;
constexpr double kMaxFramerate = 1000.0;

// False for NaN and infinities as well.
bool FramerateInRange(double fps) {
  return fps >= kMinFramerate && fps <= kMaxFramerate;
}

// How long a call waits for a backend that delivers on its own thread. Far
// above any real frame's encode or decode time; reaching it means the backend
// dropped the frame without saying so. Backends that deliver within Encode()
// never wait for it.
constexpr auto kCodecWait = std::chrono::seconds(3);

void InAutoreleasePool(const std::function<void()>& fn) {
#if defined(WEBRTC_MAC)
  reactor::RunInAutoreleasePool(fn);
#else
  fn();
#endif
}

int CodecCores() {
  const unsigned n = std::thread::hardware_concurrency();
  return n == 0 ? 1 : static_cast<int>(std::min(n, 16u));
}

// The SDP format the H264 backends are created with: constrained baseline,
// so no B-frames, in packetization mode 1, at level 5.2. VideoToolbox holds
// the stream to the level it is given, and the 3.1 a peer connection offers
// stops at 1280x720; 5.2 takes 4096x2304. OpenH264 ignores the format.
webrtc::SdpVideoFormat StandaloneH264Format() {
  return webrtc::SdpVideoFormat("H264", {{"level-asymmetry-allowed", "1"},
                                         {"packetization-mode", "1"},
                                         {"profile-level-id", "42e034"}});
}

// The SDP format the backends of `codec` (a webrtc::VideoCodecType) are
// created with. VP9 and AV1 use profile 0 and H.265 Main: 8-bit 4:2:0, what
// I420 carries.
webrtc::SdpVideoFormat StandaloneFormat(int codec) {
  switch (codec) {
    case webrtc::kVideoCodecH265:
      return reactor::H265MainFormat();
    case webrtc::kVideoCodecVP8:
      return webrtc::SdpVideoFormat::VP8();
    case webrtc::kVideoCodecVP9:
      return webrtc::SdpVideoFormat::VP9Profile0();
    case webrtc::kVideoCodecAV1:
      return webrtc::SdpVideoFormat::AV1Profile0();
    default:
      return StandaloneH264Format();
  }
}

// Converts `pixels` (kPixelFormatBgra or kPixelFormatRgb24) to a fresh I420
// buffer; null on an unknown format.
webrtc::scoped_refptr<webrtc::I420Buffer> PixelsToI420(const uint8_t* pixels,
                                                       int width, int height,
                                                       int pixel_format) {
  if (pixel_format != kPixelFormatBgra && pixel_format != kPixelFormatRgb24)
    return nullptr;
  webrtc::scoped_refptr<webrtc::I420Buffer> buffer =
      webrtc::I420Buffer::Create(width, height);
  if (pixel_format == kPixelFormatRgb24) {
    // Through BGRA, for the reason given in
    // reactor_webrtc_video_track_push_frame_format_ts.
    std::vector<uint8_t> bgra(static_cast<size_t>(width) * height * 4);
    libyuv::RAWToARGB(pixels, width * 3, bgra.data(), width * 4, width, height);
    libyuv::ARGBToI420(bgra.data(), width * 4, buffer->MutableDataY(),
                       buffer->StrideY(), buffer->MutableDataU(),
                       buffer->StrideU(), buffer->MutableDataV(),
                       buffer->StrideV(), width, height);
  } else {
    libyuv::ARGBToI420(pixels, width * 4, buffer->MutableDataY(),
                       buffer->StrideY(), buffer->MutableDataU(),
                       buffer->StrideU(), buffer->MutableDataV(),
                       buffer->StrideV(), width, height);
  }
  return buffer;
}

// One way to run one codec: a factory pair and what it is. A factory is null
// in a direction it cannot run the codec in (libwebrtc built without an AV1
// encoder, say). Factories may be shared between the entries of several
// codecs.
struct StandaloneBackend {
  int codec = webrtc::kVideoCodecH264;  // webrtc::VideoCodecType
  std::string encoder_name;
  std::string decoder_name;
  bool hardware = false;
  // Its encoder delivers a frame, if at all, before Encode() returns: no
  // callback by then means the frame was dropped.
  bool synchronous = false;
  std::shared_ptr<webrtc::VideoEncoderFactory> encoders;
  std::shared_ptr<webrtc::VideoDecoderFactory> decoders;
};

constexpr int kCodecEncode = 0;
constexpr int kCodecDecode = 1;

// Whether `formats` lists `codec`'s standalone format.
bool ListsCodec(const std::vector<webrtc::SdpVideoFormat>& formats,
                int codec) {
  const webrtc::SdpVideoFormat want = StandaloneFormat(codec);
  for (const auto& f : formats)
    if (f.IsSameCodec(want)) return true;
  return false;
}

// What `reactor_webrtc_codec_context_create` returns, behind a shared_ptr so
// every encoder and decoder keeps the backends (and a loaded OpenH264) alive.
struct StandaloneCodecContext {
  StandaloneCodecContext() : env(webrtc::CreateEnvironment()) {}
  webrtc::Environment env;
  // Every codec's backends, grouped by codec, hardware first within each.
  std::vector<StandaloneBackend> backends;
  // Factory Create() calls are serialised: nothing promises they are
  // thread-safe, and encoders are created far less often than they encode.
  std::mutex create_mu;

  // The backends `backend` (kCodecBackend*) allows for `codec` in
  // `direction` (kCodecEncode or kCodecDecode), in the order to try them.
  std::vector<StandaloneBackend*> Candidates(int codec, int backend,
                                             int direction) {
    std::vector<StandaloneBackend*> out;
    for (auto& b : backends) {
      if (b.codec != codec) continue;
      if (direction == kCodecEncode ? !b.encoders : !b.decoders) continue;
      if (backend == kCodecBackendHardware && !b.hardware) continue;
      if (backend == kCodecBackendSoftware && b.hardware) continue;
      out.push_back(&b);
    }
    return out;
  }
};

struct StandaloneContextHandle {
  std::shared_ptr<StandaloneCodecContext> ctx;
};

class StandaloneVideoEncoder : public webrtc::EncodedImageCallback {
 public:
  ~StandaloneVideoEncoder() override { Close(); }

  // Creates and initialises the first backend in `candidates` that accepts the
  // settings. On failure writes why into `why`.
  bool Open(std::shared_ptr<StandaloneCodecContext> ctx,
            const std::vector<StandaloneBackend*>& candidates,
            const ReactorVideoEncoderConfig& cfg, std::string* why) {
    ctx_ = std::move(ctx);
    codec_ = cfg.codec;
    width_ = cfg.width;
    height_ = cfg.height;
    bitrate_bps_ = cfg.bitrate_bps;
    framerate_ = cfg.framerate;
    for (StandaloneBackend* b : candidates) {
      std::unique_ptr<webrtc::VideoEncoder> enc;
      {
        std::lock_guard<std::mutex> lock(ctx_->create_mu);
        InAutoreleasePool([&] {
          enc = b->encoders->Create(ctx_->env, StandaloneFormat(codec_));
        });
      }
      if (!enc) {
        *why += b->encoder_name + ": no encoder; ";
        continue;
      }
      encoder_ = std::move(enc);
      if (Init(width_, height_)) {
        name_ = b->encoder_name;
        hardware_ = b->hardware;
        synchronous_ = b->synchronous;
        return true;
      }
      *why += b->encoder_name + ": InitEncode failed; ";
      Close();
    }
    if (why->empty()) *why = "no backend for this codec";
    return false;
  }

  // Ignores a frame rate outside [kMinFramerate, kMaxFramerate].
  void SetRates(uint32_t bitrate_bps, double framerate) {
    if (!FramerateInRange(framerate)) return;
    bitrate_bps_ = bitrate_bps;
    framerate_ = framerate;
    ApplyRates();
  }

  // 1 = an encoded frame in `out`, 0 = the backend dropped the frame, -1 =
  // error (in `why`).
  int Encode(const uint8_t* pixels, int width, int height, int pixel_format,
             bool key_frame, ReactorCodecEncodedFrame* out, std::string* why) {
    if (!encoder_) {
      *why = "encoder is closed";
      return -1;
    }
    if (width != width_ || height != height_) {
      // A new size needs a new sequence: re-initialise, which starts with a
      // key frame whatever was asked.
      int32_t rc = 0;
      InAutoreleasePool([&] { rc = encoder_->Release(); });
      (void)rc;
      if (!Init(width, height)) {
        // The old session is released too: force a re-init on the next
        // call, whatever its size.
        width_ = 0;
        height_ = 0;
        *why = "InitEncode failed for the new frame size";
        return -1;
      }
      width_ = width;
      height_ = height;
      key_frame = true;
    }
    webrtc::scoped_refptr<webrtc::I420Buffer> i420 =
        PixelsToI420(pixels, width, height, pixel_format);
    if (!i420) {
      *why = "unknown pixel format";
      return -1;
    }
    // Timestamps of our own, evenly spaced at the configured rate: backends
    // pace their rate control by them, and VideoToolbox wants them to grow.
    const double fps = FramerateInRange(framerate_) ? framerate_ : 30.0;
    const uint32_t rtp = next_rtp_;
    next_rtp_ += std::max<uint32_t>(1, static_cast<uint32_t>(90000.0 / fps));
    const int64_t ts_us = next_ts_us_;
    next_ts_us_ += std::max<int64_t>(1, static_cast<int64_t>(1e6 / fps));
    webrtc::VideoFrame frame = webrtc::VideoFrame::Builder()
                                   .set_video_frame_buffer(i420)
                                   .set_rtp_timestamp(rtp)
                                   .set_timestamp_us(ts_us)
                                   .build();
    {
      std::lock_guard<std::mutex> lock(mu_);
      waiting_ = true;
      waiting_rtp_ = rtp;
      done_ = false;
      dropped_ = false;
      encoded_.clear();
    }
    const std::vector<webrtc::VideoFrameType> types{
        key_frame ? webrtc::VideoFrameType::kVideoFrameKey
                  : webrtc::VideoFrameType::kVideoFrameDelta};
    int32_t rc = 0;
    InAutoreleasePool([&] { rc = encoder_->Encode(frame, &types); });
    std::unique_lock<std::mutex> lock(mu_);
    if (rc == WEBRTC_VIDEO_CODEC_NO_OUTPUT && !done_) {
      // The backend skipped the frame.
      waiting_ = false;
      return 0;
    }
    if (rc != WEBRTC_VIDEO_CODEC_OK) {
      waiting_ = false;
      *why = "Encode returned " + std::to_string(rc);
      return -1;
    }
    if (synchronous_ && !done_) {
      // Nothing came out of a backend that delivers within Encode(): it
      // skipped the frame without a callback.
      waiting_ = false;
      return 0;
    }
    const bool finished = cv_.wait_for(lock, kCodecWait, [&] { return done_; });
    waiting_ = false;
    if (!finished) {
      *why = "the encoder produced nothing in time";
      return -1;
    }
    if (dropped_) return 0;
    out->data = encoded_.data();
    out->len = encoded_.size();
    out->is_key_frame = encoded_key_ ? 1 : 0;
    out->width = encoded_width_ > 0 ? encoded_width_ : width_;
    out->height = encoded_height_ > 0 ? encoded_height_ : height_;
    return 1;
  }

  Result OnEncodedImage(const webrtc::EncodedImage& image,
                        const webrtc::CodecSpecificInfo*) override {
    std::lock_guard<std::mutex> lock(mu_);
    if (waiting_ && !done_ && image.RtpTimestamp() == waiting_rtp_) {
      encoded_.assign(image.data(), image.data() + image.size());
      encoded_key_ = image.IsKey();
      encoded_width_ = static_cast<int>(image._encodedWidth);
      encoded_height_ = static_cast<int>(image._encodedHeight);
      done_ = true;
      cv_.notify_all();
    }
    return Result(Result::OK);
  }

  void OnFrameDropped(uint32_t rtp_timestamp, int, bool) override {
    std::lock_guard<std::mutex> lock(mu_);
    if (waiting_ && !done_ && rtp_timestamp == waiting_rtp_) {
      dropped_ = true;
      done_ = true;
      cv_.notify_all();
    }
  }

  const std::string& name() const { return name_; }
  bool hardware() const { return hardware_; }

 private:
  bool Init(int width, int height) {
    webrtc::VideoCodec codec;
    codec.codecType = static_cast<webrtc::VideoCodecType>(codec_);
    codec.width = static_cast<uint16_t>(width);
    codec.height = static_cast<uint16_t>(height);
    const unsigned kbps = std::max(1u, bitrate_bps_ / 1000);
    codec.startBitrate = kbps;
    codec.maxBitrate = kbps;
    codec.minBitrate = std::min(30u, kbps);
    codec.maxFramerate = static_cast<uint32_t>(
        std::max(1.0, framerate_ > 0 ? std::ceil(framerate_) : 30.0));
    codec.mode = webrtc::VideoCodecMode::kRealtimeVideo;
    codec.numberOfSimulcastStreams = 1;
    // One spatial and one temporal layer, every frame referencing the one
    // before it. The rate is held by quantisation, never by dropping frames.
    codec.SetFrameDropEnabled(false);
    switch (codec_) {
      case webrtc::kVideoCodecVP8:
        codec.qpMax = 56;
        codec.SetScalabilityMode(webrtc::ScalabilityMode::kL1T1);
        *codec.VP8() = webrtc::VideoEncoder::GetDefaultVp8Settings();
        codec.VP8()->numberOfTemporalLayers = 1;
        codec.VP8()->automaticResizeOn = false;
        codec.VP8()->denoisingOn = false;
        break;
      case webrtc::kVideoCodecVP9:
        codec.qpMax = 56;
        codec.SetScalabilityMode(webrtc::ScalabilityMode::kL1T1);
        *codec.VP9() = webrtc::VideoEncoder::GetDefaultVp9Settings();
        codec.VP9()->numberOfTemporalLayers = 1;
        codec.VP9()->numberOfSpatialLayers = 1;
        codec.VP9()->flexibleMode = false;
        codec.VP9()->automaticResizeOn = false;
        codec.VP9()->denoisingOn = false;
        codec.VP9()->interLayerPred = webrtc::InterLayerPredMode::kOff;
        // The single spatial layer, as a peer connection configures it.
        codec.spatialLayers[0].width = width;
        codec.spatialLayers[0].height = height;
        codec.spatialLayers[0].maxFramerate =
            static_cast<float>(codec.maxFramerate);
        codec.spatialLayers[0].numberOfTemporalLayers = 1;
        codec.spatialLayers[0].minBitrate = codec.minBitrate;
        codec.spatialLayers[0].targetBitrate = kbps;
        codec.spatialLayers[0].maxBitrate = kbps;
        codec.spatialLayers[0].qpMax = codec.qpMax;
        codec.spatialLayers[0].active = true;
        break;
      case webrtc::kVideoCodecAV1:
        codec.qpMax = 56;
        codec.SetScalabilityMode(webrtc::ScalabilityMode::kL1T1);
        codec.AV1()->automatic_resize_on = false;
        break;
      case webrtc::kVideoCodecH265:
        // No codec-specific settings: NVENC, its one encoder, reads the
        // size, rates and QP range.
        codec.qpMax = 51;
        codec.SetScalabilityMode(webrtc::ScalabilityMode::kL1T1);
        break;
      default:
        codec.qpMax = 51;
        *codec.H264() = webrtc::VideoEncoder::GetDefaultH264Settings();
        codec.H264()->numberOfTemporalLayers = 1;
        break;
    }
    if (codec_ != webrtc::kVideoCodecH264) {
      // The single stream, as a peer connection configures it for libvpx
      // and libaom.
      webrtc::SimulcastStream& stream = codec.simulcastStream[0];
      stream.width = width;
      stream.height = height;
      stream.maxFramerate = static_cast<float>(codec.maxFramerate);
      stream.numberOfTemporalLayers = 1;
      stream.minBitrate = codec.minBitrate;
      stream.targetBitrate = kbps;
      stream.maxBitrate = kbps;
      stream.qpMax = codec.qpMax;
      stream.active = true;
    }
    const webrtc::VideoEncoder::Settings settings(
        webrtc::VideoEncoder::Capabilities(/*loss_notification=*/false),
        CodecCores(), /*max_payload_size=*/1200);
    int rc = WEBRTC_VIDEO_CODEC_ERROR;
    InAutoreleasePool([&] {
      encoder_->RegisterEncodeCompleteCallback(this);
      rc = encoder_->InitEncode(&codec, settings);
    });
    if (rc != WEBRTC_VIDEO_CODEC_OK) return false;
    ApplyRates();
    return true;
  }

  void ApplyRates() {
    if (!encoder_) return;
    webrtc::VideoBitrateAllocation allocation;
    allocation.SetBitrate(0, 0, bitrate_bps_);
    const webrtc::VideoEncoder::RateControlParameters params(
        allocation, framerate_ > 0 ? framerate_ : 30.0);
    InAutoreleasePool([&] { encoder_->SetRates(params); });
  }

  void Close() {
    if (!encoder_) return;
    InAutoreleasePool([&] {
      encoder_->Release();
      encoder_.reset();
    });
  }

  std::shared_ptr<StandaloneCodecContext> ctx_;
  std::unique_ptr<webrtc::VideoEncoder> encoder_;
  std::string name_;
  bool hardware_ = false;
  int codec_ = webrtc::kVideoCodecH264;
  bool synchronous_ = false;
  int width_ = 0;
  int height_ = 0;
  uint32_t bitrate_bps_ = 0;
  double framerate_ = 30.0;
  uint32_t next_rtp_ = 0;
  int64_t next_ts_us_ = 0;

  std::mutex mu_;
  std::condition_variable cv_;
  bool waiting_ = false;
  uint32_t waiting_rtp_ = 0;
  bool done_ = false;
  bool dropped_ = false;
  std::vector<uint8_t> encoded_;
  bool encoded_key_ = false;
  int encoded_width_ = 0;
  int encoded_height_ = 0;
};

class StandaloneVideoDecoder : public webrtc::DecodedImageCallback {
 public:
  ~StandaloneVideoDecoder() override { Close(); }

  // Opens the first backend in `candidates` that creates and configures a
  // decoder. A hardware decoder followed in `candidates` by a software one of
  // the codec (kCodecBackendAuto lists both) falls back to it, as a peer
  // connection's does: on a stream the hardware does not decode (NVDEC
  // answers WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE for a size, bit depth or
  // decoder its GPU does not have), the software decoder takes over from that
  // frame on. The decoder keeps the hardware backend's name.
  bool Open(std::shared_ptr<StandaloneCodecContext> ctx,
            const std::vector<StandaloneBackend*>& candidates, int codec,
            std::string* why) {
    ctx_ = std::move(ctx);
    codec_ = codec;
    for (size_t i = 0; i < candidates.size(); ++i) {
      StandaloneBackend* b = candidates[i];
      std::unique_ptr<webrtc::VideoDecoder> dec = CreateOn(b);
      if (!dec) {
        *why += b->decoder_name + ": no decoder; ";
        continue;
      }
      if (b->hardware) {
        for (size_t j = i + 1; j < candidates.size(); ++j) {
          if (candidates[j]->hardware) continue;
          if (std::unique_ptr<webrtc::VideoDecoder> software =
                  CreateOn(candidates[j])) {
            dec = webrtc::CreateVideoDecoderSoftwareFallbackWrapper(
                ctx_->env, std::move(software), std::move(dec));
          }
          break;
        }
      }
      decoder_ = std::move(dec);
      if (Configure()) {
        name_ = b->decoder_name;
        hardware_ = b->hardware;
        return true;
      }
      *why += b->decoder_name + ": Configure failed; ";
      Close();
    }
    if (why->empty()) *why = "no backend for this codec";
    return false;
  }

  // Drops every reference the decoder holds: the next frame must be one a
  // fresh decoder can start from.
  bool Reset() {
    if (!decoder_) return false;
    InAutoreleasePool([&] { decoder_->Release(); });
    return Configure();
  }

  // Decodes one frame and converts its picture once, straight into the buffer
  // that `alloc(userdata, width, height, bytes)` returns for its size. 1 with the
  // size in `width`/`height`, 0 = no picture for this input (`alloc` is not
  // called), -1 = error (in `why`), including `alloc` returning null.
  int DecodeInto(const uint8_t* data, size_t len, bool key_frame,
                 int pixel_format,
                 uint8_t* (*alloc)(void*, int32_t, int32_t, size_t),
                 void* userdata, int32_t* width, int32_t* height,
                 std::string* why) {
    std::optional<webrtc::VideoFrame> frame;
    const int rc = DecodeFrame(data, len, key_frame, pixel_format, &frame, why);
    if (rc <= 0) return rc;
    int result = -1;
    InAutoreleasePool([&] {
      webrtc::scoped_refptr<webrtc::VideoFrameBuffer> buffer =
          frame->video_frame_buffer();
      frame.reset();
      const int w = buffer->width(), h = buffer->height();
      uint8_t* dst = alloc(userdata, w, h, PixelBytes(w, h, pixel_format));
      if (!dst) {
        *why = "no buffer for the " + std::to_string(w) + "x" +
               std::to_string(h) + " picture";
        return;
      }
      if (!WritePixels(*buffer, pixel_format, dst)) {
        *why = "the decoded frame could not be converted";
        return;
      }
      *width = w;
      *height = h;
      result = 1;
    });
    return result;
  }

  // Decodes one frame into `*frame_out`: 1 with its picture, 0 with none,
  // -1 on error (in `why`).
  int DecodeFrame(const uint8_t* data, size_t len, bool key_frame,
                  int pixel_format,
                  std::optional<webrtc::VideoFrame>* frame_out,
                  std::string* why) {
    if (!decoder_) {
      *why = "decoder is closed";
      return -1;
    }
    if (pixel_format != kPixelFormatBgra && pixel_format != kPixelFormatRgb24) {
      *why = "unknown pixel format";
      return -1;
    }
    const uint32_t rtp = next_rtp_;
    next_rtp_ += 3000;
    webrtc::EncodedImage image;
    image.SetEncodedData(webrtc::EncodedImageBuffer::Create(data, len));
    image.SetFrameType(key_frame ? webrtc::VideoFrameType::kVideoFrameKey
                                 : webrtc::VideoFrameType::kVideoFrameDelta);
    image.SetRtpTimestamp(rtp);
    {
      std::lock_guard<std::mutex> lock(mu_);
      waiting_ = true;
      waiting_rtp_ = rtp;
      done_ = false;
      decoded_.reset();
    }
    int32_t rc = 0;
    InAutoreleasePool([&] { rc = decoder_->Decode(image, /*render_time_ms=*/0); });
    std::optional<webrtc::VideoFrame>& frame = *frame_out;
    {
      std::unique_lock<std::mutex> lock(mu_);
      if (rc == WEBRTC_VIDEO_CODEC_NO_OUTPUT && !done_) {
        waiting_ = false;
        return 0;
      }
      if (rc != WEBRTC_VIDEO_CODEC_OK && rc != WEBRTC_VIDEO_CODEC_NO_OUTPUT) {
        waiting_ = false;
        *why = "Decode returned " + std::to_string(rc);
        return -1;
      }
      const bool finished =
          cv_.wait_for(lock, kCodecWait, [&] { return done_; });
      waiting_ = false;
      if (!finished) {
        *why = "the decoder produced nothing in time";
        return -1;
      }
      frame = std::move(decoded_);
      decoded_.reset();
    }
    return frame ? 1 : 0;
  }

  int32_t Decoded(webrtc::VideoFrame& frame) override {
    std::lock_guard<std::mutex> lock(mu_);
    if (waiting_ && !done_ && frame.rtp_timestamp() == waiting_rtp_) {
      decoded_ = frame;
      done_ = true;
      cv_.notify_all();
    }
    return WEBRTC_VIDEO_CODEC_OK;
  }

  const std::string& name() const { return name_; }
  bool hardware() const { return hardware_; }

 private:
  // A decoder of this codec on `backend`, or null.
  std::unique_ptr<webrtc::VideoDecoder> CreateOn(StandaloneBackend* backend) {
    std::unique_ptr<webrtc::VideoDecoder> dec;
    std::lock_guard<std::mutex> lock(ctx_->create_mu);
    InAutoreleasePool([&] {
      dec = backend->decoders->Create(ctx_->env, StandaloneFormat(codec_));
    });
    return dec;
  }

  bool Configure() {
    webrtc::VideoDecoder::Settings settings;
    settings.set_codec_type(static_cast<webrtc::VideoCodecType>(codec_));
    settings.set_number_of_cores(CodecCores());
    bool ok = false;
    InAutoreleasePool([&] {
      ok = decoder_->Configure(settings);
      if (ok) decoder_->RegisterDecodeCompleteCallback(this);
    });
    return ok;
  }

  void Close() {
    if (!decoder_) return;
    InAutoreleasePool([&] {
      decoder_->Release();
      decoder_.reset();
    });
  }

  std::shared_ptr<StandaloneCodecContext> ctx_;
  std::unique_ptr<webrtc::VideoDecoder> decoder_;
  std::string name_;
  bool hardware_ = false;
  int codec_ = webrtc::kVideoCodecH264;
  uint32_t next_rtp_ = 0;

  std::mutex mu_;
  std::condition_variable cv_;
  bool waiting_ = false;
  uint32_t waiting_rtp_ = 0;
  bool done_ = false;
  std::optional<webrtc::VideoFrame> decoded_;
};

}  // namespace

extern "C" {

// Collects the codec backends this process can run. `openh264_lib_path`
// (may be null) is loaded as the software H264 backend; a path that does not
// load, or one given to a build without OpenH264, fails the create. Nonzero
// `use_nvdec` adds NVDEC as the hardware decoder of each of H264, H265, VP8,
// VP9 and AV1 the first visible NVIDIA GPU decodes (Linux); nonzero
// `use_nvenc` adds NVENC as the hardware encoder of each of H264, H265 and AV1
// it encodes. A codec the GPU does not run is left out, which the
// capabilities show; H265 runs on nothing else. VP8,
// VP9 and AV1 run on libwebrtc's builtin software codecs, in each direction
// the library was built with.
void* reactor_webrtc_codec_context_create(const char* openh264_lib_path,
                                          int use_nvdec, int use_nvenc,
                                          char* err, int err_cap) {
  auto ctx = std::make_shared<StandaloneCodecContext>();
#ifdef REACTOR_WEBRTC_NVENC
  if (use_nvenc) {
    std::string why;
    auto lib = reactor::OpenNvenc(/*device=*/0, &why);
    if (!lib) {
      RTC_LOG(LS_INFO) << "NVENC is not available to the standalone codecs: "
                       << why;
    } else {
      // One factory, an entry per codec the GPU encodes: hardware encoders,
      // ahead of the software ones added below. NVENC delivers each frame
      // within Encode().
      std::shared_ptr<webrtc::VideoEncoderFactory> encoders =
          reactor::CreateNvencVideoEncoderFactory(lib);
      for (int codec : {webrtc::kVideoCodecH264, webrtc::kVideoCodecH265,
                        webrtc::kVideoCodecAV1}) {
        if (!reactor::NvencEncodes(*lib, static_cast<webrtc::VideoCodecType>(codec)))
          continue;
        StandaloneBackend nv;
        nv.codec = codec;
        nv.encoder_name = "NVENC";
        nv.hardware = true;
        nv.synchronous = true;
        nv.encoders = encoders;
        ctx->backends.push_back(std::move(nv));
      }
    }
  }
#else
  (void)use_nvenc;
#endif
#ifdef REACTOR_WEBRTC_NVDEC
  if (use_nvdec) {
    std::string why;
    auto lib = reactor::OpenNvdec(/*device=*/0, &why);
    if (!lib) {
      RTC_LOG(LS_INFO) << "NVDEC is not available to the standalone codecs: "
                       << why;
    } else {
      // One factory, an entry per codec the GPU decodes: hardware decoders,
      // ahead of the software ones added below.
      std::shared_ptr<webrtc::VideoDecoderFactory> decoders =
          reactor::CreateNvdecVideoDecoderFactory(lib);
      for (int codec : {webrtc::kVideoCodecH264, webrtc::kVideoCodecH265,
                        webrtc::kVideoCodecVP8, webrtc::kVideoCodecVP9,
                        webrtc::kVideoCodecAV1}) {
        if (!reactor::NvdecDecodes(*lib, static_cast<webrtc::VideoCodecType>(codec)))
          continue;
        StandaloneBackend nv;
        nv.codec = codec;
        nv.decoder_name = "NVDEC";
        nv.hardware = true;
        nv.decoders = decoders;
        ctx->backends.push_back(std::move(nv));
      }
    }
  }
#else
  (void)use_nvdec;
#endif
#if defined(WEBRTC_MAC)
  {
    StandaloneBackend vt;
    vt.codec = webrtc::kVideoCodecH264;
    vt.encoder_name = vt.decoder_name = "VideoToolbox";
    vt.hardware = true;
    InAutoreleasePool([&] {
      vt.encoders = reactor::CreateAppleHwVideoEncoderFactory();
      vt.decoders = reactor::CreateAppleHwVideoDecoderFactory();
    });
    ctx->backends.push_back(std::move(vt));
  }
#endif
  if (openh264_lib_path) {
#ifdef REACTOR_WEBRTC_OPENH264
    std::shared_ptr<reactor::OpenH264Library> lib(
        reactor::OpenH264Library::Open(openh264_lib_path).release());
    if (!lib || !lib->ok()) {
      write_error(err, err_cap,
                  std::string("could not load OpenH264 from ") + openh264_lib_path);
      return nullptr;
    }
    StandaloneBackend oh;
    oh.codec = webrtc::kVideoCodecH264;
    oh.encoder_name = oh.decoder_name = "OpenH264";
    oh.hardware = false;
    oh.synchronous = true;
    oh.encoders = reactor::CreateOpenH264VideoEncoderFactory(lib);
    oh.decoders = reactor::CreateOpenH264VideoDecoderFactory(lib);
    ctx->backends.push_back(std::move(oh));
#else
    write_error(err, err_cap,
                "openh264_lib_path set but this build lacks OpenH264 support");
    return nullptr;
#endif
  }
  {
    std::shared_ptr<webrtc::VideoEncoderFactory> encoders =
        webrtc::CreateBuiltinVideoEncoderFactory();
    std::shared_ptr<webrtc::VideoDecoderFactory> decoders =
        webrtc::CreateBuiltinVideoDecoderFactory();
    const std::vector<webrtc::SdpVideoFormat> encode_formats =
        encoders->GetSupportedFormats();
    const std::vector<webrtc::SdpVideoFormat> decode_formats =
        decoders->GetSupportedFormats();
    struct Builtin {
      int codec;
      const char* encoder_name;
      const char* decoder_name;
    };
    for (const Builtin& c : {Builtin{webrtc::kVideoCodecVP8, "libvpx", "libvpx"},
                             Builtin{webrtc::kVideoCodecVP9, "libvpx", "libvpx"},
                             Builtin{webrtc::kVideoCodecAV1, "libaom", "dav1d"}}) {
      StandaloneBackend b;
      b.codec = c.codec;
      b.encoder_name = c.encoder_name;
      b.decoder_name = c.decoder_name;
      b.hardware = false;
      // A direction the library was built without is left out, so the
      // capabilities report it as unsupported.
      if (ListsCodec(encode_formats, c.codec)) b.encoders = encoders;
      if (ListsCodec(decode_formats, c.codec)) b.decoders = decoders;
      if (b.encoders || b.decoders) ctx->backends.push_back(std::move(b));
    }
  }
  return new StandaloneContextHandle{std::move(ctx)};
}

void reactor_webrtc_codec_context_destroy(void* ctx) {
  delete reinterpret_cast<StandaloneContextHandle*>(ctx);
}

// Writes up to `cap` entries into `out`; returns how many there are in all.
int reactor_webrtc_codec_context_capabilities(void* ctx,
                                              ReactorCodecSupport* out,
                                              int cap) {
  auto* h = reinterpret_cast<StandaloneContextHandle*>(ctx);
  if (!h) return 0;
  int n = 0;
  auto add = [&](int direction, const StandaloneBackend& b,
                 const std::string& name) {
    if (out && n < cap) {
      ReactorCodecSupport& s = out[n];
      std::memset(&s, 0, sizeof(s));
      s.direction = direction;
      s.codec = b.codec;
      s.hardware = b.hardware ? 1 : 0;
      std::snprintf(s.implementation, sizeof(s.implementation), "%s",
                    name.c_str());
    }
    ++n;
  };
  for (const auto& b : h->ctx->backends) {
    if (b.encoders) add(kCodecEncode, b, b.encoder_name);
  }
  for (const auto& b : h->ctx->backends) {
    if (b.decoders) add(kCodecDecode, b, b.decoder_name);
  }
  return n;
}

void* reactor_webrtc_video_encoder_create(void* ctx,
                                          const ReactorVideoEncoderConfig* cfg,
                                          char* err, int err_cap) {
  auto* h = reinterpret_cast<StandaloneContextHandle*>(ctx);
  if (!h || !cfg || cfg->size < sizeof(ReactorVideoEncoderConfig)) {
    write_error(err, err_cap, "invalid encoder config (null or undersized)");
    return nullptr;
  }
  if (cfg->width <= 0 || cfg->height <= 0 || cfg->width > 65535 ||
      cfg->height > 65535) {
    write_error(err, err_cap, "frame size out of range");
    return nullptr;
  }
  if (!FramerateInRange(cfg->framerate)) {
    write_error(err, err_cap, "framerate out of range");
    return nullptr;
  }
    auto candidates = h->ctx->Candidates(cfg->codec, cfg->backend, kCodecEncode);
  if (candidates.empty()) {
    write_error(err, err_cap, "no encoder backend for this codec and backend");
    return nullptr;
  }
  auto enc = std::make_unique<StandaloneVideoEncoder>();
  std::string why;
  if (!enc->Open(h->ctx, candidates, *cfg, &why)) {
    write_error(err, err_cap, why);
    return nullptr;
  }
  return enc.release();
}

void reactor_webrtc_video_encoder_destroy(void* enc) {
  delete reinterpret_cast<StandaloneVideoEncoder*>(enc);
}

// Copies the backend's name into `name` (NUL-terminated, capped at `cap`) and
// returns 1 when it is hardware-backed, 0 when not.
int reactor_webrtc_video_encoder_info(void* enc, char* name, int cap) {
  auto* e = reinterpret_cast<StandaloneVideoEncoder*>(enc);
  if (!e) return 0;
  write_error(name, cap, e->name());
  return e->hardware() ? 1 : 0;
}

void reactor_webrtc_video_encoder_set_rates(void* enc, uint32_t bitrate_bps,
                                            double framerate) {
  auto* e = reinterpret_cast<StandaloneVideoEncoder*>(enc);
  if (e) e->SetRates(bitrate_bps, framerate);
}

int reactor_webrtc_video_encoder_encode(void* enc, const uint8_t* pixels,
                                        int width, int height, int pixel_format,
                                        int key_frame,
                                        ReactorCodecEncodedFrame* out,
                                        char* err, int err_cap) {
  auto* e = reinterpret_cast<StandaloneVideoEncoder*>(enc);
  if (!e || !pixels || !out || width <= 0 || height <= 0 || width > 65535 ||
      height > 65535) {
    write_error(err, err_cap, "invalid encode arguments");
    return -1;
  }
  std::string why;
  const int rc = e->Encode(pixels, width, height, pixel_format, key_frame != 0,
                           out, &why);
  if (rc < 0) write_error(err, err_cap, why);
  return rc;
}

void* reactor_webrtc_video_decoder_create(void* ctx, int codec, int backend,
                                          char* err, int err_cap) {
  auto* h = reinterpret_cast<StandaloneContextHandle*>(ctx);
  if (!h) {
    write_error(err, err_cap, "null codec context");
    return nullptr;
  }
  auto candidates = h->ctx->Candidates(codec, backend, kCodecDecode);
  if (candidates.empty()) {
    write_error(err, err_cap, "no decoder backend for this codec and backend");
    return nullptr;
  }
  auto dec = std::make_unique<StandaloneVideoDecoder>();
  std::string why;
  if (!dec->Open(h->ctx, candidates, codec, &why)) {
    write_error(err, err_cap, why);
    return nullptr;
  }
  return dec.release();
}

void reactor_webrtc_video_decoder_destroy(void* dec) {
  delete reinterpret_cast<StandaloneVideoDecoder*>(dec);
}

int reactor_webrtc_video_decoder_info(void* dec, char* name, int cap) {
  auto* d = reinterpret_cast<StandaloneVideoDecoder*>(dec);
  if (!d) return 0;
  write_error(name, cap, d->name());
  return d->hardware() ? 1 : 0;
}

// Returns 1 on success, 0 when the backend could not be configured again.
int reactor_webrtc_video_decoder_reset(void* dec) {
  auto* d = reinterpret_cast<StandaloneVideoDecoder*>(dec);
  return d && d->Reset() ? 1 : 0;
}

// Decode one encoded frame and convert its picture once, straight into the
// buffer `alloc(userdata, width, height, bytes)` returns for its size: `bytes`
// of packed `pixel_format` pixels. Returns 1 with the size in
// `width`/`height`, 0 when the input gave no picture (`alloc` is not called),
// -1 on error (reason in `err`), including `alloc` returning null.
int reactor_webrtc_video_decoder_decode_into(
    void* dec, const uint8_t* data, size_t len, int key_frame, int pixel_format,
    uint8_t* (*alloc)(void*, int32_t, int32_t, size_t), void* userdata,
    int32_t* width, int32_t* height, char* err, int err_cap) {
  auto* d = reinterpret_cast<StandaloneVideoDecoder*>(dec);
  if (!d || !data || len == 0 || !alloc || !width || !height) {
    write_error(err, err_cap, "invalid decode arguments");
    return -1;
  }
  std::string why;
  const int rc = d->DecodeInto(data, len, key_frame != 0, pixel_format, alloc,
                               userdata, width, height, &why);
  if (rc < 0) write_error(err, err_cap, why);
  return rc;
}

}  // extern "C"

// ── Android bootstrap ─────────────────────────────────────────────────────────
// Called from JNI_OnLoad (reactor-ffi/src/lib.rs) to hand the JavaVM to
// libwebrtc before any PeerConnectionFactory is created. The Java classes are
// namespaced inc.reactor.org.webrtc.* via android_jni_package_prefix="inc.reactor"
// (webrtc-build/patches/0002-*); JNI_OnLoad in libwebrtc's jni_onload.cc wires
// them up through InitClassLoader.
//
// reactor_webrtc_android_init_context is provided for completeness (platform ADM
// needs the Application Context), but the synthetic ADM used on Android does not
// require it — so it simply re-initialises the JavaVM and returns 1 (success).

#ifdef WEBRTC_ANDROID
#include <jni.h>
#include "sdk/android/native_api/base/init.h"

extern "C" {

void reactor_webrtc_android_init(void* vm) {
  webrtc::InitAndroid(static_cast<JavaVM*>(vm));
}

int reactor_webrtc_android_init_context(void* vm, void* /*context*/) {
  webrtc::InitAndroid(static_cast<JavaVM*>(vm));
  return 1;
}

}  // extern "C"
#endif  // WEBRTC_ANDROID
