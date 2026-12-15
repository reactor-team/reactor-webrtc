//! Where the frame-metadata transforms find the state they need, and how they are
//! built.
//!
//! [`PeerConnection::set_remote_description`](crate::PeerConnection::set_remote_description)
//! installs the sender transform once the remote peer has declared that it strips
//! trailers. At that point it has a transceiver, and it needs the metadata queued
//! by whichever [`Track`](crate::Track) or
//! [`EncodedVideoTrack`](crate::EncodedVideoTrack) the caller attached to it —
//! state that lives in the caller's own object.
//!
//! There is no path from a transceiver back to that object. `Transceiver` carries
//! only a raw pointer, its handles are recreated per `transceivers()` call so
//! per-handle state does not persist, and wrapping the sender's native track in a
//! fresh [`Track`](crate::Track) would produce something with its own empty state
//! — the opposite of what is wanted.
//!
//! What the two *do* share is the native track they wrap. So tracks register
//! their metadata source under that native identity
//! (`reactor_webrtc_rtp_transceiver_sender_track_id`), and the install step looks
//! it up. Entries are weak and tracks deregister on drop, so a registered track
//! going away leaves nothing behind and cannot resurrect a stale queue.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use crate::metadata::FrameMetadata;

/// How a track hands the metadata for one outgoing encoded frame to the sender
/// transform.
///
/// The two implementations correlate differently, which is the reason this is a
/// trait rather than one concrete queue:
///
/// * A [`Track`](crate::Track) keys by the capture millisecond as libwebrtc
///   reports it, on the engine clock (`EncodedFrame::raw_capture_time_ms`), not
///   the public `EncodedFrame::capture_time_ms`. Frames are pushed as
///   raw BGRA and the encoder preserves the capture timestamp, so it survives as
///   a join key — and simulcast layers of one frame share it, which is why the
///   lookup does not erase.
/// * An [`EncodedVideoTrack`](crate::EncodedVideoTrack) uses FIFO order. Its
///   frames arrive already encoded and `VideoStreamEncoder::OnFrame` clamps
///   future capture timestamps back to post-time, so two pushes in the same
///   millisecond would collide on a timestamp key.
pub(crate) trait SenderMetaSource: Send + Sync {
    /// The metadata for `frame`, if any was queued for it.
    fn take(&self, frame: &crate::encoded::EncodedFrame) -> Option<FrameMetadata>;
}

type Registry = Mutex<HashMap<usize, Weak<dyn SenderMetaSource>>>;

/// Native-track identity → the metadata source of the Rust track wrapping it.
fn registry() -> &'static Registry {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    REGISTRY.get_or_init(Registry::default)
}

/// The mirror of [`registry`] for the receive direction: native-track identity →
/// the queue the strip transform pushes into and the video sink drains.
///
/// Same reasoning as the send side. The queue has to be the one belonging to the
/// remote [`Track`](crate::Track) that `on_track` handed to the caller, because
/// that is the object whose `on_video_frame` will read from it, and
/// `set_remote_description` has only a transceiver to go on.
type RecvRegistry = Mutex<HashMap<usize, Weak<ReceiverMetaQueue>>>;

/// Which inbound frame a queued entry belongs to: its SSRC and RTP timestamp.
///
/// The timestamp alone is not enough. One receiver can see several SSRCs — a
/// stream restart, or the sender switching streams — and a timestamp from the
/// new one can equal a stale entry's from the old.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FrameKey {
    pub ssrc: u32,
    pub rtp_timestamp: u32,
}

/// Metadata stripped from inbound frames, in arrival order, each tagged with the
/// frame it came from.
///
/// Not every frame the transform sees reaches the sink — a decode error, the
/// keyframe wait after one, or a frame libwebrtc skips as late all leave their
/// entry behind — so the sink takes the entry that matches the frame it
/// decoded, never simply the oldest one. See [`take_receiver_meta`].
pub(crate) type ReceiverMetaQueue = Mutex<std::collections::VecDeque<(FrameKey, FrameMetadata)>>;

