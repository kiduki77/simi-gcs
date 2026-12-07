/**
 * 등고선: 평평한 지형에는 없음, nodata에 닿는 셀은 건너뜀, 선은 자기 표고에 위치.
 */
import { describe, expect, it } from 'vitest'
import {
  MIN_CONTOUR_RELIEF_M,
  buildContourLines,
  contourIntervalFor,
} from './terrain_contour_lines'
import type { TerrainGrid } from './terrain_grid_mesh'

const ORIGIN = { lat: 37.5, lon: 127 }
const BOUNDS = { south: 37.5, west: 127, north: 37.51, east: 127.01 }

function grid(
  rows: number,
  cols: number,
  elevation: (row: number, col: number) => number | null,
): TerrainGrid {
  const elevations: Array<number | null> = []
  for (let row = 0; row < rows; row += 1) {
    for (let col = 0; col < cols; col += 1) elevations.push(elevation(row, col))
  }
  return { bounds: BOUNDS, cols, rows, elevations }
}

function levelsOf(positions: Float32Array): number[] {
  const levels = new Set<number>()
  for (let index = 1; index < positions.length; index += 3) {
    levels.add(positions[index] as number)
  }
  return [...levels].sort((a, b) => a - b)
}

describe('등고선', () => {
  it('표고가 한 값뿐이면 아무것도 긋지 않는다', () => {
    const contours = buildContourLines(grid(4, 4, () => 100), ORIGIN)

    expect(contours.positions.length).toBe(0)
    expect(contours.intervalM).toBe(0)
  })

  it('경사면에는 간격마다 한 줄씩 서고, 그 줄은 자기 표고에 앉는다', () => {
    const contours = buildContourLines(grid(13, 4, (row) => row * 10), ORIGIN)

    expect(contours.intervalM).toBe(10)
    const levels = levelsOf(contours.positions)
    expect(levels[0]).toBe(10)
    expect(levels[levels.length - 1]).toBe(110)
    for (const level of levels) expect(level % 10).toBe(0)
  })

  it('nodata에 닿는 셀은 건너뛴다', () => {
    const full = buildContourLines(grid(6, 6, (row) => row * 20), ORIGIN)
    const holed = buildContourLines(
      grid(6, 6, (row, col) => (row === 2 && col === 2 ? null : row * 20)),
      ORIGIN,
    )

    expect(holed.positions.length).toBeGreaterThan(0)
    expect(holed.positions.length).toBeLessThan(full.positions.length)
  })

  it('표면 오차보다 작은 기복에는 긋지 않는다 — 바닷가 활주로의 ±1 m 잡음이 둔덕으로 선다', () => {
    const contours = buildContourLines(
      grid(5, 7, (row, col) => ((row * 7 + col) % 3) * 0.6 - 0.4),
      ORIGIN,
    )

    expect(contours.positions.length).toBe(0)
    expect(contours.intervalM).toBe(0)
  })

  it('간격은 기복에 맞춰 대략 여섯에서 열다섯 줄이 되도록 고른다', () => {
    expect(contourIntervalFor(MIN_CONTOUR_RELIEF_M - 0.1)).toBe(0)
    for (const spread of [6, 18, 45, 130, 420, 1800]) {
      const interval = contourIntervalFor(spread)
      const lines = spread / interval
      expect(lines).toBeGreaterThanOrEqual(spread < 12 ? 3 : 6)
      expect(lines).toBeLessThanOrEqual(15)
    }
  })

  it('격자가 한 줄뿐이면 그릴 셀이 없다', () => {
    expect(buildContourLines(grid(1, 8, (_row, col) => col * 10), ORIGIN).positions.length).toBe(0)
  })
})
