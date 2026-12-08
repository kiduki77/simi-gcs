import type { Moment, Vehicle } from './vehicles/vehicle_view'

export function moment(mono_ms: number): Moment {
  return { mono_ms, wall_ms: 1_765_000_000_000 + mono_ms }
}

/** A live, disarmed ArduPilot copter on the ground, every field fresh as of `atMs`. */
export function liveVehicle(sysid: number, atMs: number, overrides: Partial<Vehicle> = {}): Vehicle {
  const at = moment(atMs)
  const route = { link: 1, priority: 10, signed: false, autopilot_component: 1 }
  return {
    sysid,
    updated: at,
    status: 'landed',
    origin: { kind: 'real' },
    identity: { state: 'ok' },
    profile: { state: 'resolved', firmware: 'ardupilot', class: 'multicopter' },
    link: { state: 'alive', route, last_heartbeat: at },
    source: { current: 'mavlink' },
    position: { state: 'fresh', at, value: { lat_deg: 37.5 + sysid / 1_000, lon_deg: 127 } },
    altitude: { state: 'fresh', at, value: { above_home_m: 0.2 } },
    heading: { state: 'fresh', at, value: { deg: 90 } },
    velocity: { state: 'fresh', at, value: { ground_mps: 0, climb_mps: 0 } },
    battery: { state: 'fresh', at, value: { voltage_v: 16.4, remaining_pct: 87, current_a: 0.4 } },
    armed: { state: 'fresh', at, value: { armed: false, basis: 'telemetry' } },
    mode: { state: 'fresh', at, value: { name: 'LOITER', category: 'position_hold', custom_mode: 5 } },
    gps: { state: 'fresh', at, value: { fix: 'fix3d', satellites: 14 } },
    home: null,
    gimbal_pointing: { state: 'unknown' },
    availability: [],
    ...overrides,
  }
}
