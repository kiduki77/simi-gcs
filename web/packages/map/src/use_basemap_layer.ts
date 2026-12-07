/**
 * 지도 하나에 배경을 깔고 받아 둔 영역을 벗어났는지 알려 준다.
 * 배경은 두 겹(map_tile_layer)이며 둘 중 하나만 있어도 지도는 뜬다.
 */
import { useEffect, useState } from 'react'
import type Map from 'ol/Map'
import { type BasemapConfig, type BoundsWSEN, type OnlineBasemap, isOutsideCoverage } from './basemap'
import { fromMapCoord } from './coordinate_transform'
import { createLocalTileLayer, createOnlineTileLayer } from './map_tile_layer'
import { useMapViewStore } from './map_view_store'

export interface BasemapLayerState {
  readonly basemap: OnlineBasemap
  /** 현재 화면이 받아 둔 영역 밖인지. 아무것도 안 받았으면 항상 false. */
  readonly outsideCoverage: boolean
  /** 브라우저가 보는 인터넷 연결. 없으면 받아 둔 것만 그린다. */
  readonly online: boolean
}

export function useOnline(): boolean {
  const [online, setOnline] = useState(() =>
    typeof navigator === 'undefined' ? true : navigator.onLine,
  )
  useEffect(() => {
    const update = () => setOnline(navigator.onLine)
    window.addEventListener('online', update)
    window.addEventListener('offline', update)
    return () => {
      window.removeEventListener('online', update)
      window.removeEventListener('offline', update)
    }
  }, [])
  return online
}

/** `config`는 값이 바뀔 때만 새 객체여야 한다. 렌더마다 새로 만들면 레이어를 매번 다시 깐다. */
export function useBasemapLayer(map: Map | null, config: BasemapConfig): BasemapLayerState {
  const online = useOnline()
  const basemap = useMapViewStore((s) => s.basemap)
  const rememberView = useMapViewStore((s) => s.remember)
  const [outsideCoverage, setOutsideCoverage] = useState(false)
  const onlineTiles = config.online[basemap]
  const { attribution, local } = config

  // 온라인 배경. 인터넷이 없으면 안 깐다(실패할 요청을 화면 가득 보내지 않게).
  useEffect(() => {
    if (map === null || !online || onlineTiles === null) return
    const layer = createOnlineTileLayer(onlineTiles, attribution)
    map.addLayer(layer)
    return () => {
      map.removeLayer(layer)
    }
  }, [map, online, onlineTiles, attribution])

  // 받아 둔 배경. 새로 받으면 local이 바뀌어 다시 깔고 새 tile을 읽는다.
  useEffect(() => {
    if (map === null || local.kind !== 'ready') return
    const layer = createLocalTileLayer(local.tiles)
    map.addLayer(layer)
    return () => {
      map.removeLayer(layer)
    }
  }, [map, local])

  // 범위 밖 판정은 moveend(끌기·확대가 끝난 뒤)에서만 한다.
  useEffect(() => {
    if (map === null) return
    const evaluate = () => {
      setOutsideCoverage(isOutsideCoverage(local, viewBounds(map)))
      const center = map.getView().getCenter()
      const zoom = map.getView().getZoom()
      if (center && zoom !== undefined) {
        rememberView([center[0] ?? 0, center[1] ?? 0], Math.round(zoom))
      }
    }
    evaluate()
    map.on('moveend', evaluate)
    return () => {
      map.un('moveend', evaluate)
    }
  }, [map, local, rememberView])

  return { basemap, outsideCoverage, online }
}

/** 현재 보이는 화면의 WGS84 (west, south, east, north) */
export function viewBounds(map: Map): BoundsWSEN {
  const extent = map.getView().calculateExtent(map.getSize())
  const southWest = fromMapCoord([extent[0] ?? 0, extent[1] ?? 0])
  const northEast = fromMapCoord([extent[2] ?? 0, extent[3] ?? 0])
  return [southWest.lon, southWest.lat, northEast.lon, northEast.lat]
}
