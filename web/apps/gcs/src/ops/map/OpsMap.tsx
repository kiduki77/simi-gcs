import {
  createMap,
  MapAnchoredOverlay,
  MapZoomControls,
  NO_BASEMAP,
  toMapCoord,
  useBasemapLayer,
  useMapViewStore,
  type CreateMapOptions,
} from '@simi/map'
import { useTranslate } from '@simi/i18n'
import { cn } from '@simi/ui'
import Feature from 'ol/Feature'
import LineString from 'ol/geom/LineString'
import VectorLayer from 'ol/layer/Vector'
import VectorSource from 'ol/source/Vector'
import Stroke from 'ol/style/Stroke'
import Style from 'ol/style/Style'
import { Navigation } from 'lucide-react'
import { useCallback, useEffect, useRef, useState } from 'react'
import { useOpsView } from '../ops_view'
import { LOST_COLOR } from '../vehicles/colors'
import { pick, useSelection } from '../vehicles/selection'
import { connectionOf, type Moment, type Vehicle } from '../vehicles/vehicle_view'

type OlMap = ReturnType<typeof createMap>

/** Where the map opens before any view was remembered and before any vehicle reported a position. */
const FALLBACK: CreateMapOptions = { center: toMapCoord(37.5665, 126.978), zoom: 13 }
const SHOW_ZOOM = 17

/** The board of the operations screen: every vehicle with a known position, its tail, and lost vehicles in gray. */
export function OpsMap({ vehicles, serverTime }: { vehicles: readonly Vehicle[]; serverTime: Moment }) {
  const t = useTranslate()
  const [map, setMap] = useState<OlMap | null>(null)
  const mapRef = useRef<OlMap | null>(null)
  const remembered = useRef(useMapViewStore.getState().center !== null)

  const attach = useCallback((element: HTMLDivElement | null) => {
    mapRef.current?.setTarget(undefined)
    if (element === null) {
      mapRef.current = null
    } else {
      const { center, zoom } = useMapViewStore.getState()
      mapRef.current = createMap(element, center === null ? FALLBACK : { center, zoom })
    }
    setMap(mapRef.current)
  }, [])

  useBasemapLayer(map, NO_BASEMAP)
  useTrailLayer(map, vehicles, serverTime)

  // Without a remembered view, open on the first vehicle that reports a position (spec OPS-25).
  const firstPosition = vehicles.find((vehicle) => vehicle.position.state !== 'unknown')?.position
  useEffect(() => {
    if (map === null || remembered.current || firstPosition === undefined || firstPosition.state === 'unknown') return
    remembered.current = true
    map.getView().setCenter(toMapCoord(firstPosition.value.lat_deg, firstPosition.value.lon_deg))
  }, [map, firstPosition])

  const show = useSelection((state) => state.show)
  const shown = vehicles.find((vehicle) => vehicle.sysid === show?.sysid)?.position
  const shownAt = shown === undefined || shown.state === 'unknown' ? null : shown.value
  // Each request moves the map once; the vehicle flying on afterwards must not drag the view along.
  const handled = useRef<number | null>(null)
  useEffect(() => {
    if (map === null || show === null || shownAt === null || handled.current === show.seq) return
    handled.current = show.seq
    remembered.current = true
    const view = map.getView()
    view.animate({
      center: toMapCoord(shownAt.lat_deg, shownAt.lon_deg),
      zoom: Math.max(view.getZoom() ?? SHOW_ZOOM, SHOW_ZOOM),
      duration: 300,
    })
  }, [map, show, shownAt])

  return (
    <>
      <div ref={attach} data-testid="ops-map" aria-label={t('ops.map.label')} className="h-full w-full bg-secondary" />
      {vehicles.map((vehicle) => (
        <VehicleMarker key={vehicle.sysid} map={map} vehicle={vehicle} serverTime={serverTime} />
      ))}
      <MapZoomControls map={map} home={FALLBACK} basemap={NO_BASEMAP.online} />
    </>
  )
}

