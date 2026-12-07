/**
 * 받기 전에 타일 수·용량을 화면이 미리 계산한다. 서버가 최종 판정(basemap_downloader)하지만
 * 응답을 기다리면 지도를 움직이는 동안 숫자가 안 보이므로 같은 식을 화면에도 둔다.
 */
import type { BoundsWSEN } from './basemap'

/** 보이는 배율보다 몇 단계 더 자세히 받는지. 서버 EXTRA_DETAIL_ZOOM과 같은 값. */
export const EXTRA_DETAIL_ZOOM = 2
const MAX_ZOOM = 19

/** tile 한 장의 대략 크기(바이트). 256px PNG 실측 평균. 용량은 어림수로만 보인다. */
const BYTES_PER_TILE = 25_000

function tileX(lon: number, zoom: number): number {
  return Math.floor(((lon + 180) / 360) * 2 ** zoom)
}

function tileY(lat: number, zoom: number): number {
  const clamped = Math.max(-85.0511, Math.min(85.0511, lat))
  const rad = (clamped * Math.PI) / 180
  return Math.floor(((1 - Math.asinh(Math.tan(rad)) / Math.PI) / 2) * 2 ** zoom)
}

/** 이 사각형을 0..maxZoom으로 받을 때 tile 수 */
export function countTiles(bounds: BoundsWSEN, maxZoom: number): number {
  const [west, south, east, north] = bounds
  let total = 0
  for (let zoom = 0; zoom <= Math.min(MAX_ZOOM, maxZoom); zoom += 1) {
    const limit = 2 ** zoom - 1
    const x0 = Math.max(0, tileX(west, zoom))
    const x1 = Math.min(limit, tileX(east, zoom))
    const y0 = Math.max(0, tileY(north, zoom)) // y는 북쪽이 0이라 뒤집힌다
    const y1 = Math.min(limit, tileY(south, zoom))
    total += Math.max(0, x1 - x0 + 1) * Math.max(0, y1 - y0 + 1)
  }
  return total
}

export interface DownloadEstimate {
  readonly tiles: number
  readonly maxZoom: number
  /** 어림 용량. 약이라고 읽히게 소수점 한 자리만 쓴다. */
  readonly megabytes: number
}

export function estimateDownload(bounds: BoundsWSEN, zoom: number): DownloadEstimate {
  const maxZoom = Math.min(MAX_ZOOM, zoom + EXTRA_DETAIL_ZOOM)
  const tiles = countTiles(bounds, maxZoom)
  return { tiles, maxZoom, megabytes: (tiles * BYTES_PER_TILE) / 1024 / 1024 }
}
