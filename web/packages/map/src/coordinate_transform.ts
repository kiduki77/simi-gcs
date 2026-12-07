import { fromLonLat, toLonLat } from 'ol/proj'
import type { Coordinate } from 'ol/coordinate'

/** WGS84(도)를 EPSG:3857로 변환. 시그니처는 텔레메트리 관례 (lat, lon)이고 축 뒤집기는 여기서만 한다. */
export function toMapCoord(lat: number, lon: number): [number, number] {
  return fromLonLat([lon, lat]) as [number, number]
}

export interface LatLon {
  readonly lat: number
  readonly lon: number
}

export function fromMapCoord([x, y]: [number, number]): LatLon {
  const coordinate: Coordinate = toLonLat([x, y])
  const lon = coordinate[0]
  const lat = coordinate[1]
  if (lon === undefined || lat === undefined) {
    throw new Error('OpenLayers가 잘못된 좌표를 반환함')
  }
  return { lat, lon }
}
