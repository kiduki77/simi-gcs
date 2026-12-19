"""A virtual RC transmitter for PX4 SITL stacks (G4-22 K12).

PX4 with `COM_RC_IN_MODE = 2` takes MANUAL_CONTROL as its RC input when no receiver is there. The
harness streams it for the whole session, so the vehicle has RC from before it arms and an RC
loss is something a scenario does on purpose (`pause()`), never the default state.

The stream is neutral and constant: `x = y = r = 0`, `z = 500` (PX4 maps `z / 500 - 1`, so 500 is
mid throttle and 0 would be lowest), `buttons = 0`, addressed to each vehicle's sysid. A constant
stream never counts as stick movement, so it never takes the vehicle out of an auto mode.

The connection is sysid 252 (the observer is 250, the pad order uploader 251, the signing tests
254, the GCS tools 255). It never sends HEARTBEAT: PX4 counts any GCS-type heartbeat as its
ground station, and one from here would hide Simi's own link loss. It reads and discards every
frame mavp2p fans out to it, so its socket never fills, and reconnects if the connection drops.
"""

from __future__ import annotations

import os
import threading
import time
from collections.abc import Iterable

os.environ.setdefault("MAVLINK20", "1")

from pymavlink import mavutil  # noqa: E402

mavlink = mavutil.mavlink

VIRTUAL_RC_SYSID = 252
RATE_HZ = 10.0
NEUTRAL_THROTTLE = 500
RECONNECT_S = 1.0


class VirtualRc:
    def __init__(self, url: str, sysids: Iterable[int]) -> None:
        self.url = url
        self.sysids = tuple(sysids)
        self.sent = 0
        self._streaming = threading.Event()
        self._streaming.set()
        self._closed = threading.Event()
        self._lock = threading.Lock()
        self._conn = self._connect()
        self._sender = threading.Thread(target=self._send_loop, name="virtual rc", daemon=True)
        self._drain = threading.Thread(target=self._drain_loop, name="virtual rc drain", daemon=True)
        self._sender.start()
        self._drain.start()

    def pause(self) -> None:
        """Stops the stream: to the vehicle, the transmitter is gone."""
        self._streaming.clear()

    def resume(self) -> None:
        self._streaming.set()

    @property
    def streaming(self) -> bool:
        return self._streaming.is_set() and not self._closed.is_set()

    def close(self) -> None:
        self._closed.set()
        self._sender.join(timeout=2)
        self._drain.join(timeout=2)
        with self._lock:
            if self._conn is not None:
                self._conn.close()
                self._conn = None

    def _connect(self):
        return mavutil.mavlink_connection(self.url, source_system=VIRTUAL_RC_SYSID,
                                          source_component=mavlink.MAV_COMP_ID_USER1)

    def _reconnect(self) -> None:
        with self._lock:
            if self._conn is not None:
                try:
                    self._conn.close()
                except OSError:
                    pass
            self._conn = None
        while not self._closed.is_set():
            try:
                conn = self._connect()
            except OSError:
                time.sleep(RECONNECT_S)
                continue
            with self._lock:
                self._conn = conn
            return

    def _send_loop(self) -> None:
        period = 1.0 / RATE_HZ
        next_at = time.monotonic()
        while not self._closed.is_set():
            if self._streaming.is_set():
                try:
                    with self._lock:
                        conn = self._conn
                        if conn is not None:
                            for sysid in self.sysids:
                                conn.mav.manual_control_send(sysid, 0, 0, NEUTRAL_THROTTLE, 0, 0)
                                self.sent += 1
                except OSError:
                    self._reconnect()
                    next_at = time.monotonic()
            next_at += period
            delay = next_at - time.monotonic()
            if delay > 0:
                time.sleep(delay)
            else:
                next_at = time.monotonic()

    def _drain_loop(self) -> None:
        while not self._closed.is_set():
            with self._lock:
                conn = self._conn
            if conn is None:
                time.sleep(0.1)
                continue
            try:
                conn.recv_match(blocking=True, timeout=0.5)
            except OSError:
                self._reconnect()
