/**
 * 3D 지형 표면: nodata 셀에 닿는 삼각형을 만들지 않고(0으로 채우면 크레이터가 생김), 항적과 같은 원점을 쓰며, 높이를 부풀리지 않는다.
 */
import { describe, expect, it } from 'vitest'
import { toLocalMeters, type GeographicOrigin } from './replay_track_3d'
import {
  buildTerrainMesh,
  elevationAt,
  upsampleFactorFor,
  upsampleGrid,
  type TerrainGrid,
} from './terrain_grid_mesh'

const ORIGIN: GeographicOrigin = { lat: 37.4, lon: 127.1 }
const BOUNDS = { south: 37.39, west: 127.09, north: 37.41, east: 127.12 }

function grid(over: Partial<TerrainGrid> = {}): TerrainGrid {
  return {
    bounds: BOUNDS,
    cols: 2,
    rows: 2,
    elevations: [400, 410, 420, 430],
    ...over,
  }
}

describe('삼각망', () => {
  it('네 귀퉁이가 다 있는 사각형만 두 삼각형이 된다', () => {
    const mesh = buildTerrainMesh(grid(), ORIGIN)
    expect(mesh.positions).toHaveLength(4 * 3)
    expect(mesh.indices).toHaveLength(6)
    expect(mesh.holeCount).toBe(0)
    expect(mesh.minM).toBe(400)
    expect(mesh.maxM).toBe(430)
  })

  it('nodata 셀에 닿는 삼각형은 만들지 않는다', () => {
    const mesh = buildTerrainMesh(
      grid({
        cols: 3,
        rows: 3,
        elevations: [400, 401, 402, 410, null, 412, 420, 421, 422],
      }),
      ORIGIN,
    )
    expect(mesh.indices).toHaveLength(0)
    expect(mesh.holeCount).toBe(1)
    expect(mesh.positions).toHaveLength(8 * 3)
  })

  it('빈 셀에서 떨어진 사각형은 그대로 남는다', () => {
    const mesh = buildTerrainMesh(
      grid({
        cols: 4,
        rows: 2,
        elevations: [400, null, 402, 403, 500, 501, 502, 503],
      }),
      ORIGIN,
    )
    expect(mesh.indices).toHaveLength(6)
    expect(mesh.holeCount).toBe(1)
    expect(mesh.positions).toHaveLength(7 * 3)
  })

  it('표고가 하나도 없으면 빈 메시고 구멍 수만 남는다', () => {
    const mesh = buildTerrainMesh(grid({ elevations: [null, null, null, null] }), ORIGIN)
    expect(mesh.positions).toHaveLength(0)
    expect(mesh.holeCount).toBe(4)
  })

  it('한 줄짜리 격자는 면이 아니다', () => {
    const mesh = buildTerrainMesh(grid({ cols: 1, rows: 2, elevations: [400, 410] }), ORIGIN)
    expect(mesh.positions).toHaveLength(0)
  })
})

describe('좌표', () => {
  it('항적과 같은 원점·같은 축을 쓴다', () => {
    const mesh = buildTerrainMesh(grid(), ORIGIN)
    // 행 0이 남쪽, 열 0이 서쪽이다(서버가 담는 순서). 북쪽 기준으로 읽으면 지형이 남북으로 뒤집힌다.
    const corner = toLocalMeters(ORIGIN, BOUNDS.south, BOUNDS.west)
    expect(mesh.positions[0]).toBeCloseTo(corner.east, 3)
    expect(mesh.positions[2]).toBeCloseTo(-corner.north, 3)
  })

  it('높이는 AMSL 그대로다 — 과장을 여기서 곱하지 않는다', () => {
    const mesh = buildTerrainMesh(grid(), ORIGIN)
    expect([...mesh.positions.filter((_, index) => index % 3 === 1)]).toEqual([
      400, 410, 420, 430,
    ])
  })
})

describe('사진 좌표', () => {
  it('꼭짓점마다 그 위경도로 짚은 UV가 붙는다', () => {
    const mesh = buildTerrainMesh(grid(), ORIGIN, (lat, lon) => [lon, lat])
    expect(Array.from(mesh.uvs ?? [])).toEqual([
      BOUNDS.west, BOUNDS.south, BOUNDS.east, BOUNDS.south,
      BOUNDS.west, BOUNDS.north, BOUNDS.east, BOUNDS.north,
    ].map((value) => Math.fround(value)))
  })

  it('사진이 없으면 UV도 없다', () => {
    expect(buildTerrainMesh(grid(), ORIGIN).uvs).toBeNull()
  })
})

describe('올려 표본', () => {
  it('네 점이 이루는 면 위에만 점을 더 찍는다 — 높이가 새로 생기지 않는다', () => {
    const fine = upsampleGrid(grid(), 2)
    expect(fine.cols).toBe(3)
    expect(fine.rows).toBe(3)
    expect(fine.elevations[0]).toBe(400)
    expect(fine.elevations[8]).toBe(430)
    expect(fine.elevations[4]).toBeCloseTo(415, 9)
  })

  it('귀퉁이 하나라도 비면 그 칸 안의 새 점도 빈다', () => {
    const fine = upsampleGrid(grid({ elevations: [400, null, 420, 430] }), 2)
    expect(fine.elevations[4]).toBeNull()
  })

  it('배율은 목표 칸 수에 맞추고 8을 넘지 않는다', () => {
    expect(upsampleFactorFor(grid(), 160)).toBe(8)
    expect(upsampleFactorFor(grid({ cols: 81, rows: 81, elevations: [] }), 160)).toBe(2)
    expect(upsampleFactorFor(grid({ cols: 200, rows: 2, elevations: [] }), 160)).toBe(1)
  })
})

describe('그 자리의 지면', () => {
  it('격자 안에서는 쌍선형이다', () => {
    const middle = elevationAt(
      grid(),
      (BOUNDS.south + BOUNDS.north) / 2,
      (BOUNDS.west + BOUNDS.east) / 2,
    )
    expect(middle).toBeCloseTo(415, 9)
  })

  it('격자 밖이거나 귀퉁이가 비면 모른다', () => {
    expect(elevationAt(grid(), BOUNDS.north + 1, BOUNDS.west)).toBeNull()
    expect(
      elevationAt(grid({ elevations: [400, null, 420, 430] }), BOUNDS.south, BOUNDS.west),
    ).toBeNull()
  })
})
