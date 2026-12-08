/**
 * What the operations screens read off one vehicle of a stream frame. Every freshness answer comes from the
 * snapshot: the server judges fresh, stale and unknown (spec OPS-03), and nothing here reads the client clock.
 */
import type { components } from '@simi/api-gcs'

export type Vehicle = components['schemas']['Vehicle']
export type Moment = components['schemas']['Moment']
export type VehicleStatus = components['schemas']['VehicleStatus']
export type FixType = components['schemas']['FixType']

/** The shape every observed field of `Vehicle` shares. */
export type Observed<T> = { readonly state: 'unknown' } | { readonly state: 'fresh' | 'stale'; readonly at: Moment; readonly value: T }

/** Whether the vehicle still talks to the GCS. `lost` keeps the last observations; `heardAgoS` is null when none came. */
export type Connection =
  | { readonly kind: 'live' }
  | { readonly kind: 'lost'; readonly heardAgoS: number | null }
  | { readonly kind: 'never_seen' }

export function connectionOf(vehicle: Vehicle, serverTime: Moment): Connection {
  if (vehicle.link.state === 'never_seen') return { kind: 'never_seen' }
  if (vehicle.link.state === 'lost' || vehicle.status === 'offline') {
    const heard = lastHeard(vehicle)
    return { kind: 'lost', heardAgoS: heard === null ? null : secondsBetween(heard, serverTime) }
  }
  return { kind: 'live' }
}

/** The newest observation of any field, or the moment the link was lost when no field was ever observed. */
function lastHeard(vehicle: Vehicle): Moment | null {
  const fields: Observed<unknown>[] = [
    vehicle.position,
    vehicle.altitude,
    vehicle.heading,
    vehicle.velocity,
    vehicle.battery,
    vehicle.armed,
    vehicle.mode,
    vehicle.gps,
  ]
  let newest: Moment | null = null
  for (const field of fields) {
    if (field.state !== 'unknown' && (newest === null || field.at.mono_ms > newest.mono_ms)) newest = field.at
  }
  if (newest === null && vehicle.link.state === 'lost') return vehicle.link.since
  return newest
}

export function secondsBetween(earlier: Moment, later: Moment): number {
  return Math.max(0, Math.floor((later.mono_ms - earlier.mono_ms) / 1_000))
}

/**
 * Whether the ground tab folds. Unknown armed state counts as armed, as every ground write treats it (spec appendix B).
 */
export type GroundLock = 'open' | 'armed' | 'armed_unknown'

export function groundLockOf(vehicle: Vehicle): GroundLock {
  if (vehicle.armed.state !== 'fresh') return 'armed_unknown'
  return vehicle.armed.value.armed ? 'armed' : 'open'
}

/** Short GPS fix text, e.g. `3D`, `RTK`. `other` shows its raw MAVLink number. */
export function fixText(fix: FixType): string {
  if (typeof fix === 'object') return `#${fix.other}`
  return FIX_TEXT[fix]
}

const FIX_TEXT: Record<Exclude<FixType, object>, string> = {
  no_gps: 'No GPS',
  no_fix: 'No fix',
  fix2d: '2D',
  fix3d: '3D',
  dgps: 'DGPS',
  rtk_float: 'RTK float',
  rtk_fixed: 'RTK',
  static: 'Static',
  ppp: 'PPP',
}

/** Vehicles in the order the list shows them: real before sim, then by sysid. */
export function listOrder(vehicles: readonly Vehicle[]): { real: Vehicle[]; sim: Vehicle[] } {
  const sorted = [...vehicles].sort((a, b) => a.sysid - b.sysid)
  return {
    real: sorted.filter((vehicle) => vehicle.origin.kind === 'real'),
    sim: sorted.filter((vehicle) => vehicle.origin.kind === 'sim'),
  }
}
