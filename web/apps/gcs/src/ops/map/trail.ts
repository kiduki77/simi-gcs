/**
 * Track tails. Each frame adds a vehicle's position when the server observed a new one; a stale or unknown
 * position adds nothing, so a tail never draws a place the vehicle was not reported at.
 */
import type { Vehicle } from '../vehicles/vehicle_view'

/** About 15 minutes at the 2 Hz frame rate. */
export const TRAIL_MAX_POINTS = 1_800

export interface TrailPoint {
  readonly lat: number
  readonly lon: number
  /** Server monotonic ms of the observation. Repeated frames carry the same one. */
  readonly atMs: number
}

export type Trails = ReadonlyMap<number, readonly TrailPoint[]>

export function extendTrails(trails: Trails, vehicles: readonly Vehicle[]): Trails {
  const next = new Map<number, readonly TrailPoint[]>()
  for (const vehicle of vehicles) {
    const tail = trails.get(vehicle.sysid) ?? []
    const position = vehicle.position
    const last = tail.at(-1)
    if (position.state !== 'fresh' || (last !== undefined && last.atMs === position.at.mono_ms)) {
      next.set(vehicle.sysid, tail)
      continue
    }
    const point = { lat: position.value.lat_deg, lon: position.value.lon_deg, atMs: position.at.mono_ms }
    next.set(vehicle.sysid, [...tail.slice(Math.max(0, tail.length - TRAIL_MAX_POINTS + 1)), point])
  }
  return next
}
