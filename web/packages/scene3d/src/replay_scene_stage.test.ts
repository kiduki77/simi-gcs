/**
 * 3D 무대의 맞춤 계산: 패널이 가린 영역을 빼고 맞춘다(캔버스 중앙 기준이면 비행이 오른쪽 패널 밑으로 들어감).
 */
import { describe, expect, it } from 'vitest'
import { NO_INSETS, fitDistance, principalShift } from './replay_scene_stage'

const PANELS = { top: 88, right: 428, bottom: 0, left: 348 }

describe('principalShift', () => {
  it('왼쪽보다 오른쪽 패널이 넓으면 가운데가 왼쪽으로 간다', () => {
    const shift = principalShift(1600, 900, PANELS)
    expect(shift.x).toBe(-40)
    expect(shift.y).toBe(44)
  })

  it('빈 자리가 거의 없으면 옮기지 않는다', () => {
    expect(principalShift(900, 900, { ...PANELS, top: 0 })).toEqual({ x: 0, y: 0 })
  })
})

describe('fitDistance', () => {
  it('패널이 가리면 더 물러선다', () => {
    const open = fitDistance(100, 45, 1600, 900, NO_INSETS)
    const covered = fitDistance(100, 45, 1600, 900, PANELS)
    expect(covered).toBeGreaterThan(open)
  })

  it('좁은 쪽이 거리를 정한다', () => {
    const wide = fitDistance(100, 45, 1600, 400, NO_INSETS)
    const tall = fitDistance(100, 45, 400, 1600, NO_INSETS)
    expect(tall).toBeGreaterThan(wide)
  })
})