/// Take the metadata for the decoded frame `ssrc`/`rtp_timestamp`.
///
/// Assumes the decoder does not reorder: frames come out in the order their
/// encoded frames went in. That holds for every codec WebRTC negotiates today
/// (none uses B-frames). Under it, every entry ahead of the match belongs to a
/// frame that was dropped on the way to the decoder or out of it, or to an SSRC
/// the stream has left, so those go too. A reordering decoder would break this:
/// entries for earlier frames still in flight would be discarded here.
///
/// With no match the queue is left alone: the frame carried no trailer, and the
/// entries waiting belong to frames still in flight. An `ssrc` of 0 — a frame
/// with no packet information — matches on the timestamp alone.
pub(crate) fn take_receiver_meta(
    queue: &ReceiverMetaQueue,
    ssrc: u32,
    rtp_timestamp: u32,
) -> Option<FrameMetadata> {
    let mut q = queue.lock().ok()?;
    let pos = q
        .iter()
        .position(|(k, _)| k.rtp_timestamp == rtp_timestamp && (ssrc == 0 || k.ssrc == ssrc))?;
    q.drain(..pos);
    q.pop_front().map(|(_, m)| m)
}

fn recv_registry() -> &'static RecvRegistry {
    static REGISTRY: OnceLock<RecvRegistry> = OnceLock::new();
    REGISTRY.get_or_init(RecvRegistry::default)
}

// ── Per-track metadata allowlist ─────────────────────────────────────────────
//
// Whether a native track carries frame metadata at all (`VideoTrackOptions::
// frame_metadata`, defaulting from the factory kill switch). Consulted when
// `install_frame_metadata_transforms` decides whether a transceiver gets a
// trailer writer; a track not listed is treated as allowed (the historical
// default).

type AllowedRegistry = Mutex<HashMap<usize, bool>>;

fn allowed_registry() -> &'static AllowedRegistry {
    static REGISTRY: OnceLock<AllowedRegistry> = OnceLock::new();
    REGISTRY.get_or_init(AllowedRegistry::default)
}

/// Record whether the native track `track_id` carries frame metadata.
pub(crate) fn register_allowed(track_id: usize, allowed: bool) {
    if track_id == 0 {
        return;
    }
    if let Ok(mut map) = allowed_registry().lock() {
        map.insert(track_id, allowed);
    }
}

/// Drop the allowlist entry for `track_id`.
pub(crate) fn deregister_allowed(track_id: usize) {
    if track_id == 0 {
        return;
    }
    if let Ok(mut map) = allowed_registry().lock() {
        map.remove(&track_id);
    }
}

/// Whether the track carries frame metadata. Unknown tracks default to true:
/// they predate the per-track flag.
pub(crate) fn allowed(track_id: usize) -> bool {
    if track_id == 0 {
        return true;
    }
    match allowed_registry().lock() {
        Ok(map) => *map.get(&track_id).unwrap_or(&true),
        Err(_) => true,
    }
}

/// Register `queue` as the inbound metadata queue for the native track `track_id`.
pub(crate) fn register_receiver(track_id: usize, queue: &Arc<ReceiverMetaQueue>) {
    if track_id == 0 {
        return;
    }
    if let Ok(mut map) = recv_registry().lock() {
        map.insert(track_id, Arc::downgrade(queue));
    }
}

/// Drop the receive entry for `track_id`, if `queue` is still the registered one.
pub(crate) fn deregister_receiver(track_id: usize, queue: &Arc<ReceiverMetaQueue>) {
    if track_id == 0 {
        return;
    }
    if let Ok(mut map) = recv_registry().lock() {
        let ours = map
            .get(&track_id)
            .is_some_and(|weak| std::ptr::addr_eq(Weak::as_ptr(weak), Arc::as_ptr(queue)));
        if ours {
            map.remove(&track_id);
        }
    }
}

