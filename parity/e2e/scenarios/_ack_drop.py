"""A 127.0.0.1 TCP proxy between the GCS and a stack's mavp2p server that can lose every COMMAND_ACK.

The GCS's link connects to the proxy as a `tcp_client`; for each connection the proxy opens one to
the stack's server. Bytes toward the vehicle pass untouched. Bytes toward the GCS pass untouched too,
except that while `drop(True)` is in force each complete COMMAND_ACK frame (MAVLink v1, v2 or signed
v2, its CRC checked) is left out. Every ACK seen is counted by (command, result), as dropped or as
forwarded. The proxy starts in pass-through.
"""

from __future__ import annotations

import re
import socket
import threading
from collections import Counter
from collections.abc import Callable

HOST = "127.0.0.1"
COMMAND_ACK = 77
_CRC_EXTRA = 143
_V1, _V2 = 0xFE, 0xFD
_MAGIC = re.compile(rb"[\xfd\xfe]")
_SIGNATURE = 13
# Header byte offset -> values a COMMAND_ACK may have there. A v2 payload loses its trailing zero
# bytes but never its first; a v1 ACK has no extension fields.
_V1_ACK = {1: range(3, 11), 5: (COMMAND_ACK,)}
_V2_ACK = {1: range(1, 11), 2: (0, 1), 7: (COMMAND_ACK,), 8: (0,), 9: (0,)}


def _x25(data: bytes, extra: int) -> int:
    crc = 0xFFFF
    for byte in (*data, extra):
        tmp = (byte ^ crc) & 0xFF
        tmp = (tmp ^ (tmp << 4)) & 0xFF
        crc = ((crc >> 8) ^ (tmp << 8) ^ (tmp << 3) ^ (tmp >> 4)) & 0xFFFF
    return crc


def _ack_at(buf: bytearray, i: int) -> tuple[int, int, int] | int | None:
    """(frame length, command, result) of the COMMAND_ACK frame starting at `buf[i]`; 0 when more
    bytes must arrive to tell; None when none starts there."""
    v1 = buf[i] == _V1
    header, rules = (6, _V1_ACK) if v1 else (10, _V2_ACK)
    head = buf[i:i + header]
    if any(at < len(head) and head[at] not in allowed for at, allowed in rules.items()):
        return None
    if len(head) < header:
        return 0
    size = head[1]
    end = i + header + size
    length = header + size + 2 + (_SIGNATURE if not v1 and head[2] & 1 else 0)
    if len(buf) - i < length:
        return 0
    if _x25(bytes(buf[i + 1:end]), _CRC_EXTRA) != buf[end] | buf[end + 1] << 8:
        return None
    payload = bytes(buf[i + header:end]) + bytes(3)
    return length, payload[0] | payload[1] << 8, payload[2]


class AckFilter:
    """The vehicle-to-GCS byte stream with COMMAND_ACK frames taken out where `drop(command, result)`
    says so. Bytes that may still turn out to be an ACK wait for the next `feed`."""

    def __init__(self, drop: Callable[[int, int], bool]) -> None:
        self._drop = drop
        self._buf = bytearray()

    def feed(self, data: bytes) -> bytes:
        buf = self._buf
        buf += data
        out = bytearray()
        i = 0
        while (found := _MAGIC.search(buf, i)) is not None:
            j = found.start()
            out += buf[i:j]
            ack = _ack_at(buf, j)
            if ack == 0:
                i = j
                break
            if ack is None:
                out.append(buf[j])
                i = j + 1
                continue
            length, command, result = ack
            if not self._drop(command, result):
                out += buf[j:j + length]
            i = j + length
        else:
            out += buf[i:]
            i = len(buf)
        del buf[:i]
        return bytes(out)


class AckDrop:
    """Listens on 127.0.0.1 only. `endpoint` is the link body the GCS gets instead of the server's."""

    def __init__(self, upstream: tuple[str, int]) -> None:
        self._upstream = upstream
        self._lock = threading.Lock()
        self._dropping = False
        self._dropped: Counter[tuple[int, int]] = Counter()
        self._forwarded: Counter[tuple[int, int]] = Counter()
        self._closed = threading.Event()
        self._sockets: list[socket.socket] = []
        self._listener = socket.create_server((HOST, 0))
        self._listener.settimeout(0.2)
        self.address: tuple[str, int] = self._listener.getsockname()[:2]
        self._threads = [threading.Thread(target=self._accept, name="ack-drop accept", daemon=True)]
        self._threads[0].start()

    @property
    def endpoint(self) -> dict:
        return {"transport": "tcp_client", "host": HOST, "port": self.address[1]}

    def drop(self, on: bool) -> None:
        with self._lock:
            self._dropping = on

    def dropped(self) -> Counter[tuple[int, int]]:
        with self._lock:
            return Counter(self._dropped)

    def forwarded(self) -> Counter[tuple[int, int]]:
        with self._lock:
            return Counter(self._forwarded)

    def close(self) -> None:
        self._closed.set()
        _shut(self._listener)
        self._threads[0].join(timeout=2.0)
        with self._lock:
            sockets, pumps = list(self._sockets), self._threads[1:]
        for sock in sockets:
            _shut(sock)
        for pump in pumps:
            pump.join(timeout=2.0)

    def __enter__(self) -> AckDrop:
        return self

    def __exit__(self, *exc: object) -> None:
        self.close()

    def _decide(self, command: int, result: int) -> bool:
        with self._lock:
            (self._dropped if self._dropping else self._forwarded)[(command, result)] += 1
            return self._dropping

    def _accept(self) -> None:
        while not self._closed.is_set():
            try:
                gcs, _ = self._listener.accept()
            except TimeoutError:
                continue
            except OSError:
                return
            try:
                vehicle = socket.create_connection(self._upstream, timeout=5.0)
            except OSError:
                _shut(gcs)
                continue
            for sock in (gcs, vehicle):
                sock.settimeout(None)
                sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            pair = (gcs, vehicle)
            filtered = AckFilter(self._decide).feed
            pumps = [threading.Thread(target=_pump, args=(gcs, vehicle, bytes, pair), daemon=True),
                     threading.Thread(target=_pump, args=(vehicle, gcs, filtered, pair), daemon=True)]
            with self._lock:
                self._sockets += pair
                self._threads += pumps
            for pump in pumps:
                pump.start()


def _pump(source: socket.socket, sink: socket.socket, through: Callable[[bytes], bytes],
          pair: tuple[socket.socket, socket.socket]) -> None:
    try:
        while data := source.recv(65536):
            out = through(data)
            if out:
                sink.sendall(out)
    except OSError:
        pass
    finally:
        for sock in pair:
            _shut(sock)


def _shut(sock: socket.socket) -> None:
    try:
        sock.shutdown(socket.SHUT_RDWR)
    except OSError:
        pass
    sock.close()
