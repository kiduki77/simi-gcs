import { describe, expect, it } from 'vitest'
import { LineString, Point, Polygon } from 'ol/geom'
import { geometryAnchor } from './geometry_anchor'

/** ㄷ자 도형. 무게중심이 도형 밖(가운데 홈)에 떨어진다. */
const CONCAVE = new Polygon([
  [
    [0, 0],
    [100, 0],
    [100, 100],
    [70, 100],
    [70, 30],
    [30, 30],
    [30, 100],
    [0, 100],
    [0, 0],
  ],
])

describe('geometryAnchor', () => {
  it('점은 그 자리 그대로다', () => {
    expect(geometryAnchor(new Point([12, 34]))).toEqual([12, 34])
  })

  it('오목한 폴리곤의 대표점은 도형 안에 있다 — 무게중심이면 홈에 떨어진다', () => {
    const anchor = geometryAnchor(CONCAVE)
    expect(anchor).not.toBeNull()
    expect(CONCAVE.intersectsCoordinate(anchor!)).toBe(true)
  })

  it('좌표만 준다 — getInteriorPoint()의 셋째 값(폭)은 따라오지 않는다', () => {
    expect(geometryAnchor(CONCAVE)).toHaveLength(2)
  })

  it('대표할 점이 없는 도형은 null이다', () => {
    expect(geometryAnchor(new LineString([[0, 0], [1, 1]]))).toBeNull()
    expect(geometryAnchor(undefined)).toBeNull()
  })
})