/// The inbound metadata queue registered for `track_id`, if its track is alive.
pub(crate) fn lookup_receiver(track_id: usize) -> Option<Arc<ReceiverMetaQueue>> {
    if track_id == 0 {
        return None;
    }
    let mut map = recv_registry().lock().ok()?;
    match map.get(&track_id).and_then(Weak::upgrade) {
        Some(queue) => Some(queue),
        None => {
            map.remove(&track_id);
            None
        }
    }
}

/// Register `source` as the metadata source for the native track `track_id`.
///
/// Replaces any previous entry: an [`EncodedVideoTrack`](crate::EncodedVideoTrack)
/// wraps a [`Track`](crate::Track) that has already registered its own
/// timestamp-keyed source, and the FIFO one has to win for that native track.
pub(crate) fn register(track_id: usize, source: &Arc<dyn SenderMetaSource>) {
    if track_id == 0 {
        return;
    }
    if let Ok(mut map) = registry().lock() {
        map.insert(track_id, Arc::downgrade(source));
    }
}

/// Drop the entry for `track_id`, if it is still the one `source` registered.
///
/// The guard matters because registration is keyed by native identity and
/// `EncodedVideoTrack` deliberately overwrites its inner `Track`'s entry: when
/// that inner track drops it must not remove the FIFO source that replaced it.
pub(crate) fn deregister(track_id: usize, source: &Arc<dyn SenderMetaSource>) {
    if track_id == 0 {
        return;
    }
    if let Ok(mut map) = registry().lock() {
        let ours = map
            .get(&track_id)
            .is_some_and(|weak| std::ptr::addr_eq(Weak::as_ptr(weak), Arc::as_ptr(source)));
        if ours {
            map.remove(&track_id);
        }
    }
}

/// The metadata source registered for `track_id`, if a live track still holds it.
pub(crate) fn lookup(track_id: usize) -> Option<Arc<dyn SenderMetaSource>> {
    if track_id == 0 {
        return None;
    }
    let mut map = registry().lock().ok()?;
    match map.get(&track_id).and_then(Weak::upgrade) {
        Some(source) => Some(source),
        None => {
            // The track is gone; stop holding the dead weak entry.
            map.remove(&track_id);
            None
        }
    }
}

const RECEIVER_META_CAP: usize = 300;

/// What the frame-metadata step does on one side of a transceiver.
enum MetaStep {
    /// Send: append a trailer for frames the source has metadata for.
    Embed {
        source: Arc<dyn SenderMetaSource>,
        gate: crate::metadata::FrameMetadataGate,
    },
    /// Receive: strip the trailer and queue the metadata, keyed by RTP
    /// timestamp, for the video sink.
    Strip {
        queue: Arc<ReceiverMetaQueue>,
        /// Dedup window over (ssrc, rtp timestamp) — WebRTC can reassemble the
        /// same frame more than once when NACK retransmissions arrive after the
        /// original packets left the jitter buffer. Duplicates still get stripped
        /// but skip the queue push, so a frame has one entry waiting for it.
        seen: Mutex<std::collections::VecDeque<(u32, u32)>>,
    },
}

/// One side of one transceiver's encoded-frame pipeline.
///
/// libwebrtc gives a sender and a receiver a single `SetFrameTransformer` slot
/// each, so the crate owns it and runs both things that want it: the caller's
/// [`FrameTransform`](crate::FrameTransform) callback, and the frame-metadata step.
/// Without this, attaching a transform would silently disable metadata (or the
/// reverse), and — since metadata is installed on negotiation — which one you got
/// would depend on what the remote declared.
///
/// Either part may be absent and either may be set later, in any order: whichever
/// arrives first installs the native transformer, and the other is picked up on the
/// next frame.
#[derive(Default)]
pub(crate) struct ComposedSlot {
    caller: Mutex<Option<Arc<Mutex<crate::encoded::EncodedCb>>>>,
    meta: Mutex<Option<MetaStep>>,
    installed: std::sync::atomic::AtomicBool,
}

