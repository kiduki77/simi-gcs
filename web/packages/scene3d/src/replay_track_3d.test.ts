import { describe, expect, it } from 'vitest'
import {
  buildReplayTrack,
  fromLocalMeters,
  lerpAngle,
  poseAt,
  toLocalMeters,
  travelledSegments,
  type TrackPoint,
} from './replay_track_3d'

const START = Date.parse('2026-08-22T06:00:00.000Z')

function point(seconds: number, over: Partial<TrackPoint> = {}): TrackPoint {
  return {
    observedAtIso: new Date(START + seconds * 1000).toISOString(),
    lat: 37.5,
    lon: 127.0,
    altRelM: 50,
    rollRad: 0,
    pitchRad: 0,
    yawRad: 0,
    ...over,
  }
}

describe('toLocalMeters', () => {
  it('원점에서 0이다', () => {
    expect(toLocalMeters({ lat: 37.5, lon: 127 }, 37.5, 127)).toEqual({ east: 0, north: 0 })
  })

  it('위도 1도는 약 110 km 북쪽이다', () => {
    const { north } = toLocalMeters({ lat: 37.5, lon: 127 }, 38.5, 127)
    expect(north / 1000).toBeCloseTo(110.5, 1)
  })

  it('경도 거리는 위도로 줄어든다 — 이 보정이 없으면 3D에서 가로가 부푼다', () => {
    const { east } = toLocalMeters({ lat: 37.5, lon: 127 }, 37.5, 128)
    expect(east / 1000).toBeCloseTo(111.32 * Math.cos((37.5 * Math.PI) / 180), 1)
  })
})

describe('lerpAngle', () => {
  it('짧은 쪽으로 돈다', () => {
    const from = (359 * Math.PI) / 180
    const to = (1 * Math.PI) / 180
    const half = lerpAngle(from, to, 0.5)
    expect((half * 180) / Math.PI).toBeCloseTo(360, 3)
  })
})

describe('buildReplayTrack', () => {
  it('좌표가 있는 점이 둘 미만이면 궤적이 없다', () => {
    expect(buildReplayTrack([point(0, { lat: null, lon: null })])).toBeNull()
    expect(buildReplayTrack([point(0)])).toBeNull()
  })

  it('원점은 좌표가 있는 첫 점이다', () => {
    const track = buildReplayTrack([
      point(0, { lat: null, lon: null }),
      point(1, { lat: 37.6, lon: 127.1 }),
      point(2, { lat: 37.6, lon: 127.1 }),
    ])
    expect(track?.origin).toEqual({ lat: 37.6, lon: 127.1 })
    expect(track?.samples).toHaveLength(2)
  })

  it('자세가 없는 구간은 마지막으로 아는 자세를 끌고 간다', () => {
    const track = buildReplayTrack([
      point(0, { rollRad: 0.4 }),
      point(1, { rollRad: null }),
    ])
    expect(track?.samples[1]?.rollRad).toBe(0.4)
  })
})

describe('poseAt', () => {
  const track = buildReplayTrack([
    point(0, { lat: 37.5, lon: 127.0, altRelM: 0 }),
    point(10, { lat: 37.5, lon: 127.0, altRelM: 100 }),
  ])!

  it('표본 사이를 이어서 준다 — 4 Hz를 60 fps로 그리면 계단을 밟는다', () => {
    expect(poseAt(track, START + 5000)?.up).toBeCloseTo(50)
  })

  it('구간 밖이면 가장 가까운 끝이다', () => {
    expect(poseAt(track, START - 5000)?.up).toBe(0)
    expect(poseAt(track, START + 99_000)?.up).toBe(100)
    expect(poseAt(track, null)?.up).toBe(0)
  })
})

describe('travelledSegments', () => {
  const track = buildReplayTrack([point(0), point(10), point(20)])!

  it('아직 시작 전이면 0이다 — 지나온 선이 없어야 한다', () => {
    expect(travelledSegments(track, null)).toBe(0)
    expect(travelledSegments(track, START - 1000)).toBe(0)
  })

  it('구간 가운데에 있으면 그 구간까지 지나온 것으로 센다', () => {
    expect(travelledSegments(track, START + 5000)).toBe(1)
    expect(travelledSegments(track, START + 15_000)).toBe(2)
  })

  it('끝에서는 모든 구간이다', () => {
    expect(travelledSegments(track, START + 99_000)).toBe(2)
  })
})

describe('fromLocalMeters', () => {
  it('toLocalMeters의 역이다 — 두 식이 어긋나면 그 차이가 사진과 항적의 어긋남이다', () => {
    const origin = { lat: 35.17, lon: 128.94 }
    const { east, north } = toLocalMeters(origin, 35.1735, 128.9462)
    const back = fromLocalMeters(origin, east, north)
    expect(back.lat).toBeCloseTo(35.1735, 10)
    expect(back.lon).toBeCloseTo(128.9462, 10)
  })
})
