"""The ACK proxy between real 127.0.0.1 sockets: a fake mavp2p server on one side, a fake GCS on the other.

Every stream toward the GCS ends in a frame the GCS must receive, so a COMMAND_ACK that leaked
through would show up as a byte mismatch rather than as silence.
"""

from __future__ import annotations

import os
import random
import socket
import sys
from collections import Counter
from collections.abc import Iterator
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scenarios"))
os.environ.setdefault("MAVLINK20", "1")

from _ack_drop import AckDrop  # noqa: E402
from pymavlink.dialects.v10 import common as v1  # noqa: E402
from pymavlink.dialects.v20 import common as v2  # noqa: E402

TIMEOUT_S = 5.0
ARM, TAKEOFF, SET_MODE = 400, 22, 176
ACCEPTED, DENIED, FAILED = 0, 2, 4


def _v2(msg, signed: bool = False, seq: int = 0) -> bytes:
    mav = v2.MAVLink(None, srcSystem=1, srcComponent=1)
    mav.seq = seq
    if signed:
        mav.signing.secret_key = bytes(range(32))
        mav.signing.link_id = 1
        mav.signing.timestamp = 1_000
        mav.signing.sign_outgoing = True
    return bytes(msg.pack(mav))


def _v1(msg, seq: int = 0) -> bytes:
    mav = v1.MAVLink(None, srcSystem=1, srcComponent=1)
    mav.seq = seq
    return bytes(msg.pack(mav))


def _heartbeat(seq: int = 0) -> bytes:
    return _v2(v2.MAVLink_heartbeat_message(2, 3, 81, 4, 3, 3), seq=seq)


def _ack(command: int, result: int = ACCEPTED, **kw) -> bytes:
    return _v2(v2.MAVLink_command_ack_message(command, result, **kw))


ACKS = {
    "v1": _v1(v1.MAVLink_command_ack_message(ARM, ACCEPTED)),
    "v2": _ack(TAKEOFF),
    "v2 full": _ack(SET_MODE, FAILED, progress=0, result_param2=7, target_system=255, target_component=190),
    "signed": _v2(v2.MAVLink_command_ack_message(ARM, DENIED), signed=True),
}
ACK_KEYS = {"v1": (ARM, ACCEPTED), "v2": (TAKEOFF, ACCEPTED), "v2 full": (SET_MODE, FAILED), "signed": (ARM, DENIED)}
OTHERS = [
    _v1(v1.MAVLink_heartbeat_message(2, 3, 81, 4, 3, 3)),
    _heartbeat(1),
    _v2(v2.MAVLink_global_position_int_message(1000, 346111953, 1272059363, 10_000, 0, 1, 2, 3, 4)),
    _v2(v2.MAVLink_param_value_message(b"DISARM_DELAY", 10.0, 9, 900, 3)),
    _v2(v2.MAVLink_button_change_message(1000, 2000, 3)),
    _v2(v2.MAVLink_heartbeat_message(2, 3, 81, 4, 3, 3), signed=True),
]


class Ends:
    def __init__(self) -> None:
        self.server = socket.create_server(("127.0.0.1", 0))
        self.server.settimeout(TIMEOUT_S)
        self.proxy = AckDrop(self.server.getsockname()[:2])
        self.gcs = socket.create_connection(self.proxy.address, timeout=TIMEOUT_S)
        self.vehicle, _ = self.server.accept()
        self.vehicle.settimeout(TIMEOUT_S)

    def close(self) -> None:
        for sock in (self.gcs, self.vehicle, self.server):
            sock.close()
        self.proxy.close()


@pytest.fixture
def ends() -> Iterator[Ends]:
    pair = Ends()
    yield pair
    pair.close()


def _receive(sock: socket.socket, size: int) -> bytes:
    data = bytearray()
    while len(data) < size:
        chunk = sock.recv(size - len(data))
        assert chunk, f"connection closed after {len(data)} of {size} bytes"
        data += chunk
    return bytes(data)


def _magic_only_at_start(frame: bytes) -> bytes:
    assert not {0xFD, 0xFE} & set(frame[1:]), f"a sync frame must hold no other MAVLink magic: {frame.hex()}"
    return frame


def test_ack_drop_framing_v1_v2_and_signed(ends):
    ends.proxy.drop(True)
    stream = b"".join(part for pair in zip(OTHERS, [*ACKS.values(), b"", b""], strict=True) for part in pair)
    expected = b"".join(OTHERS) + _heartbeat(9)
    ends.vehicle.sendall(stream + _heartbeat(9))
    assert _receive(ends.gcs, len(expected)) == expected
    assert ends.proxy.dropped() == Counter(ACK_KEYS.values())
    assert ends.proxy.forwarded() == Counter()


