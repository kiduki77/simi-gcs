/**
 * 어떤 겹을 까는지 검증한다. 잘못 배선되면 사무실에선 증상이 없다가 현장에서 백지가 된다.
 */
import { afterEach, describe, expect, it, vi } from 'vitest'
import { act, renderHook } from '@testing-library/react'
import type BaseLayer from 'ol/layer/Base'
import type TileLayer from 'ol/layer/Tile'
import type OlMap from 'ol/Map'
import type XYZ from 'ol/source/XYZ'
import type { BasemapConfig } from './basemap'
import { useBasemapLayer } from './use_basemap_layer'
import { useMapViewStore } from './map_view_store'

const CONFIG: BasemapConfig = {
  online: {
    normal: { url: 'https://tiles.test/Base/{z}/{y}/{x}.png', minZoom: 6, maxZoom: 19 },
    satellite: { url: 'https://tiles.test/Satellite/{z}/{y}/{x}.jpeg', minZoom: 6, maxZoom: 19 },
  },
  attribution: '© tiles',
  local: {
    kind: 'ready',
    tiles: { url: '/api/gcs/v1/basemap/tiles/{z}/{x}/{y}', minZoom: 16, maxZoom: 18 },
    regions: [],
  },
}

function fakeMap() {
  const layers: BaseLayer[] = []
  const map = {
    addLayer: (layer: BaseLayer) => layers.push(layer),
    removeLayer: (layer: BaseLayer) => layers.splice(layers.indexOf(layer), 1),
    on: () => {},
    un: () => {},
    getSize: () => [800, 600],
    getView: () => ({
      calculateExtent: () => [0, 0, 1, 1],
      getCenter: () => [0, 0],
      getZoom: () => 16,
    }),
  } as unknown as OlMap
  return { map, layers }
}

function urls(layers: readonly BaseLayer[]): string[] {
  return layers.map((layer) => (layer as TileLayer<XYZ>).getSource()?.getUrls()?.[0] ?? '')
}

describe('배경지도 겹', () => {
  afterEach(() => {
    useMapViewStore.setState({ basemap: 'normal' })
    vi.unstubAllGlobals()
  })

  it('온라인 위에 받아 둔 겹을 깐다', () => {
    const { map, layers } = fakeMap()
    renderHook(() => useBasemapLayer(map, CONFIG))
    expect(urls(layers).sort()).toEqual(
      [CONFIG.online.normal!.url, '/api/gcs/v1/basemap/tiles/{z}/{x}/{y}'].sort(),
    )
  })

  it('받아 둔 것이 없으면 온라인만 남는다', () => {
    const { map, layers } = fakeMap()
    renderHook(() => useBasemapLayer(map, { ...CONFIG, local: { kind: 'none' } }))
    expect(urls(layers)).toEqual([CONFIG.online.normal!.url])
  })

  it('인터넷이 없으면 받아 둔 겹만 깐다', () => {
    vi.stubGlobal('navigator', { onLine: false })
    const { map, layers } = fakeMap()
    const { result } = renderHook(() => useBasemapLayer(map, CONFIG))
    expect(result.current.online).toBe(false)
    expect(urls(layers)).toEqual(['/api/gcs/v1/basemap/tiles/{z}/{x}/{y}'])
  })

  it('위성으로 바꾸면 온라인 겹을 위성 원천으로 갈아 낀다', () => {
    const { map, layers } = fakeMap()
    renderHook(() => useBasemapLayer(map, { ...CONFIG, local: { kind: 'none' } }))
    act(() => useMapViewStore.getState().setBasemap('satellite'))
    expect(urls(layers)).toEqual([CONFIG.online.satellite!.url])
  })
})
