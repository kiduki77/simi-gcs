/**
 * 사진 없는 평면 바닥의 격자 한 칸 크기.
 */
import { describe, expect, it } from 'vitest'
import { gridCellFor } from './replay_ground'

describe('gridCellFor', () => {
  it('바닥 폭의 대략 1/12이 되는 1·2·5 칸이다', () => {
    expect(gridCellFor(600)).toBe(50)
    expect(gridCellFor(1300)).toBe(200)
  })

  it('아무리 넓어도 가장 큰 칸을 넘지 않는다', () => {
    expect(gridCellFor(1_000_000)).toBe(2000)
  })
})
