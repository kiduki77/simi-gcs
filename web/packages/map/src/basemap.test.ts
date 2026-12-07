import { describe, expect, it } from 'vitest'
import { isOutsideCoverage, type LocalBasemap } from './basemap'

describe('받아 둔 영역 밖 판정', () => {
  const local: LocalBasemap = {
    kind: 'ready',
    tiles: { url: '/t/{z}/{x}/{y}', minZoom: 0, maxZoom: 17 },
    regions: [
      [126.97, 37.55, 126.99, 37.57],
      [129.0, 35.1, 129.1, 35.2],
    ],
  }

  it('겹치기만 하면 안쪽이다 — 절반만 받은 화면을 밖이라 하면 배지가 늘 켜진다', () => {
    expect(isOutsideCoverage(local, [126.98, 37.56, 127.05, 37.62])).toBe(false)
  })

  it('받은 영역 **사이**는 밖이다 — 서울과 부산을 받았다고 대전이 덮이지 않는다', () => {
    expect(isOutsideCoverage(local, [127.3, 36.3, 127.4, 36.4])).toBe(true)
  })

  it('두 번째 영역도 센다', () => {
    expect(isOutsideCoverage(local, [129.02, 35.12, 129.05, 35.15])).toBe(false)
  })

  it('아직 아무것도 안 받았으면 판정하지 않는다 — 온라인이 그리는 중이다', () => {
    expect(isOutsideCoverage({ kind: 'none' }, [129.0, 35.0, 129.3, 35.3])).toBe(false)
  })
})