impl ComposedSlot {
    /// Run the composed pipeline for one frame.
    ///
    /// The caller's callback runs **first in both directions**, so it always sees
    /// exactly the bytes that traverse the network: on send, before the trailer is
    /// appended; on receive, before it is stripped. A caller that wants the payload
    /// without the framing can apply
    /// [`decode_and_strip_trailer`](crate::metadata::decode_and_strip_trailer)
    /// itself. Dropping the frame skips the metadata step entirely — there will be
    /// no decoded frame for it to belong to.
    fn run(&self, frame: &crate::encoded::EncodedFrame) -> crate::encoded::FrameAction {
        let caller = self.caller.lock().ok().and_then(|g| g.clone());
        if let Some(cb) = caller {
            let action = match cb.lock() {
                Ok(mut cb) => cb(frame),
                Err(_) => crate::encoded::FrameAction::Forward,
            };
            if action == crate::encoded::FrameAction::Drop {
                return crate::encoded::FrameAction::Drop;
            }
        }
        if let Ok(meta) = self.meta.lock() {
            match meta.as_ref() {
                Some(MetaStep::Embed { source, gate }) => {
                    // Ask the source even with the gate shut: a FIFO-backed source
                    // has to be drained to stay in step with its frames.
                    let m = source.take(frame);
                    if gate.is_open() {
                        if let Some(ref m) = m {
                            let trailer = crate::metadata::encode_trailer(m);
                            let mut out = frame.current_data().to_vec();
                            out.extend_from_slice(&trailer);
                            frame.replace_data(&out);
                        }
                    }
                }
                Some(MetaStep::Strip { queue, seen }) => {
                    if let Some((m, stripped)) =
                        crate::metadata::decode_and_strip_trailer(frame.current_data())
                    {
                        frame.replace_data(&stripped);
                        let key = (frame.ssrc, frame.timestamp);
                        let dup = seen.lock().ok().is_some_and(|mut g| {
                            if g.contains(&key) {
                                true
                            } else {
                                if g.len() >= 32 {
                                    g.pop_front();
                                }
                                g.push_back(key);
                                false
                            }
                        });
                        if !dup {
                            if let Ok(mut q) = queue.lock() {
                                if q.len() >= RECEIVER_META_CAP {
                                    q.pop_front();
                                }
                                let key = FrameKey {
                                    ssrc: frame.ssrc,
                                    rtp_timestamp: frame.timestamp,
                                };
                                q.push_back((key, m));
                            }
                        }
                    }
                }
                None => {}
            }
        }
        crate::encoded::FrameAction::Forward
    }

    fn set_caller(&self, cb: Arc<Mutex<crate::encoded::EncodedCb>>) {
        if let Ok(mut slot) = self.caller.lock() {
            *slot = Some(cb);
        }
    }

    fn set_meta(&self, step: MetaStep) {
        if let Ok(mut slot) = self.meta.lock() {
            *slot = Some(step);
        }
    }

    /// True the first time it is called, so the native transformer is attached once.
    fn claim_install(&self) -> bool {
        !self
            .installed
            .swap(true, std::sync::atomic::Ordering::SeqCst)
    }
}

/// Which side of a transceiver a slot belongs to.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum Side {
    Send,
    Receive,
}

// Keyed by (pc_id, transceiver_id, side) so that a recycled native transceiver
// address on a *different* peer connection does not collide with a stale entry
// from a previous connection on the same process, and so that pruning in
// `install_frame_metadata_transforms` can distinguish this PC's slots from
// another PC's.
type SlotRegistry = Mutex<HashMap<(usize, usize, Side), Arc<ComposedSlot>>>;

/// Keyed by the *transceiver's* native identity combined with the owning PC's
/// identity. Both are stable for the transceiver's life and the PC's life
/// respectively. The handle pointer is NOT stable — `transceivers()` allocates
/// a fresh handle each call.
fn slots() -> &'static SlotRegistry {
    static SLOTS: OnceLock<SlotRegistry> = OnceLock::new();
    SLOTS.get_or_init(SlotRegistry::default)
}

