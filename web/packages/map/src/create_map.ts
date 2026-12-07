import Map from 'ol/Map'
import View from 'ol/View'
import type { Coordinate } from 'ol/coordinate'

export interface CreateMapOptions {
  readonly center: Coordinate
  readonly zoom: number
  readonly minZoom?: number
  readonly maxZoom?: number
}

/** OpenLayers 공통 초기화만 한다. 레이어와 상호작용은 호출부가 소유한다. */
export function createMap(target: HTMLElement, options: CreateMapOptions): Map {
  return new Map({
    target,
    controls: [],
    view: new View({
      center: options.center,
      zoom: options.zoom,
      minZoom: options.minZoom,
      maxZoom: options.maxZoom,
    }),
  })
}