function VehicleMarker({ map, vehicle, serverTime }: { map: OlMap | null; vehicle: Vehicle; serverTime: Moment }) {
  const t = useTranslate()
  const color = useOpsView((state) => state.colors.get(vehicle.sysid))
  const selected = useSelection((state) => state.selected.includes(vehicle.sysid))
  const { position, heading } = vehicle
  if (position.state === 'unknown') return null
  const connection = connectionOf(vehicle, serverTime)
  const lost = connection.kind !== 'live'
  const fill = lost ? LOST_COLOR : (color ?? LOST_COLOR)
  const name = t('ops.vehicle.name', { sysid: vehicle.sysid })
  const age =
    connection.kind === 'lost'
      ? connection.heardAgoS === null
        ? t('ops.link.lost')
        : t('ops.link.lost_ago', { n: connection.heardAgoS })
      : null
  return (
    <MapAnchoredOverlay map={map} lat={position.value.lat_deg} lon={position.value.lon_deg} interactive>
      <button
        type="button"
        aria-label={age === null ? name : `${name}, ${age}`}
        aria-pressed={selected}
        onClick={(event) => pick(vehicle.sysid, event.shiftKey)}
        className="relative flex flex-col items-center"
      >
        <span
          className={cn(
            'flex size-8 items-center justify-center rounded-full border-2 text-white shadow-md',
            selected ? 'border-foreground ring-2 ring-primary' : 'border-white',
            // A stale position is the last known place, drawn faded and dashed; the vehicle is not gray unless lost.
            position.state === 'stale' && !lost && 'border-dashed opacity-60',
          )}
          style={{ backgroundColor: fill }}
        >
          {heading.state === 'unknown' ? (
            <span aria-hidden className="size-2.5 rounded-full bg-white" />
          ) : (
            <Navigation
              aria-hidden
              size={16}
              fill="currentColor"
              className={cn(heading.state === 'stale' && 'opacity-60')}
              style={{ transform: `rotate(${heading.value.deg}deg)` }}
            />
          )}
        </span>
        <span
          className={cn(
            'absolute top-full mt-1 whitespace-nowrap rounded bg-card/90 px-1.5 py-0.5 text-caption font-bold shadow',
            lost ? 'text-muted-foreground' : 'text-card-foreground',
          )}
        >
          {name}
          {age !== null && <span className="ml-1 text-alarm">{age}</span>}
        </span>
      </button>
    </MapAnchoredOverlay>
  )
}

/** Draws every tail as one line in the vehicle's color, gray once the vehicle is lost. */
function useTrailLayer(map: OlMap | null, vehicles: readonly Vehicle[], serverTime: Moment) {
  const trails = useOpsView((state) => state.trails)
  const colors = useOpsView((state) => state.colors)
  const [source] = useState(() => new VectorSource())

  useEffect(() => {
    if (map === null) return
    const layer = new VectorLayer({ source, zIndex: 10 })
    map.addLayer(layer)
    return () => {
      map.removeLayer(layer)
    }
  }, [map, source])

  useEffect(() => {
    const features = vehicles.flatMap((vehicle) => {
      const points = trails.get(vehicle.sysid) ?? []
      if (points.length < 2) return []
      const lost = connectionOf(vehicle, serverTime).kind !== 'live'
      const feature = new Feature(new LineString(points.map((point) => toMapCoord(point.lat, point.lon))))
      feature.setStyle(
        new Style({
          stroke: new Stroke({
            color: lost ? LOST_COLOR : (colors.get(vehicle.sysid) ?? LOST_COLOR),
            width: 2,
            lineDash: lost ? [6, 6] : undefined,
          }),
        }),
      )
      return [feature]
    })
    source.clear()
    source.addFeatures(features)
  }, [source, trails, colors, vehicles, serverTime])
}
