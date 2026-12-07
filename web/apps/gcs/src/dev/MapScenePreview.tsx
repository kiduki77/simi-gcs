import { useCallback, useEffect, useRef, useState } from 'react'
import { useTranslate } from '@simi/i18n'
import {
  createMap,
  MapAnchoredOverlay,
  MapZoomControls,
  NO_BASEMAP,
  toMapCoord,
  useBasemapLayer,
  type CreateMapOptions,
} from '@simi/map'
import { buildGround, createStage, groundBoundsAround, isDarkTheme } from '@simi/scene3d'

type OlMap = ReturnType<typeof createMap>

const ORIGIN = { lat: 37.5665, lon: 126.978 }
const HOME: CreateMapOptions = { center: toMapCoord(ORIGIN.lat, ORIGIN.lon), zoom: 13 }

/** An empty map beside an empty 3D scene, so the two packages are seen drawing before any screen uses them. */
export function MapScenePreview() {
  const t = useTranslate()
  return (
    <div className="grid h-full grid-cols-2 gap-px bg-border">
      <section aria-label={t('dev.map_scene.map')} className="relative min-h-0 bg-background">
        <MapPane />
      </section>
      <section aria-label={t('dev.map_scene.scene')} className="relative min-h-0 bg-background">
        <ScenePane />
      </section>
    </div>
  )
}

function MapPane() {
  const t = useTranslate()
  const [map, setMap] = useState<OlMap | null>(null)
  const mapRef = useRef<OlMap | null>(null)

  const attach = useCallback((element: HTMLDivElement | null) => {
    mapRef.current?.setTarget(undefined)
    mapRef.current = element === null ? null : createMap(element, HOME)
    setMap(mapRef.current)
  }, [])

  useBasemapLayer(map, NO_BASEMAP)

  return (
    <>
      <div ref={attach} data-testid="preview-map" className="h-full w-full bg-secondary" />
      <MapAnchoredOverlay map={map} lat={ORIGIN.lat} lon={ORIGIN.lon}>
        <span className="rounded-md bg-card px-2 py-1 text-note font-bold text-card-foreground shadow">
          {t('dev.map_scene.map')}
        </span>
      </MapAnchoredOverlay>
      <MapZoomControls map={map} home={HOME} basemap={NO_BASEMAP.online} />
    </>
  )
}

function ScenePane() {
  const hostRef = useRef<HTMLDivElement | null>(null)

  useEffect(() => {
    const host = hostRef.current
    if (host === null) return
    const stage = createStage(host)
    const ground = buildGround({
      origin: ORIGIN,
      terrain: null,
      flatBounds: groundBoundsAround([ORIGIN]),
      imagery: null,
      dark: isDarkTheme(),
      anisotropy: stage.renderer.capabilities.getMaxAnisotropy(),
    })
    stage.scene.add(ground.group)
    const stopTheme = stage.onTheme(ground.setTheme)
    const { min, max } = ground.extent
    stage.frame(min.clone().lerp(max, 0.5), min.distanceTo(max) / 2)
    return () => {
      stopTheme()
      stage.dispose()
    }
  }, [])

  return <div ref={hostRef} data-testid="preview-scene" className="h-full w-full" />
}
