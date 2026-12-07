import type { Coordinate } from 'ol/coordinate'
import { Point, Polygon, type Geometry } from "ol/geom";

/**
 * 도형 하나를 대표하는 한 점(선택 표시와 연출 위치).
 * 오목한 도형은 무게중심이 도형 밖에 떨어지므로 폴리곤은 getInteriorPoint()를 쓴다.
 */
export function geometryAnchor(geometry: Geometry | undefined): Coordinate | null {
  if (geometry instanceof Point) return geometry.getCoordinates()
  if (geometry instanceof Polygon) {
    // getInteriorPoint()의 셋째 값은 좌표가 아니라 폭이므로 버린다.
    const [x, y] = geometry.getInteriorPoint().getCoordinates()
    return x === undefined || y === undefined ? null : [x, y]
  }
  return null
}
