import { describe, expect, it } from 'vitest'
import VectorLayer from 'ol/layer/Vector'
import VectorSource from 'ol/source/Vector'
import type { TileSource } from './basemap'
import { createLocalTileLayer, createOnlineTileLayer } from './map_tile_layer'

const LOCAL: TileSource = { url: '/api/gcs/v1/basemap/tiles/{z}/{x}/{y}', minZoom: 6, maxZoom: 18 }
const SATELLITE: TileSource = { url: 'https://tiles.test/Satellite/{z}/{y}/{x}.jpeg', minZoom: 6, maxZoom: 19 }

describe('배경지도 레이어', () => {
  const plain = new VectorLayer({ source: new VectorSource() })

  it('배경은 z를 안 준 벡터 레이어보다 아래에 있다', () => {
    expect(plain.getZIndex() ?? 0).toBe(0)
    expect(createOnlineTileLayer(SATELLITE, '').getZIndex()!).toBeLessThan(0)
    expect(createLocalTileLayer(LOCAL).getZIndex()!).toBeLessThan(0)
  })

  it('온라인이 로컬보다 위다 — 선택한 테마·위성은 즉시 보이고 로컬은 실패 자리를 메운다', () => {
    expect(createOnlineTileLayer(SATELLITE, '').getZIndex()!).toBeGreaterThan(
      createLocalTileLayer(LOCAL).getZIndex()!,
    )
  })

  it('받은 URL과 배율 상한을 그대로 쓴다', () => {
    const source = createOnlineTileLayer(SATELLITE, '© tiles').getSource()!
    expect(source.getUrls()?.[0]).toBe(SATELLITE.url)
    expect(source.getTileGrid()!.getMaxZoom()).toBe(19)
  })

  it('로컬 소스의 받은 배율 하한·상한을 지킨다', () => {
    const grid = createLocalTileLayer(LOCAL).getSource()!.getTileGrid()!
    expect(grid.getMinZoom()).toBe(6)
    expect(grid.getMaxZoom()).toBe(18)
  })
})
