/**
 * 3D 바닥에 입힐 위성 사진. XYZ tile을 캔버스 한 장으로 이어 붙인다.
 * 2D 지도(`map_tile_layer`)와 같은 원천을 써서 두 화면의 바닥이 같다.
 */
import type { GroundBounds } from './scene_ground_extent'

export const TILE_PX = 256
/** 캔버스 한 변 상한(px). WebGL `MAX_TEXTURE_SIZE`가 4096 미만인 GPU는 드물다. */
export const MOSAIC_MAX_PX = 4096
const MAX_TILES = 256

export interface MosaicPlan {
  readonly zoom: number
  readonly xMin: number
  readonly xMax: number
  readonly yMin: number
  readonly yMax: number
  readonly widthPx: number
  readonly heightPx: number
}

export function mercatorTile(lat: number, lon: number, zoom: number): { x: number; y: number } {
  const scale = 2 ** zoom
  const latRad = (Math.max(-85.0511, Math.min(85.0511, lat)) * Math.PI) / 180
  return {
    x: ((lon + 180) / 360) * scale,
    y: ((1 - Math.log(Math.tan(latRad) + 1 / Math.cos(latRad)) / Math.PI) / 2) * scale,
  }
}

export function planMosaic(
  bounds: GroundBounds,
  maxZoom: number,
  maxPx: number = MOSAIC_MAX_PX,
): MosaicPlan | null {
  if (!(bounds.north > bounds.south) || !(bounds.east > bounds.west)) return null
  for (let zoom = Math.floor(maxZoom); zoom >= 0; zoom -= 1) {
    const northWest = mercatorTile(bounds.north, bounds.west, zoom)
    const southEast = mercatorTile(bounds.south, bounds.east, zoom)
    const xMin = Math.floor(northWest.x)
    const xMax = Math.floor(southEast.x)
    const yMin = Math.floor(northWest.y)
    const yMax = Math.floor(southEast.y)
    const cols = xMax - xMin + 1
    const rows = yMax - yMin + 1
    if (cols * TILE_PX > maxPx || rows * TILE_PX > maxPx || cols * rows > MAX_TILES) continue
    return { zoom, xMin, xMax, yMin, yMax, widthPx: cols * TILE_PX, heightPx: rows * TILE_PX }
  }
  return null
}

export function mosaicUv(plan: MosaicPlan, lat: number, lon: number): [number, number] {
  const at = mercatorTile(lat, lon, plan.zoom)
  const cols = plan.xMax - plan.xMin + 1
  const rows = plan.yMax - plan.yMin + 1
  return [(at.x - plan.xMin) / cols, 1 - (at.y - plan.yMin) / rows]
}

export function tileUrl(template: string, zoom: number, x: number, y: number): string {
  return template
    .replaceAll('{z}', String(zoom))
    .replaceAll('{x}', String(x))
    .replaceAll('{y}', String(y))
}

function loadImage(url: string, signal: AbortSignal): Promise<HTMLImageElement | null> {
  return new Promise((resolve) => {
    if (signal.aborted) {
      resolve(null)
      return
    }
    const image = new Image()
    // WebGL 텍스처로 올리려면 CORS로 받아야 한다. 아니면 canvas가 오염돼 texImage2D가 보안 오류를 던진다.
    image.crossOrigin = 'anonymous'
    const done = (value: HTMLImageElement | null) => {
      signal.removeEventListener('abort', abort)
      resolve(value)
    }
    const abort = () => {
      image.src = ''
      done(null)
    }
    signal.addEventListener('abort', abort)
    image.onload = () => done(image)
    image.onerror = () => done(null)
    image.src = url
  })
}

export interface ImageryMosaic {
  readonly canvas: HTMLCanvasElement
  readonly plan: MosaicPlan
  readonly loaded: number
  readonly requested: number
}

export async function loadImageryMosaic(
  templates: readonly string[],
  plan: MosaicPlan,
  signal: AbortSignal,
): Promise<ImageryMosaic | null> {
  if (templates.length === 0) return null
  const canvas = document.createElement('canvas')
  canvas.width = plan.widthPx
  canvas.height = plan.heightPx
  const context = canvas.getContext('2d')
  if (context === null) return null

  const jobs: Promise<boolean>[] = []
  for (let y = plan.yMin; y <= plan.yMax; y += 1) {
    for (let x = plan.xMin; x <= plan.xMax; x += 1) {
      jobs.push(
        (async () => {
          for (const template of templates) {
            const image = await loadImage(tileUrl(template, plan.zoom, x, y), signal)
            if (image === null) continue
            context.drawImage(image, (x - plan.xMin) * TILE_PX, (y - plan.yMin) * TILE_PX)
            return true
          }
          return false
        })(),
      )
    }
  }
  const results = await Promise.all(jobs)
  if (signal.aborted) return null
  const loaded = results.filter(Boolean).length
  if (loaded === 0) return null
  return { canvas, plan, loaded, requested: results.length }
}
