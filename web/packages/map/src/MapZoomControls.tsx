import { Minus, Navigation2, Plus } from 'lucide-react'
import type Map from 'ol/Map'
import { useTranslate } from '@simi/i18n'
import { cn } from '@simi/ui'
import type { BasemapConfig } from './basemap'
import { BasemapPicker } from './BasemapPicker'
import type { CreateMapOptions } from './create_map'

/**
 * 지도 우하단 확대/축소·기준 위치 복귀 버튼. Fleet·Plan 지도가 위치까지 같이 쓴다.
 * home은 createMap()에 넘긴 것과 같은 객체여야 한다(복귀 위치는 그 지도의 초기 시점).
 */
interface MapZoomControlsProps {
  /** 초기화 전이면 null */
  map: Map | null
  home: CreateMapOptions
  /** 배경 선택 카드의 미리보기 원천 */
  basemap: BasemapConfig['online']
  /** 기본 자리(오른쪽 아래)를 비켜야 할 때 위치 클래스를 덮어쓴다. */
  className?: string
  /** 지도 대신 다른 보기(3D)를 움직일 때. 기준 위치 버튼은 전체 맞추기가 된다. */
  scene?: { readonly zoomIn: () => void; readonly zoomOut: () => void; readonly fit: () => void }
}

export function MapZoomControls({ map, home, basemap, className, scene }: MapZoomControlsProps) {
  const t = useTranslate()
  const zoomBy = (delta: number) => {
    if (scene !== undefined) {
      if (delta > 0) scene.zoomIn()
      else scene.zoomOut()
      return
    }
    const view = map?.getView()
    if (view) view.animate({ zoom: (view.getZoom() ?? home.zoom) + delta, duration: 250 })
  }

  const recenter = () => {
    if (scene !== undefined) {
      scene.fit()
      return
    }
    const view = map?.getView()
    if (view) view.animate({ center: home.center, zoom: home.zoom, duration: 500 })
  }

  return (
    <div className={cn('pointer-events-auto absolute bottom-8 right-6 z-30 flex items-end gap-2', className)}>
      <BasemapPicker map={map} online={basemap} />
      <div className="flex flex-col rounded-lg border border-border bg-card p-1 text-muted-foreground shadow-xl">
        <button
          onClick={recenter}
          title={t('map.recenter')}
          className="flex h-9 w-9 items-center justify-center rounded text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
        >
          <Navigation2 size={16} />
        </button>
        <button
          onClick={() => zoomBy(1)}
          title={t('map.zoom_in')}
          className="flex h-9 w-9 items-center justify-center rounded text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
        >
          <Plus size={16} />
        </button>
        <button
          onClick={() => zoomBy(-1)}
          title={t('map.zoom_out')}
          className="flex h-9 w-9 items-center justify-center rounded text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
        >
          <Minus size={16} />
        </button>
      </div>
    </div>
  )
}
