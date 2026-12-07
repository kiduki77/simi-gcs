/**
 * 바닥 사진 이어 붙이기: UV 방향과 tile 번호가 맞는지 확인한다.
 */
import { describe, expect, it } from 'vitest'
import {
  MOSAIC_MAX_PX,
  TILE_PX,
  mercatorTile,
  mosaicUv,
  planMosaic,
  tileUrl,
} from './imagery_mosaic'

const BOUNDS = { south: 35.17, west: 128.93, north: 35.18, east: 128.95 }

describe('mercatorTile', () => {
  it('경도 0·위도 0은 세계 한가운데다', () => {
    const at = mercatorTile(0, 0, 1)
    expect(at.x).toBeCloseTo(1, 12)
    expect(at.y).toBeCloseTo(1, 12)
  })

  it('북쪽일수록 y가 작다 — XYZ는 위에서부터 센다', () => {
    expect(mercatorTile(60, 0, 4).y).toBeLessThan(mercatorTile(10, 0, 4).y)
  })
})

describe('planMosaic', () => {
  it('캔버스 상한을 넘지 않는 가장 큰 배율을 고른다', () => {
    const plan = planMosaic(BOUNDS, 19)!
    expect(plan.widthPx).toBeLessThanOrEqual(MOSAIC_MAX_PX)
    expect(plan.heightPx).toBeLessThanOrEqual(MOSAIC_MAX_PX)
    expect(plan.zoom).toBeLessThan(19)
    const zoom = plan.zoom + 1
    const northWest = mercatorTile(BOUNDS.north, BOUNDS.west, zoom)
    const southEast = mercatorTile(BOUNDS.south, BOUNDS.east, zoom)
    const cols = Math.floor(southEast.x) - Math.floor(northWest.x) + 1
    const rows = Math.floor(southEast.y) - Math.floor(northWest.y) + 1
    expect(
      cols * TILE_PX > MOSAIC_MAX_PX || rows * TILE_PX > MOSAIC_MAX_PX || cols * rows > 256,
    ).toBe(true)
  })

  it('원천의 최대 배율을 넘지 않는다', () => {
    expect(planMosaic(BOUNDS, 12)!.zoom).toBe(12)
  })

  it('뒤집힌 구역은 덮지 않는다', () => {
    expect(planMosaic({ ...BOUNDS, north: BOUNDS.south - 1 }, 19)).toBeNull()
  })
})

describe('mosaicUv', () => {
  it('북서 귀퉁이 tile의 북서 모서리가 (0, 1)이다 — v=1이 위쪽이다', () => {
    const plan = planMosaic(BOUNDS, 16)!
    const scale = 2 ** plan.zoom
    const lon = (plan.xMin / scale) * 360 - 180
    const n = Math.PI - (2 * Math.PI * plan.yMin) / scale
    const lat = (Math.atan(Math.sinh(n)) * 180) / Math.PI
    const [u, v] = mosaicUv(plan, lat, lon)
    expect(u).toBeCloseTo(0, 9)
    expect(v).toBeCloseTo(1, 9)
  })

  it('구역 안의 점은 0..1 안에 떨어지고, 북동쪽 점이 더 오른쪽·위다', () => {
    const plan = planMosaic(BOUNDS, 17)!
    const [u1, v1] = mosaicUv(plan, BOUNDS.south, BOUNDS.west)
    const [u2, v2] = mosaicUv(plan, BOUNDS.north, BOUNDS.east)
    for (const value of [u1, v1, u2, v2]) {
      expect(value).toBeGreaterThanOrEqual(0)
      expect(value).toBeLessThanOrEqual(1)
    }
    expect(v2).toBeGreaterThan(v1)
    expect(u2).toBeGreaterThan(u1)
  })
})

describe('tileUrl', () => {
  it('VWorld의 {z}/{y}/{x} 순서도 자리 이름으로 채운다', () => {
    expect(tileUrl('https://t/{z}/{y}/{x}.jpeg', 17, 111, 222)).toBe('https://t/17/222/111.jpeg')
  })
})