fn slot_for(pc_id: usize, transceiver_id: usize, side: Side) -> Option<Arc<ComposedSlot>> {
    if transceiver_id == 0 {
        return None;
    }
    let mut map = slots().lock().ok()?;
    Some(Arc::clone(
        map.entry((pc_id, transceiver_id, side)).or_default(),
    ))
}

/// Drop both slots for a transceiver, so a recycled native pointer starts clean.
pub(crate) fn forget_transceiver(pc_id: usize, transceiver_id: usize) {
    if transceiver_id == 0 {
        return;
    }
    if let Ok(mut map) = slots().lock() {
        map.remove(&(pc_id, transceiver_id, Side::Send));
        map.remove(&(pc_id, transceiver_id, Side::Receive));
    }
}

/// Remove every slot that belongs to `pc_id` but whose transceiver is no longer
/// in `live_tc_ids`. Call this at the top of every `install_frame_metadata_transforms`
/// run to collect slots for transceivers that libwebrtc stopped and freed
/// internally (e.g. via `ClearStoppedTransceivers`) without going through our
/// `Drop` path, and to close the address-reuse window those stale entries create.
pub(crate) fn prune_stale_slots(pc_id: usize, live_tc_ids: &std::collections::HashSet<usize>) {
    if let Ok(mut map) = slots().lock() {
        map.retain(|&(pid, tid, _), _| pid != pc_id || live_tc_ids.contains(&tid));
    }
}

