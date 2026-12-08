import { describe, expect, it } from 'vitest'
import { liveVehicle, moment } from '../test_vehicle'
import { extendTrails, TRAIL_MAX_POINTS } from './trail'

describe('extendTrails', () => {
  it('adds a point per new fresh observation and ignores repeats and stale positions', () => {
    let trails = extendTrails(new Map(), [liveVehicle(1, 1_000)])
    trails = extendTrails(trails, [liveVehicle(1, 1_000)])
    const stale = liveVehicle(1, 1_500, {
      position: { state: 'stale', at: moment(2_000), value: { lat_deg: 1, lon_deg: 1 } },
    })
    trails = extendTrails(trails, [stale])
    trails = extendTrails(trails, [liveVehicle(1, 2_500)])
    expect(trails.get(1)?.map((point) => point.atMs)).toEqual([1_000, 2_500])
  })

  it('keeps only the newest points', () => {
    let trails = extendTrails(new Map(), [])
    for (let index = 0; index < TRAIL_MAX_POINTS + 5; index += 1) {
      trails = extendTrails(trails, [liveVehicle(1, index)])
    }
    expect(trails.get(1)).toHaveLength(TRAIL_MAX_POINTS)
    expect(trails.get(1)?.at(-1)?.atMs).toBe(TRAIL_MAX_POINTS + 4)
  })
})
