"""Regression tests for REA-4875 / REA-4766: a live PeerConnection, Track, or
DataChannel must not crash the interpreter when the factory that (directly or
indirectly) produced it is torn down.

These run each repro as a subprocess and assert on its exit code rather than
testing in-process. The crash only manifests during actual interpreter
finalisation — an in-process test keeps the pytest process itself running
long after the object under test is dropped, so it can never observe a
teardown-time segfault. A subprocess that segfaults is killed by SIGSEGV;
Python reports that as a negative return code (-11), not 0.

Run with:

    pytest crates/reactor-webrtc-py/tests/test_factory_lifetime.py -v
"""

import subprocess
import sys

TIMEOUT = 20.0  # seconds — generous for slow CI machines


def _run(script: str) -> subprocess.CompletedProcess:
    return subprocess.run(
        [sys.executable, "-c", script],
        capture_output=True,
        timeout=TIMEOUT,
    )


def test_peer_connection_survives_process_exit():
    """A live PeerConnectionFactory + PeerConnection at exit must not segfault.

    Neither is explicitly dropped — the process ends with both still
    referenced, the exact shape of REA-4766's and REA-4875's reports.
    """
    result = _run(
        "import asyncio\n"
        "import reactor_webrtc as rw\n"
        "factory = rw.PeerConnectionFactory()\n"
        "pc = factory.create_peer_connection(rw.RtcConfiguration(), rw.PeerConnectionObserver())\n"
        # pc.create_offer() must be called from inside a running loop — its
        # coroutine body only executes once asyncio.run() drives it, unlike a
        # plain call passed directly as asyncio.run()'s argument.
        "async def go():\n"
        "    await pc.create_offer()\n"
        "asyncio.run(go())\n"
    )
    assert result.returncode == 0, result.stderr.decode()


def test_data_channel_survives_factory_and_connection_drop():
    """A detached DataChannel must not segfault even once its connection and
    the factory that ultimately owns its threads are both dropped first.
    """
    result = _run(
        "import reactor_webrtc as rw\n"
        "factory = rw.PeerConnectionFactory()\n"
        "pc = factory.create_peer_connection(rw.RtcConfiguration(), rw.PeerConnectionObserver())\n"
        "dc = pc.create_data_channel('probe')\n"
        "del pc\n"
        "del factory\n"
        "dc.label()\n"
    )
    assert result.returncode == 0, result.stderr.decode()


# Frames keep reaching a receiver FrameTransform while the process exits: the
# encoder still holds the last ones pushed and the peers stay connected.
_EXIT_MID_STREAM = """\
import asyncio
import time

import reactor_webrtc as rw

factory = rw.PeerConnectionFactory()
seen = []

def peer(on_track=None):
    obs = rw.PeerConnectionObserver()
    ice = []
    obs.on_ice_candidate = ice.append
    if on_track:
        obs.on_track = on_track
    return factory.create_peer_connection(rw.RtcConfiguration(), obs), ice

async def main():
    keep = []
    tx, tx_ice = peer()
    rx, rx_ice = peer(on_track=keep.append)
    track = factory.create_video_track("v")
    t = tx.add_transceiver(rw.MediaKind.Video, rw.TransceiverDirection.SendOnly)
    await t.set_track(track)
    offer = await tx.create_offer()
    await tx.set_local_description(offer)
    await rx.set_remote_description(offer)
    answer = await rx.create_answer()
    await rx.set_local_description(answer)
    await tx.set_remote_description(answer)
    transform = rw.FrameTransform(lambda f: (seen.append(1), rw.FrameAction.Forward)[1])
    keep.append(transform)
    for r in await rx.transceivers():
        r.set_receiver_transform(transform)
    deadline = time.monotonic() + 10
    i = 0
    while time.monotonic() < deadline:
        for c in tx_ice:
            await rx.add_ice_candidate(c)
        tx_ice.clear()
        for c in rx_ice:
            await tx.add_ice_candidate(c)
        rx_ice.clear()
        track.push_video_frame(bytes([i % 256]) * (640 * 480 * 4), 640, 480)
        i += 1
        if len(seen) > 10:
            break
        await asyncio.sleep(0.01)
    # Frames still in the encoder and on the wire as the process exits.
    for _ in range(5):
        track.push_video_frame(bytes([i % 256]) * (640 * 480 * 4), 640, 480)
    keep.append((tx, rx, track))
    return keep

kept = asyncio.run(main())
assert len(seen) > 10, len(seen)
"""


def test_callbacks_in_flight_at_exit_do_not_abort():
    """A callback that arrives while Python finalizes must not abort the process.

    Before the atexit hook, the receiver's FrameTransform asked for the GIL
    from a WebRTC thread during finalization; CPython ended that thread with
    pthread_exit, whose unwind crossed the callback's extern "C" trampoline
    and aborted (SIGABRT, "panic in a function that cannot unwind"). On Linux
    one run hit it about two times in three; five runs leave little to luck.
    Elsewhere the thread is not unwound and this passes either way.
    """
    for _ in range(5):
        result = _run(_EXIT_MID_STREAM)
        assert result.returncode == 0, result.stderr.decode()[-2000:]