/// Reset the install flag so that the next `attach_*` call for the same side
/// can install a new native transformer. Call this when `attach_native_transform`
/// returns an error after `attach_embed`/`attach_strip`/`attach_caller` returned
/// `Some(native)` — without it, the slot is permanently marked as installed
/// even though no transformer was ever attached.
pub(crate) fn release_install(pc_id: usize, transceiver_id: usize, side: Side) {
    if let Some(slot) = slot_for(pc_id, transceiver_id, side) {
        slot.installed
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Swap in a new metadata source on an already-installed embed slot without
/// touching anything else (gate, caller callback, or the native transformer).
///
/// Called after `Transceiver::set_track` when the gate is already open — the
/// slot is installed but its source still points at the old track. The next
/// frame picks up the new source automatically because `run()` reads `meta`
/// under a lock.
pub(crate) fn update_embed_source(
    pc_id: usize,
    transceiver_id: usize,
    source: Arc<dyn SenderMetaSource>,
) {
    if transceiver_id == 0 {
        return;
    }
    if let Some(slot) = slot_for(pc_id, transceiver_id, Side::Send) {
        if slot.installed.load(std::sync::atomic::Ordering::Acquire) {
            if let Ok(mut meta) = slot.meta.lock() {
                if let Some(MetaStep::Embed {
                    source: ref mut s, ..
                }) = *meta
                {
                    *s = source;
                }
            }
        }
    }
}

/// Build the native transformer that runs `slot`.
fn native_for(slot: Arc<ComposedSlot>) -> crate::encoded::NativeTransform {
    crate::encoded::NativeTransform::new(move |frame| slot.run(frame))
}

/// Register a caller callback on one side, installing the native transformer if it
/// is not there yet. Returns the transformer to attach, or `None` if the slot was
/// already installed (nothing to attach — the existing one picks the callback up).
pub(crate) fn attach_caller(
    pc_id: usize,
    transceiver_id: usize,
    side: Side,
    cb: Arc<Mutex<crate::encoded::EncodedCb>>,
) -> Option<crate::encoded::NativeTransform> {
    let slot = slot_for(pc_id, transceiver_id, side)?;
    slot.set_caller(cb);
    slot.claim_install().then(|| native_for(slot))
}

/// Configure the send-side metadata step, installing the transformer if needed.
pub(crate) fn attach_embed(
    pc_id: usize,
    transceiver_id: usize,
    source: Arc<dyn SenderMetaSource>,
    gate: crate::metadata::FrameMetadataGate,
) -> Option<crate::encoded::NativeTransform> {
    let slot = slot_for(pc_id, transceiver_id, Side::Send)?;
    slot.set_meta(MetaStep::Embed { source, gate });
    slot.claim_install().then(|| native_for(slot))
}

/// Configure the receive-side metadata step, installing the transformer if needed.
pub(crate) fn attach_strip(
    pc_id: usize,
    transceiver_id: usize,
    queue: Arc<ReceiverMetaQueue>,
) -> Option<crate::encoded::NativeTransform> {
    let slot = slot_for(pc_id, transceiver_id, Side::Receive)?;
    slot.set_meta(MetaStep::Strip {
        queue,
        seen: Mutex::default(),
    });
    slot.claim_install().then(|| native_for(slot))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SSRC: u32 = 1111;

    fn queue(entries: &[(u32, u32, u64)]) -> ReceiverMetaQueue {
        Mutex::new(
            entries
                .iter()
                .map(|&(ssrc, rtp_timestamp, frame_id)| {
                    (
                        FrameKey {
                            ssrc,
                            rtp_timestamp,
                        },
                        FrameMetadata {
                            frame_id,
                            ..Default::default()
                        },
                    )
                })
                .collect(),
        )
    }

    fn ids(q: &ReceiverMetaQueue) -> Vec<u64> {
        q.lock().unwrap().iter().map(|(_, m)| m.frame_id).collect()
    }

    fn take(q: &ReceiverMetaQueue, ssrc: u32, ts: u32) -> Option<u64> {
        take_receiver_meta(q, ssrc, ts).map(|m| m.frame_id)
    }

    #[test]
    fn takes_the_entry_with_the_frames_timestamp() {
        let q = queue(&[(SSRC, 100, 1), (SSRC, 200, 2)]);
        assert_eq!(take(&q, SSRC, 100), Some(1));
        assert_eq!(ids(&q), [2]);
    }

    #[test]
    fn discards_entries_of_frames_dropped_before_render() {
        // 200 and 300 were assembled but never decoded.
        let q = queue(&[
            (SSRC, 100, 1),
            (SSRC, 200, 2),
            (SSRC, 300, 3),
            (SSRC, 400, 4),
        ]);
        assert_eq!(take(&q, SSRC, 100), Some(1));
        assert_eq!(take(&q, SSRC, 400), Some(4));
        assert!(ids(&q).is_empty());
    }

    #[test]
    fn a_frame_without_a_trailer_leaves_the_queue_alone() {
        let q = queue(&[(SSRC, 200, 2), (SSRC, 300, 3)]);
        assert!(take(&q, SSRC, 100).is_none());
        assert_eq!(ids(&q), [2, 3]);
    }

    #[test]
    fn matches_across_rtp_timestamp_wraparound() {
        let q = queue(&[(SSRC, u32::MAX - 1, 1), (SSRC, u32::MAX, 2), (SSRC, 5, 3)]);
        assert_eq!(take(&q, SSRC, 5), Some(3));
        assert!(ids(&q).is_empty());
    }

    #[test]
    fn a_stale_entry_from_another_ssrc_is_not_taken() {
        // The stream restarted on a new SSRC; the old one's entry happens to
        // carry the same timestamp as the new stream's first frame.
        const NEW: u32 = 2222;
        let q = queue(&[(SSRC, 100, 1), (NEW, 100, 2)]);
        assert_eq!(take(&q, NEW, 100), Some(2));
        assert!(ids(&q).is_empty());
    }

    #[test]
    fn an_unknown_ssrc_matches_on_the_timestamp() {
        let q = queue(&[(SSRC, 100, 1)]);
        assert_eq!(take(&q, 0, 100), Some(1));
    }
}
