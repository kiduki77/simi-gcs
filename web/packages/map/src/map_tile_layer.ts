import TileLayer from 'ol/layer/Tile'
import XYZ from 'ol/source/XYZ'
import type { TileSource } from './basemap'

/**
 * 배경지도는 두 겹. 위는 받아 둔 로컬 tile(있으면 우선, 네트워크 없이 현장에서 그려짐),
 * 밑은 온라인 tile(인터넷이 있을 때만, 아직 안 받은 곳을 메움).
 */
// 온라인을 위에 둔다. 테마·일반/위성 선택은 온라인이 즉시 보여 주고 실패하거나 오프라인이면 아래 로컬 tile이 메운다.
const LOCAL_Z_INDEX = -2
const ONLINE_Z_INDEX = -1

/** 아직 안 받은 곳을 메우는 온라인 배경. */
export function createOnlineTileLayer(tiles: TileSource, attribution: string): TileLayer<XYZ> {
  const layer = new TileLayer({
    source: new XYZ({
      url: tiles.url,
      attributions: attribution === '' ? undefined : attribution,
      minZoom: tiles.minZoom,
      maxZoom: tiles.maxZoom,
      crossOrigin: 'anonymous',
    }),
  })
  layer.setZIndex(ONLINE_Z_INDEX)
  return layer
}

/** 받아 둔 tile. */
export function createLocalTileLayer(tiles: TileSource): TileLayer<XYZ> {
  const layer = new TileLayer({
    source: new XYZ({
      url: tiles.url,
      // 받아 둔 배율 밖은 404뿐이다. 상한을 알려 주면 OpenLayers가 마지막 배율 tile을 늘려 그린다.
      maxZoom: tiles.maxZoom,
      // 하한도 알려 준다. 받기는 z16부터라 그 아래로 축소하면 없는 tile을 계속 요청해 서버 로그가 404로 덮인다.
      minZoom: tiles.minZoom,
    }),
  })
  layer.setZIndex(LOCAL_Z_INDEX)
  return layer
}
