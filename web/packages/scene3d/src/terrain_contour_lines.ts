/**
 * 등고선. 지형 격자에서 일정 표고 간격의 선을 뽑는다.
 * 음영의 밝기는 표고가 아니라 경사에 따라 달라서 표고를 읽을 수 없어 등고선을 추가한다.
 */
import { toLocalMeters, type GeographicOrigin } from './replay_track_3d'
import type { TerrainGrid } from './terrain_grid_mesh'

export interface TerrainContours {
  readonly positions: Float32Array
  readonly intervalM: number
}

const EMPTY: TerrainContours = { positions: new Float32Array(0), intervalM: 0 }

const NICE_INTERVALS = [1, 2, 5, 10, 20, 25, 50, 100, 200, 250, 500] as const
const TARGET_LINES = 12

export const MIN_CONTOUR_RELIEF_M = 5

const MAX_SEGMENTS = 60_000

export function contourIntervalFor(spreadM: number): number {
  if (!(spreadM >= MIN_CONTOUR_RELIEF_M)) return 0
  const rough = spreadM / TARGET_LINES
  return NICE_INTERVALS.find((candidate) => candidate >= rough) ?? 0
}

interface Corner {
  readonly x: number
  readonly z: number
  readonly v: number
}

function crossTriangle(a: Corner, b: Corner, c: Corner, level: number, out: number[]): void {
  const hits: Array<{ x: number; z: number }> = []
  for (const [from, to] of [
    [a, b],
    [b, c],
    [c, a],
  ] as const) {
    if (from.v < level === to.v < level) continue
    const t = (level - from.v) / (to.v - from.v)
    hits.push({ x: from.x + (to.x - from.x) * t, z: from.z + (to.z - from.z) * t })
  }
  const [first, second] = hits
  if (hits.length !== 2 || first === undefined || second === undefined) return
  if (first.x === second.x && first.z === second.z) return
  out.push(first.x, level, first.z, second.x, level, second.z)
}

export function buildContourLines(
  grid: TerrainGrid,
  origin: GeographicOrigin,
): TerrainContours {
  const { cols, rows, bounds, elevations } = grid
  if (cols < 2 || rows < 2 || elevations.length < cols * rows) return EMPTY

  let minM = Infinity
  let maxM = -Infinity
  for (const elevation of elevations) {
    if (elevation === null || !Number.isFinite(elevation)) continue
    if (elevation < minM) minM = elevation
    if (elevation > maxM) maxM = elevation
  }
  if (!Number.isFinite(minM) || !Number.isFinite(maxM) || maxM <= minM) return EMPTY

  const intervalM = contourIntervalFor(maxM - minM)
  if (intervalM === 0) return EMPTY

  const latStep = (bounds.north - bounds.south) / (rows - 1)
  const lonStep = (bounds.east - bounds.west) / (cols - 1)
  const at = (row: number, col: number): Corner | null => {
    const elevation = elevations[row * cols + col]
    if (elevation === null || elevation === undefined || !Number.isFinite(elevation)) return null
    const { east, north } = toLocalMeters(
      origin,
      bounds.south + row * latStep,
      bounds.west + col * lonStep,
    )
    return { x: east, z: -north, v: elevation }
  }

  const out: number[] = []
  for (let row = 0; row < rows - 1 && out.length < MAX_SEGMENTS * 6; row += 1) {
    for (let col = 0; col < cols - 1; col += 1) {
      const southWest = at(row, col)
      const southEast = at(row, col + 1)
      const northWest = at(row + 1, col)
      const northEast = at(row + 1, col + 1)
      if (southWest === null || southEast === null || northWest === null || northEast === null)
        continue
      let low = Infinity
      let high = -Infinity
      for (const corner of [southWest, southEast, northWest, northEast]) {
        if (corner.v < low) low = corner.v
        if (corner.v > high) high = corner.v
      }
      for (
        let level = Math.ceil(low / intervalM) * intervalM;
        level <= high;
        level += intervalM
      ) {
        if (level <= minM || level >= maxM) continue
        crossTriangle(southWest, northWest, southEast, level, out)
        crossTriangle(southEast, northWest, northEast, level, out)
      }
    }
  }
  if (out.length === 0) return EMPTY
  return { positions: new Float32Array(out), intervalM }
}
