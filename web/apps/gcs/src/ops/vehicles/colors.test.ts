import { describe, expect, it } from 'vitest'
import { assignColors, VEHICLE_COLORS } from './colors'

describe('assignColors', () => {
  it('gives a newcomer a color no present vehicle holds, even after another vehicle left', () => {
    const three = assignColors(new Map(), [1, 2, 3])
    const afterLeave = assignColors(three, [1, 3])
    const afterJoin = assignColors(afterLeave, [1, 3, 9])
    expect(afterJoin.get(1)).toBe(three.get(1))
    expect(afterJoin.get(3)).toBe(three.get(3))
    expect(new Set(afterJoin.values()).size).toBe(3)
  })

  it('still colors every vehicle when there are more vehicles than colors', () => {
    const many = Array.from({ length: VEHICLE_COLORS.length + 2 }, (_, index) => index + 1)
    const colors = assignColors(new Map(), many)
    expect(many.every((sysid) => colors.has(sysid))).toBe(true)
  })
})
