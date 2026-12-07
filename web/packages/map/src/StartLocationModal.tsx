/**
 * 시작 위치 고르기. 지도를 열었을 때 처음 보여 줄 위치를 지도에서 찍는다.
 * 좌표 입력칸은 다른 지도에서 읽어 옮겨 적다가 부호·자릿수가 틀리기 쉬워서 찍은 위치를 값으로 쓴다.
 */
import { useCallback, useRef, useState } from 'react'
import { MapPin, Trash2 } from 'lucide-react'
import type OlMap from 'ol/Map'
import Feature from 'ol/Feature'
import Point from 'ol/geom/Point'
import VectorLayer from 'ol/layer/Vector'
import VectorSource from 'ol/source/Vector'
import { Circle, Fill, Stroke, Style } from 'ol/style'
import { useTranslate } from '@simi/i18n'
import {
  Button,
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@simi/ui'
import type { BasemapConfig } from './basemap'
import { createMap } from './create_map'
import { fromMapCoord, toMapCoord, type LatLon } from './coordinate_transform'
import { useBasemapLayer } from './use_basemap_layer'
import { useMapViewStore } from './map_view_store'

/** 찍은 위치로 열 때의 배율(시험장 하나가 들어오는 정도) */
const PICKED_ZOOM = 15

/** 아무것도 모를 때의 시야. 어느 나라도 아닌 위치에서 시작한다(한국을 적으면 기본 시작 위치를 안 두기로 한 결정과 어긋남). */
const UNKNOWN_VIEW = { center: toMapCoord(0, 0), zoom: 2 }

/** 찍은 위치의 핀. 밝은/어두운 배경 모두에서 보이게 테두리를 준다. */
const PIN_STYLE = new Style({
  image: new Circle({
    radius: 7,
    fill: new Fill({ color: 'rgba(239, 68, 68, 0.9)' }),
    stroke: new Stroke({ color: '#ffffff', width: 2 }),
  }),
})

/** 소수점 6자리(약 0.1 m). 지도에서 찍어 얻는 정밀도 한계. */
function formatCoordinate(location: LatLon): string {
  return `${location.lat.toFixed(6)}, ${location.lon.toFixed(6)}`
}

interface StartLocationModalProps {
  isOpen: boolean
  onClose: () => void
  /** 현재 저장된 위치. 없으면 미설정. */
  current: LatLon | null
  /** null이면 미설정으로 되돌린다. */
  onApply: (location: LatLon | null) => Promise<void>
  basemap: BasemapConfig
}

export function StartLocationModal({
  isOpen,
  onClose,
  current,
  onApply,
  basemap,
}: StartLocationModalProps) {
  const t = useTranslate()
  const [map, setMap] = useState<OlMap | null>(null)
  const [picked, setPicked] = useState<LatLon | null>(current)
  const [saving, setSaving] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const lastView = useMapViewStore((s) => s.center)
  const lastZoom = useMapViewStore((s) => s.zoom)

  useBasemapLayer(map, basemap)

  // 열 때 한 번만 읽는다(지도를 끌 때마다 읽으면 useBasemapLayer가 갱신하는 시점을 따라 지도가 계속 다시 만들어짐)
  const openViewRef = useRef({ current, lastView, lastZoom })
  const pinSourceRef = useRef<VectorSource | null>(null)

  /** 지도는 element가 붙는 순간 만든다(useEffect면 Radix Portal 지연으로 ref가 비어 지도가 안 생김, MapDownloadModal과 같은 이유). */
  const attachMap = useCallback((element: HTMLDivElement | null) => {
    if (element === null) {
      pinSourceRef.current = null
      setMap(null)
      return
    }
    const { current: saved, lastView: remembered, lastZoom: rememberedZoom } = openViewRef.current
    const view =
      saved !== null
        ? { center: toMapCoord(saved.lat, saved.lon), zoom: PICKED_ZOOM }
        : remembered !== null
          ? { center: remembered, zoom: rememberedZoom }
          : UNKNOWN_VIEW

    const created = createMap(element, view)
    const source = new VectorSource()
    if (saved !== null) {
      source.addFeature(new Feature(new Point(toMapCoord(saved.lat, saved.lon))))
    }
    created.addLayer(new VectorLayer({ source, style: PIN_STYLE }))
    pinSourceRef.current = source

    // OL click은 드래그가 아닌 클릭에만 발생하므로 지도를 끌어도 핀이 옮겨지지 않는다.
    created.on('click', (event) => {
      const [x, y] = event.coordinate
      if (x === undefined || y === undefined) return
      const { lat, lon } = fromMapCoord([x, y])
      source.clear()
      source.addFeature(new Feature(new Point([x, y])))
      setPicked({ lat, lon })
      setError(null)
    })

    setMap(created)
  }, [])

  const save = async (location: LatLon | null) => {
    setSaving(true)
    setError(null)
    try {
      await onApply(location)
      onClose()
    } catch (reason: unknown) {
      // fail closed. 저장 실패 시 창을 닫지 않는다(닫으면 저장된 줄 알고 나가 다음 로그인에 옛 위치로 열림)
      setError(reason instanceof Error ? reason.message : t('map.start_location_failed'))
    } finally {
      setSaving(false)
    }
  }

  return (
    <Dialog open={isOpen} onOpenChange={(open) => !open && onClose()}>
      <DialogContent className="max-w-3xl">
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            <MapPin size={16} className="text-primary" /> {t('map.start_location_title')}
          </DialogTitle>
          <DialogDescription>{t('map.start_location_hint')}</DialogDescription>
        </DialogHeader>

        <div
          ref={attachMap}
          data-testid="start-location-map"
          className="h-[420px] w-full rounded-md border border-border bg-secondary"
        />

        <div className="flex items-center gap-2 text-caption">
          <span className="text-muted-foreground uppercase tracking-wider font-bold">
            {t('map.start_location_picked')}
          </span>
          <span className="font-mono text-foreground">
            {picked === null ? t('map.start_location_none') : formatCoordinate(picked)}
          </span>
        </div>

        {error !== null && <p className="text-note font-bold text-destructive">{error}</p>}

        <DialogFooter className="gap-2">
          {/* 지우기는 저장된 값이 있을 때만 의미가 있다. */}
          {current !== null && (
            <Button
              variant="ghost"
              disabled={saving}
              onClick={() => void save(null)}
              className="mr-auto text-destructive"
            >
              <Trash2 size={14} /> {t('map.start_location_clear')}
            </Button>
          )}
          <Button variant="outline" disabled={saving} onClick={onClose}>
            {t('map.start_location_cancel')}
          </Button>
          <Button disabled={saving || picked === null} onClick={() => void save(picked)}>
            {t('map.start_location_apply')}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
