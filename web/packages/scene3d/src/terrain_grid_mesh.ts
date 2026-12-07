/**
 * 3D 지형 표면. 서버가 준 지형 격자를 `BufferGeometry`용 배열로 변환한다.
 * nodata 셀에 닿는 삼각형은 만들지 않는다. 0으로 채우면 구멍이 아니라 크레이터가 생긴다.
 */
import { toLocalMeters, type GeographicOrigin } from './replay_track_3d'

export interface TerrainGridBounds {
  readonly south: number
  readonly west: number
  readonly north: number
  readonly east: number
}

export interface TerrainGrid {
  readonly bounds: TerrainGridBounds
  readonly cols: number
  readonly rows: number
  readonly elevations: readonly (number | null)[]
}

export interface TerrainMesh {
  readonly positions: Float32Array
  readonly uvs: Float32Array | null
  readonly indices: Uint32Array
  readonly holeCount: number
  readonly minM: number
  readonly maxM: number
}

const EMPTY: TerrainMesh = {
  positions: new Float32Array(0),
  uvs: null,
  indices: new Uint32Array(0),
  holeCount: 0,
  minM: 0,
  maxM: 0,
}

export function buildTerrainMesh(
  grid: TerrainGrid,
  origin: GeographicOrigin,
  uvAt: ((lat: number, lon: number) => readonly [number, number]) | null = null,
): TerrainMesh {
  const { cols, rows, bounds, elevations } = grid
  if (cols < 2 || rows < 2 || elevations.length < cols * rows) return EMPTY

  // 격자 간격은 `rows - 1`로 나눈다. 끝 행/열이 bbox 경계에 정확히 닿아야 여유 오차가 생기지 않는다.
  const latStep = (bounds.north - bounds.south) / (rows - 1)
  const lonStep = (bounds.east - bounds.west) / (cols - 1)

  const vertexOf = new Int32Array(cols * rows).fill(-1)
  const positions: number[] = []
  const uvs: number[] = []
  let minM = Infinity
  let maxM = -Infinity
  let holeCount = 0

  for (let row = 0; row < rows; row += 1) {
    // 행 0 = 남쪽(서버가 담는 순서 그대로).
    const lat = bounds.south + row * latStep
    for (let col = 0; col < cols; col += 1) {
      const cell = row * cols + col
      const elevation = elevations[cell]
      if (elevation === null || elevation === undefined || !Number.isFinite(elevation)) {
        holeCount += 1
        continue
      }
      const lon = bounds.west + col * lonStep
      const { east, north } = toLocalMeters(origin, lat, lon)
      vertexOf[cell] = positions.length / 3
      positions.push(east, elevation, -north)
      if (uvAt !== null) uvs.push(...uvAt(lat, lon))
      if (elevation < minM) minM = elevation
      if (elevation > maxM) maxM = elevation
    }
  }
  if (positions.length === 0) return { ...EMPTY, holeCount }

  const indices: number[] = []
  for (let row = 0; row < rows - 1; row += 1) {
    for (let col = 0; col < cols - 1; col += 1) {
      const topLeft = vertexOf[row * cols + col] as number
      const topRight = vertexOf[row * cols + col + 1] as number
      const bottomLeft = vertexOf[(row + 1) * cols + col] as number
      const bottomRight = vertexOf[(row + 1) * cols + col + 1] as number
      // 네 귀퉁이가 모두 있어야 사각형을 만든다. 셋만으로 삼각형을 만들면 없는 경사면이 생긴다.
      if (topLeft < 0 || topRight < 0 || bottomLeft < 0 || bottomRight < 0) continue
      indices.push(topLeft, bottomLeft, topRight, topRight, bottomLeft, bottomRight)
    }
  }

  return {
    positions: new Float32Array(positions),
    uvs: uvAt === null ? null : new Float32Array(uvs),
    indices: new Uint32Array(indices),
    holeCount,
    minM,
    maxM,
  }
}

export function upsampleGrid(grid: TerrainGrid, factor: number): TerrainGrid {
  const step = Math.max(1, Math.floor(factor))
  const { cols, rows, elevations } = grid
  if (step === 1 || cols < 2 || rows < 2 || elevations.length < cols * rows) return grid
  const outCols = (cols - 1) * step + 1
  const outRows = (rows - 1) * step + 1
  const out: (number | null)[] = new Array(outCols * outRows).fill(null)
  const valueAt = (row: number, col: number): number | null => {
    const value = elevations[row * cols + col]
    return value === null || value === undefined || !Number.isFinite(value) ? null : value
  }
  for (let row = 0; row < outRows; row += 1) {
    const sourceRow = Math.min(Math.floor(row / step), rows - 2)
    const fy = row / step - sourceRow
    for (let col = 0; col < outCols; col += 1) {
      const sourceCol = Math.min(Math.floor(col / step), cols - 2)
      const fx = col / step - sourceCol
      const southWest = valueAt(sourceRow, sourceCol)
      const southEast = valueAt(sourceRow, sourceCol + 1)
      const northWest = valueAt(sourceRow + 1, sourceCol)
      const northEast = valueAt(sourceRow + 1, sourceCol + 1)
      if (southWest === null || southEast === null || northWest === null || northEast === null)
        continue
      const south = southWest + (southEast - southWest) * fx
      const north = northWest + (northEast - northWest) * fx
      out[row * outCols + col] = south + (north - south) * fy
    }
  }
  return { bounds: grid.bounds, cols: outCols, rows: outRows, elevations: out }
}

export function upsampleFactorFor(grid: TerrainGrid, target = 160): number {
  const longest = Math.max(grid.cols, grid.rows) - 1
  if (longest <= 0) return 1
  return Math.max(1, Math.min(8, Math.floor(target / longest)))
}

export function elevationAt(grid: TerrainGrid, lat: number, lon: number): number | null {
  const { cols, rows, bounds, elevations } = grid
  if (cols < 2 || rows < 2) return null
  const fy = ((lat - bounds.south) / (bounds.north - bounds.south)) * (rows - 1)
  const fx = ((lon - bounds.west) / (bounds.east - bounds.west)) * (cols - 1)
  if (!(fx >= 0 && fx <= cols - 1 && fy >= 0 && fy <= rows - 1)) return null
  const row = Math.min(Math.floor(fy), rows - 2)
  const col = Math.min(Math.floor(fx), cols - 2)
  const at = (r: number, c: number) => {
    const value = elevations[r * cols + c]
    return value === null || value === undefined || !Number.isFinite(value) ? null : value
  }
  const southWest = at(row, col)
  const southEast = at(row, col + 1)
  const northWest = at(row + 1, col)
  const northEast = at(row + 1, col + 1)
  if (southWest === null || southEast === null || northWest === null || northEast === null)
    return null
  const tx = fx - col
  const ty = fy - row
  const south = southWest + (southEast - southWest) * tx
  const north = northWest + (northEast - northWest) * tx
  return south + (north - south) * ty
}
