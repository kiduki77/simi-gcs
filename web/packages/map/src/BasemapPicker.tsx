import { useEffect, useState } from 'react'
import { Check, Map as MapIcon, Satellite } from 'lucide-react'
import type OlMap from 'ol/Map'
import { useTranslate } from '@simi/i18n'
import { cn } from '@simi/ui'
import type { BasemapConfig, OnlineBasemap, TileSource } from './basemap'
import { fromMapCoord } from './coordinate_transform'
import { useMapViewStore } from './map_view_store'

const ICONS = { normal: MapIcon, satellite: Satellite } as const
const IDS: readonly OnlineBasemap[] = ['normal', 'satellite']

function thumbnailUrl(
  tiles: TileSource | null,
  center: readonly number[] | undefined,
  zoom: number | undefined,
): string {
  if (tiles === null || center === undefined || zoom === undefined) return ''
  const { lon, lat } = fromMapCoord([center[0] ?? 0, center[1] ?? 0])
  const z = Math.max(tiles.minZoom, Math.min(tiles.maxZoom, Math.floor(zoom)))
  const n = 2 ** z
  const safeLat = Math.max(-85.0511, Math.min(85.0511, lat))
  const latRad = (safeLat * Math.PI) / 180
  const x = Math.floor(((lon + 180) / 360) * n)
  const y = Math.floor(
    ((1 - Math.log(Math.tan(latRad) + 1 / Math.cos(latRad)) / Math.PI) / 2) * n,
  )
  return tiles.url
    .replace('{z}', String(z))
    .replace('{x}', String(x))
    .replace('{y}', String(y))
}

/** 현재 지도 위치의 실제 타일 두 장으로 일반/위성 선택을 보여 준다. */
export function BasemapPicker({ map, online }: { map: OlMap | null; online: BasemapConfig['online'] }) {
  const t = useTranslate()
  const value = useMapViewStore((s) => s.basemap)
  const setBasemap = useMapViewStore((s) => s.setBasemap)
  const [, setViewRevision] = useState(0)

  useEffect(() => {
    if (map === null) return
    const update = () => setViewRevision((revision) => revision + 1)
    map.on('moveend', update)
    return () => map.un('moveend', update)
  }, [map])

  const center = map?.getView().getCenter()
  const zoom = map?.getView().getZoom()

  return (
    <div
      role="group"
      aria-label={t('map.basemap_picker')}
      className="pointer-events-auto flex gap-1 rounded-lg border border-border bg-card p-1 shadow-xl"
    >
      {IDS.map((id) => {
        const preview = thumbnailUrl(online[id], center, zoom)
        return (
          <BasemapCard
            key={id}
            id={id}
            active={value === id}
            preview={preview}
            onSelect={setBasemap}
          />
        )
      })}
    </div>
  )
}

function BasemapCard({
  id,
  active,
  preview,
  onSelect,
}: {
  id: OnlineBasemap
  active: boolean
  preview: string
  onSelect: (id: OnlineBasemap) => void
}) {
  const t = useTranslate()
  const Icon = ICONS[id]
  const [failed, setFailed] = useState<string | null>(null)
  const label = t(id === 'normal' ? 'map.basemap_normal' : 'map.basemap_satellite')
  const showImage = preview !== '' && failed !== preview

  return (
    <button
      type="button"
      aria-pressed={active}
      aria-label={label}
      title={label}
      onClick={() => onSelect(id)}
      className={cn(
        'group flex w-16 flex-col gap-1 rounded border p-1 transition-colors',
        'focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring',
        active
          ? 'border-primary bg-primary/10 text-foreground'
          : 'border-transparent text-muted-foreground hover:bg-accent hover:text-foreground',
      )}
    >
      <span className="relative flex h-8 w-full items-center justify-center overflow-hidden rounded-sm bg-secondary">
        {showImage ? (
          <img
            src={preview}
            alt=""
            aria-hidden
            loading="lazy"
            onError={() => setFailed(preview)}
            className="h-full w-full object-cover"
          />
        ) : (
          <Icon size={16} aria-hidden />
        )}
        {active && (
          <span className="absolute right-0 top-0 flex h-4 w-4 items-center justify-center rounded-bl bg-primary text-primary-foreground">
            <Check size={11} strokeWidth={3} aria-hidden />
          </span>
        )}
      </span>
      <span className="truncate text-label font-bold leading-none">{label}</span>
    </button>
  )
}
