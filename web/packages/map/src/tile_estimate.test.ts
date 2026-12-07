import { describe, expect, it } from 'vitest'
import type { BoundsWSEN } from './basemap'
import { countTiles, EXTRA_DETAIL_ZOOM, estimateDownload } from './tile_estimate'

const POINT: BoundsWSEN = [127.0, 37.5, 127.0, 37.5]
const SEOUL_BLOCK: BoundsWSEN = [126.97, 37.55, 126.99, 37.57]

describe('countTiles', () => {
  it('한 점은 배율마다 tile 한 장이다', () => {
    expect(countTiles(POINT, 5)).toBe(6)
  })

  it('세계 전체는 배율마다 4^z장이다 — 경도 180°와 위도 한계를 넘는 tile을 세지 않는다', () => {
    expect(countTiles([-180, -90, 180, 90], 2)).toBe(1 + 4 + 16)
  })

  it('옛 서버 tile_range(basemap_tile_store.py)로 센 값과 같다', () => {
    // python: sum over z=0..18 of tile_range((126.97, 37.55, 126.99, 37.57), z) == 444
    expect(countTiles(SEOUL_BLOCK, 18)).toBe(444)
  })
})

describe('estimateDownload', () => {
  it('보이는 배율보다 두 단계 더 자세히 받는다', () => {
    const estimate = estimateDownload(POINT, 10)
    expect(estimate.maxZoom).toBe(10 + EXTRA_DETAIL_ZOOM)
    expect(estimate.tiles).toBe(13)
  })

  it('배율 상한 19를 넘지 않는다', () => {
    expect(estimateDownload(POINT, 18).maxZoom).toBe(19)
  })

  it('용량은 tile 수에 비례하는 어림값이다', () => {
    const one = estimateDownload(POINT, 0)
    expect(one.tiles).toBe(3)
    expect(one.megabytes).toBeCloseTo((3 * 25_000) / 1024 / 1024, 9)
  })
})
