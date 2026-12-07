/**
 * 3D 바닥 사진을 받아 올 원천. 2D 지도와 같은 순서로 온라인 위성, 받아 둔 배경을 쓴다.
 * URL은 부르는 쪽이 2D 지도에 넘기는 것과 같은 값을 준다.
 */

export interface ImageryTiles {
  /** XYZ template with `{z}`, `{x}`, `{y}` */
  readonly url: string
  readonly maxZoom: number
}

export interface ReplayImagerySource {
  readonly templates: readonly string[]
  readonly maxZoom: number
}

/** 렌더마다 새 객체를 넘기면 3D가 매번 사진을 다시 받는다. 부르는 쪽이 값이 바뀔 때만 다시 계산한다. */
export function replayImagerySource({
  satellite,
  local,
  online,
}: {
  satellite: ImageryTiles | null
  local: ImageryTiles | null
  online: boolean
}): ReplayImagerySource | null {
  const sources = [online ? satellite : null, local].filter((tiles) => tiles !== null)
  const first = sources[0]
  if (first === undefined) return null
  return { templates: sources.map((tiles) => tiles.url), maxZoom: first.maxZoom }
}
