/**
 * 3D 바닥이 덮는 구역. 비행 bbox보다 넓게 잡는다.
 * 딱 맞추면 작은 측량 비행에서 바닥이 허공에 뜬 판처럼 보이고 어디서 난 비행인지 알 수 없다.
 */
import type { GeographicOrigin } from './replay_track_3d'

export interface GroundBounds {
  readonly south: number
  readonly west: number
  readonly north: number
  readonly east: number
}

/** 서버 `GRID_MARGIN_FRACTION`과 같은 값. */
export const GROUND_MARGIN_FRACTION = 0.6
/** 서버 `GRID_MIN_MARGIN_M`과 같은 값. */
export const GROUND_MIN_MARGIN_M = 300

const METERS_PER_DEGREE_LAT = 111_320

export function groundBoundsAround(points: readonly GeographicOrigin[]): GroundBounds | null {
  if (points.length === 0) return null
  let south = Infinity
  let north = -Infinity
  let west = Infinity
  let east = -Infinity
  for (const { lat, lon } of points) {
    if (!Number.isFinite(lat) || !Number.isFinite(lon)) continue
    if (lat < south) south = lat
    if (lat > north) north = lat
    if (lon < west) west = lon
    if (lon > east) east = lon
  }
  if (!Number.isFinite(south) || !Number.isFinite(west)) return null
  const margin = GROUND_MARGIN_FRACTION * Math.hypot(north - south, east - west)
  const cosLat = Math.max(Math.cos((((south + north) / 2) * Math.PI) / 180), 1e-6)
  const padLat = Math.max(margin, GROUND_MIN_MARGIN_M / METERS_PER_DEGREE_LAT)
  const padLon = Math.max(margin, GROUND_MIN_MARGIN_M / (METERS_PER_DEGREE_LAT * cosLat))
  return { south: south - padLat, west: west - padLon, north: north + padLat, east: east + padLon }
}
