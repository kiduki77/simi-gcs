/**
 * 3D 바닥 구역: 서버 격자와 같은 여백 규칙을 쓰는지 확인한다(다르면 지형 토글 때 바닥이 뛴다).
 */
import { describe, expect, it } from 'vitest'
import { GROUND_MIN_MARGIN_M, groundBoundsAround } from './scene_ground_extent'

describe('groundBoundsAround', () => {
  it('점이 없으면 구역도 없다', () => {
    expect(groundBoundsAround([])).toBeNull()
    expect(groundBoundsAround([{ lat: Number.NaN, lon: 127 }])).toBeNull()
  })

  it('작은 비행도 사방 300 m는 넓힌다 — 어디서 난 비행인지 보여야 한다', () => {
    const bounds = groundBoundsAround([{ lat: 37.5, lon: 127 }])
    expect(bounds).not.toBeNull()
    const northM = (bounds!.north - 37.5) * 111_320
    const eastM = (bounds!.east - 127) * 111_320 * Math.cos((37.5 * Math.PI) / 180)
    expect(northM).toBeCloseTo(GROUND_MIN_MARGIN_M, 0)
    expect(eastM).toBeCloseTo(GROUND_MIN_MARGIN_M, 0)
  })

  it('큰 비행은 대각의 60%만큼 넓힌다', () => {
    const bounds = groundBoundsAround([
      { lat: 37.0, lon: 127.0 },
      { lat: 37.1, lon: 127.1 },
    ])
    const margin = 0.6 * Math.hypot(0.1, 0.1)
    expect(bounds!.south).toBeCloseTo(37.0 - margin, 9)
    expect(bounds!.east).toBeCloseTo(127.1 + margin, 9)
  })
})