def test_ack_drop_framing_frames_split_across_reads(ends):
    ends.proxy.drop(True)
    before, after = _magic_only_at_start(_heartbeat(3)), _magic_only_at_start(_heartbeat(4))
    expected = Counter()
    for kind, frame in [*ACKS.items(), ("heartbeat", _heartbeat(1))]:
        kept = frame if kind == "heartbeat" else b""
        for cut in sorted({1, 2, 5, 6, 9, 10, len(frame) - 2, len(frame) - 1}):
            ends.vehicle.sendall(before + frame[:cut])
            assert _receive(ends.gcs, len(before)) == before, (kind, cut)
            ends.vehicle.sendall(frame[cut:] + after)
            assert _receive(ends.gcs, len(kept + after)) == kept + after, (kind, cut)
            if not kept:
                expected[ACK_KEYS[kind]] += 1
    assert ends.proxy.dropped() == expected


def test_ack_drop_framing_garbage_bytes(ends):
    ends.proxy.drop(True)
    noise = random.Random(111).randbytes(512)
    corrupt = bytearray(_ack(ARM))
    corrupt[10] ^= 0xFF
    parts = [
        (noise, True),
        (_heartbeat(1), True),
        (b"\xfd\x03\x00junk", True),
        (ACKS["v2"], False),
        (b"\xfe\x03", True),
        (ACKS["v1"], False),
        (bytes(corrupt), True),
        (b"\xfd", True),
        (ACKS["signed"], False),
        (b"\x00\xfe", True),
        (_heartbeat(2), True),
    ]
    expected = b"".join(part for part, kept in parts if kept)
    ends.vehicle.sendall(b"".join(part for part, _ in parts))
    assert _receive(ends.gcs, len(expected)) == expected
    assert ends.proxy.dropped() == Counter([ACK_KEYS["v2"], ACK_KEYS["v1"], ACK_KEYS["signed"]])
    assert ends.proxy.forwarded() == Counter()


def test_ack_drop_control(ends):
    proxy = ends.proxy
    assert proxy.address[0] == "127.0.0.1"
    assert proxy.endpoint == {"transport": "tcp_client", "host": "127.0.0.1", "port": proxy.address[1]}
    to_vehicle = (_v2(v2.MAVLink_command_long_message(1, 1, ARM, 0, 1, 0, 0, 0, 0, 0, 0))
                  + ACKS["v2"] + b"\xfd\x01garbage" + ACKS["signed"])

    passing = _heartbeat(1) + ACKS["v2"] + ACKS["v1"] + _heartbeat(2)
    ends.vehicle.sendall(passing)
    assert _receive(ends.gcs, len(passing)) == passing, "pass-through at start"
    assert proxy.forwarded() == Counter([ACK_KEYS["v2"], ACK_KEYS["v1"]])
    assert proxy.dropped() == Counter()
    ends.gcs.sendall(to_vehicle)
    assert _receive(ends.vehicle, len(to_vehicle)) == to_vehicle

    proxy.drop(True)
    ends.vehicle.sendall(ACKS["v2"] + ACKS["v2"] + ACKS["v1"] + _heartbeat(3))
    assert _receive(ends.gcs, len(_heartbeat(3))) == _heartbeat(3), "ACKs toward the GCS dropped"
    assert proxy.dropped() == Counter({ACK_KEYS["v2"]: 2, ACK_KEYS["v1"]: 1})
    ends.gcs.sendall(to_vehicle)
    assert _receive(ends.vehicle, len(to_vehicle)) == to_vehicle, "the GCS-to-vehicle direction is never touched"

    proxy.drop(False)
    passing = ACKS["signed"] + _heartbeat(4)
    ends.vehicle.sendall(passing)
    assert _receive(ends.gcs, len(passing)) == passing, "ACKs pass again"
    assert proxy.forwarded() == Counter([ACK_KEYS["v2"], ACK_KEYS["v1"], ACK_KEYS["signed"]])
    assert proxy.dropped() == Counter({ACK_KEYS["v2"]: 2, ACK_KEYS["v1"]: 1})
    ends.gcs.sendall(to_vehicle)
    assert _receive(ends.vehicle, len(to_vehicle)) == to_vehicle
