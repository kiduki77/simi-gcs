/**
 * 지도 좌표에 붙는 React 조각. 지도를 끄는 동안에도 따라간다.
 * 픽셀을 재서 absolute로 놓으면 moveend에서만 갱신돼 끄는 동안 화면에 고정되므로 OL Overlay에 맡긴다.
 */
import { useEffect, useRef, useState } from 'react'
import { createPortal } from 'react-dom'
import type OlMap from 'ol/Map'
import Overlay, { type Positioning } from 'ol/Overlay'
import { toMapCoord } from './coordinate_transform'

export interface MapAnchoredOverlayProps {
  /** 지도가 아직 없으면 null. 그때는 붙이지 않는다. */
  map: OlMap | null
  lat: number
  lon: number
  /** 조각의 어느 지점이 좌표에 오는지. 기본은 가운데. */
  positioning?: Positioning
  /** 좌표에서 밀어내는 거리(px). 가리키는 대상을 덮지 않게 한다. */
  offsetX?: number
  offsetY?: number
  /** true면 포인터를 받고 안쪽 드래그가 지도로 새지 않는다. false면 통과(그 위에서도 지도를 끌 수 있음). */
  interactive?: boolean
  children: React.ReactNode
}

export function MapAnchoredOverlay({
  map,
  lat,
  lon,
  positioning = 'center-center',
  offsetX = 0,
  offsetY = 0,
  interactive = false,
  children,
}: MapAnchoredOverlayProps) {
  const hostRef = useRef<HTMLDivElement | null>(null)
  if (hostRef.current === null) hostRef.current = document.createElement('div')
  const host = hostRef.current
  const [overlay, setOverlay] = useState<Overlay | null>(null)

  useEffect(() => {
    if (map === null) return
    const created = new Overlay({ element: host, positioning, stopEvent: interactive })
    // 포인터는 껍데기가 아니라 OL이 껍데기를 담은 컨테이너가 받는다.
    // 껍데기만 꺼 두면 컨테이너가 받아 조각 위에서 지도가 안 끌린다. 컨테이너는 setElement가 붙인 부모.
    const container = host.parentElement
    if (container !== null) container.style.pointerEvents = interactive ? 'auto' : 'none'
    map.addOverlay(created)
    setOverlay(created)
    return () => {
      map.removeOverlay(created)
      setOverlay(null)
    }
  }, [map, host, positioning, interactive])

  // 위치는 따로 설정한다. 좌표가 바뀔 때마다 Overlay를 다시 만들면 안쪽이 다시 마운트돼
  // 열어 둔 확인 창이나 입력 중인 값이 사라진다.
  useEffect(() => {
    overlay?.setPosition(toMapCoord(lat, lon))
  }, [overlay, lat, lon])

  // 오프셋도 같은 이유로 따로 설정한다(겹친 표식을 벌리는 거리가 배율마다 바뀌어, 다시 만들면 연출이 처음부터 돈다)
  useEffect(() => {
    overlay?.setOffset([offsetX, offsetY])
  }, [overlay, offsetX, offsetY])

  return createPortal(children, host)
}
