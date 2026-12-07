import { create } from 'zustand'
import type { OnlineBasemap } from './basemap'

export const BASEMAP_STORAGE_KEY = 'simi.map.basemap.v1'

function storedBasemap(): OnlineBasemap {
  try {
    return globalThis.localStorage?.getItem(BASEMAP_STORAGE_KEY) === 'satellite'
      ? 'satellite'
      : 'normal'
  } catch {
    return 'normal'
  }
}

/** 운용자가 마지막으로 본 지도 시점과 모든 지도 화면이 함께 쓰는 배경 선택. 시점은 useBasemapLayer의 moveend가 갱신한다. */
interface MapViewState {
  /** EPSG:3857 좌표(createMap·View.setCenter와 같은 단위) */
  center: [number, number] | null
  zoom: number
  basemap: OnlineBasemap
  remember: (center: [number, number], zoom: number) => void
  setBasemap: (basemap: OnlineBasemap) => void
}

export const useMapViewStore = create<MapViewState>((set) => ({
  center: null,
  zoom: 13,
  basemap: storedBasemap(),
  remember: (center, zoom) => set({ center, zoom }),
  setBasemap: (basemap) => {
    try {
      globalThis.localStorage?.setItem(BASEMAP_STORAGE_KEY, basemap)
    } catch {
      // 저장이 막혀도 이번 세션 선택은 동작
    }
    set({ basemap })
  },
}))
