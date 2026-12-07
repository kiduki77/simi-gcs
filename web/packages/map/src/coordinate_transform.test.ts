import { describe, expect, it } from 'vitest'
import { fromMapCoord, toMapCoord } from './coordinate_transform'

/** 좌표 변환 테스트. 축 순서가 뒤집혀도 화면은 정상으로 그려지고 기체만 엉뚱한 곳에 찍히므로 값으로 고정한다. */
describe('coordinate_transform', () => {
  it('WGS84→3857 왕복이 오차 내에서 원좌표를 복원한다', () => {
    const samples = [
      { lat: 37.5665, lon: 126.978 },
      { lat: -33.8688, lon: 151.2093 },
      { lat: 0, lon: 0 },
    ]

    for (const { lat, lon } of samples) {
      const round = fromMapCoord(toMapCoord(lat, lon))
      expect(round.lat).toBeCloseTo(lat, 9)
      expect(round.lon).toBeCloseTo(lon, 9)
    }
  })

  it('축 순서를 뒤집지 않는다(서울 좌표로 확인)', () => {
    // 구면 메르카토르 식으로 직접 계산한 기대값과 비교한다(라이브러리 출력을 베끼면 뒤집혀도 통과함).
    const SEOUL = { lat: 37.5665, lon: 126.978 }
    const R = 6378137
    const expectedX = (SEOUL.lon * Math.PI * R) / 180
    const expectedY = R * Math.log(Math.tan(Math.PI / 4 + (SEOUL.lat * Math.PI) / 360))

    const [x, y] = toMapCoord(SEOUL.lat, SEOUL.lon)

    expect(x).toBeCloseTo(expectedX, 3)
    expect(y).toBeCloseTo(expectedY, 3)
    expect(x).toBeGreaterThan(y)
  })
})
