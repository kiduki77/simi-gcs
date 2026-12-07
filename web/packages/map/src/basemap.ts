/**
 * What a map draws underneath everything else. The caller builds it from the server's basemap answer
 * and the user's theme; this package never knows a tile URL of its own.
 */

/** WGS84 degrees, (west, south, east, north). */
export type BoundsWSEN = readonly [number, number, number, number]

export type OnlineBasemap = 'normal' | 'satellite'

/** An XYZ tile source. `url` is a template with `{z}`, `{x}`, `{y}`. */
export interface TileSource {
  readonly url: string
  readonly minZoom: number
  readonly maxZoom: number
}

/** Tiles downloaded to the GCS, drawn even without internet. */
export type LocalBasemap =
  | { readonly kind: 'none' }
  | { readonly kind: 'ready'; readonly tiles: TileSource; readonly regions: readonly BoundsWSEN[] }
  | { readonly kind: 'unavailable'; readonly detail: string }

export interface BasemapConfig {
  /** Online tiles per picker choice, already resolved for the theme. null when that choice has no source. */
  readonly online: Readonly<Record<OnlineBasemap, TileSource | null>>
  readonly attribution: string
  readonly local: LocalBasemap
}

export const NO_BASEMAP: BasemapConfig = {
  online: { normal: null, satellite: null },
  attribution: '',
  local: { kind: 'none' },
}

/** Whether the view lies outside every downloaded region. Without downloaded regions there is nothing to leave. */
export function isOutsideCoverage(local: LocalBasemap, view: BoundsWSEN): boolean {
  if (local.kind !== 'ready' || local.regions.length === 0) return false
  const [vWest, vSouth, vEast, vNorth] = view
  return !local.regions.some(([west, south, east, north]) => {
    return !(vWest > east || vEast < west || vSouth > north || vNorth < south)
  })
}
