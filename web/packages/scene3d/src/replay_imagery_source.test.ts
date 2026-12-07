/**
 * 3D 바닥 사진 원천: 2D 지도와 같은 순서(온라인 위성, 받아 둔 배경).
 */
import { describe, expect, it } from 'vitest'
import { replayImagerySource } from './replay_imagery_source'

const LOCAL = { url: '/api/gcs/v1/basemap/tiles/{z}/{x}/{y}.png', maxZoom: 17 }
const SATELLITE = { url: 'https://sat/{z}/{y}/{x}.jpeg', maxZoom: 19 }

describe('replayImagerySource', () => {
  it('온라인이면 위성이 먼저고 배율 상한도 위성의 것이다', () => {
    expect(replayImagerySource({ satellite: SATELLITE, local: LOCAL, online: true })).toEqual({
      templates: [SATELLITE.url, LOCAL.url],
      maxZoom: 19,
    })
  })

  it('오프라인이면 받아 둔 배경만, 그 상한으로', () => {
    expect(replayImagerySource({ satellite: SATELLITE, local: LOCAL, online: false })).toEqual({
      templates: [LOCAL.url],
      maxZoom: 17,
    })
  })

  it('받아 둔 배경이 없고 오프라인이면 사진이 없다', () => {
    expect(replayImagerySource({ satellite: SATELLITE, local: null, online: false })).toBeNull()
  })
})
