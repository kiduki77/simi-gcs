"""A simulated RTK receiver for PX4 SIH (G4-35).

PX4 v1.18 SIH simulates a 3D-fix GNSS only. A stack that boots PX4 with `SENS_EN_GPSSIM = 0` and
`MAV_USEHILGPS = 1` has no GNSS of its own and takes HIL_GPS from its own sysid instead. This feeds
it: PX4's SIH display instance streams HIL_STATE_QUATERNION, the SIH ground truth, at 25 Hz to
127.0.0.1:19410, and each truth sample at most every `1 / RATE_HZ` comes back as HIL_GPS with fix 6
(RTK fixed) and centimetre accuracy. EKF2 fuses it as GNSS 0, so GPS_RAW_INT and GLOBAL_POSITION_INT
carry it.

The feed goes to that instance directly, not through the stack's router, so no ground station sees
a second source of the vehicle's sysid. The instance does not forward, and HIL_GPS's `time_usec` is
0 so GPS_RAW_INT keeps the FC boot clock.

Run alone inside the stack's network namespace for a manual check:

    python parity/observer/rtk_gps.py --sysid 1
"""

from __future__ import annotations

import argparse
import math
import os
import socket
import threading
import time

os.environ.setdefault("MAVLINK20", "1")

from pymavlink import mavutil  # noqa: E402

mavlink = mavutil.mavlink

# PX4 SITL's SIH display instance sends to this port (ROMFS init.d-posix/px4-rc.mavlink, instance 0).
TRUTH_PORT = 19410
RATE_HZ = 10.0
FIX_RTK_FIXED = 6
# Centimetres, as HIL_GPS carries eph and epv.
EPH_CM = 2
EPV_CM = 3
SATELLITES = 20
UNKNOWN_COG = 65535


class RtkGps:
    """Answers the vehicle's ground truth with RTK fixed HIL_GPS until closed."""

    def __init__(self, sysid: int, host: str = "127.0.0.1", port: int = TRUTH_PORT) -> None:
        self.sysid = sysid
        self.sent = 0
        self.truths = 0
        # The longest wait between two HIL_GPS, seconds: past PX4's GNSS timeout EKF2 drops it.
        self.longest_gap_s = 0.0
        self._sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self._sock.bind((host, port))
        self._sock.settimeout(0.5)
        self._mav = mavlink.MAVLink(None, srcSystem=sysid, srcComponent=mavlink.MAV_COMP_ID_GPS)
        self._mav.robust_parsing = True
        self._stop = threading.Event()
        self._thread = threading.Thread(target=self._run, name="rtk-gps", daemon=True)
        self._thread.start()

    def close(self) -> None:
        self._stop.set()
        self._thread.join(timeout=5)
        self._sock.close()

    def __enter__(self) -> RtkGps:
        return self

    def __exit__(self, *exc: object) -> None:
        self.close()

    def _run(self) -> None:
        last = 0.0
        while not self._stop.is_set():
            try:
                data, sender = self._sock.recvfrom(4096)
            except TimeoutError:
                continue
            except OSError:
                if self._stop.is_set():
                    return
                raise
            for msg in self._mav.parse_buffer(data) or []:
                if msg.get_type() != "HIL_STATE_QUATERNION" or msg.get_srcSystem() != self.sysid:
                    continue
                self.truths += 1
                now = time.monotonic()
                if now - last < 1.0 / RATE_HZ:
                    continue
                if self.sent:
                    self.longest_gap_s = max(self.longest_gap_s, now - last)
                last = now
                self._sock.sendto(hil_gps(self._mav, msg).pack(self._mav), sender)
                self.sent += 1


def hil_gps(mav: mavlink.MAVLink, truth) -> mavlink.MAVLink_hil_gps_message:
    """HIL_GPS of one HIL_STATE_QUATERNION: its position, AMSL height and NED velocity in cm/s."""
    vn, ve, vd = truth.vx, truth.vy, truth.vz
    ground = math.hypot(vn, ve)
    cog = UNKNOWN_COG if ground < 1 else round(math.degrees(math.atan2(ve, vn)) % 360.0 * 100) % 36000
    return mav.hil_gps_encode(
        0, FIX_RTK_FIXED, truth.lat, truth.lon, truth.alt, EPH_CM, EPV_CM, min(round(ground), 65534),
        vn, ve, vd, cog, SATELLITES)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--sysid", type=int, default=1)
    parser.add_argument("--port", type=int, default=TRUTH_PORT)
    args = parser.parse_args()
    with RtkGps(args.sysid, port=args.port) as feed:
        while True:
            time.sleep(5)
            print(f"truth samples {feed.truths}, HIL_GPS sent {feed.sent}", flush=True)


if __name__ == "__main__":
    main()
