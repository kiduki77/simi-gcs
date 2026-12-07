/**
 * 지도 좌표에 붙는 조각의 위치는 OL이 정하므로 픽셀 대신 구조를 검증한다.
 * Overlay가 한 번만 붙는지, 좌표가 바뀌어도 유지되는지, 사라질 때 제거되는지.
 */
import { describe, expect, it } from 'vitest'
import { render } from '@testing-library/react'
import type OlMap from 'ol/Map'
import type Overlay from 'ol/Overlay'
import { toMapCoord } from './coordinate_transform'
import { MapAnchoredOverlay } from './MapAnchoredOverlay'

function fakeMap() {
  const added: Overlay[] = []
  const removed: Overlay[] = []
  const map = {
    addOverlay: (overlay: Overlay) => added.push(overlay),
    removeOverlay: (overlay: Overlay) => removed.push(overlay),
  } as unknown as OlMap
  return { map, added, removed }
}

describe('MapAnchoredOverlay', () => {
  it('자리를 OL에 맡긴다 — 그 좌표를 Overlay에 꽂는다', () => {
    const { map, added } = fakeMap()

    render(
      <MapAnchoredOverlay map={map} lat={37.4} lon={127.1}>
        <span>12건</span>
      </MapAnchoredOverlay>,
    )

    expect(added).toHaveLength(1)
    expect(added[0]?.getPosition()).toEqual(toMapCoord(37.4, 127.1))
  })

  it('안쪽은 껍데기에 portal로 그린다 — 껍데기는 React가 만든 노드가 아니다', () => {
    const { map, added } = fakeMap()

    render(
      <MapAnchoredOverlay map={map} lat={37.4} lon={127.1}>
        <span data-testid="chip">12건</span>
      </MapAnchoredOverlay>,
    )

    const host = added[0]?.getElement()
    expect(host?.querySelector('[data-testid="chip"]')).not.toBeNull()
    // OL이 껍데기를 자기 컨테이너로 옮긴다(React 노드면 removeChild NotFoundError 원인, overlay_host 참고)
    expect(host?.parentElement?.className).toContain('ol-overlay-container')
  })

  it('좌표가 바뀌어도 Overlay를 다시 만들지 않는다 — 다시 만들면 안쪽이 통째로 다시 마운트된다', () => {
    const { map, added, removed } = fakeMap()

    const { rerender } = render(
      <MapAnchoredOverlay map={map} lat={37.4} lon={127.1}>
        <span>12건</span>
      </MapAnchoredOverlay>,
    )
    rerender(
      <MapAnchoredOverlay map={map} lat={36.0} lon={128.0}>
        <span>12건</span>
      </MapAnchoredOverlay>,
    )

    expect(added).toHaveLength(1)
    expect(removed).toHaveLength(0)
    expect(added[0]?.getPosition()).toEqual(toMapCoord(36.0, 128.0))
  })

  it('밀어내는 거리가 바뀌어도 다시 만들지 않는다 — 겹친 표식은 배율마다 다시 벌린다', () => {
    const { map, added, removed } = fakeMap()

    const { rerender } = render(
      <MapAnchoredOverlay map={map} lat={37.4} lon={127.1} offsetX={0} offsetY={0}>
        <span>표식</span>
      </MapAnchoredOverlay>,
    )
    rerender(
      <MapAnchoredOverlay map={map} lat={37.4} lon={127.1} offsetX={12} offsetY={-40}>
        <span>표식</span>
      </MapAnchoredOverlay>,
    )

    expect(added).toHaveLength(1)
    expect(removed).toHaveLength(0)
    expect(added[0]?.getOffset()).toEqual([12, -40])
  })

  it('통과형 조각 위에서도 지도를 끌 수 있다 — 포인터를 받는 **컨테이너**를 끈다', () => {
    const { map, added } = fakeMap()

    render(
      <MapAnchoredOverlay map={map} lat={37.4} lon={127.1}>
        <span>12건</span>
      </MapAnchoredOverlay>,
    )

    expect(added[0]?.getElement()?.parentElement?.style.pointerEvents).toBe('none')
  })

  it('눌리는 조각은 포인터를 받는다', () => {
    const { map, added } = fakeMap()

    render(
      <MapAnchoredOverlay map={map} lat={37.4} lon={127.1} interactive>
        <button type="button">닫기</button>
      </MapAnchoredOverlay>,
    )

    expect(added[0]?.getElement()?.parentElement?.style.pointerEvents).toBe('auto')
  })

  it('사라지면 지도에서 거둔다 — 남기면 지운 조각이 지도 위에 계속 떠 있다', () => {
    const { map, added, removed } = fakeMap()

    const { unmount } = render(
      <MapAnchoredOverlay map={map} lat={37.4} lon={127.1}>
        <span>12건</span>
      </MapAnchoredOverlay>,
    )
    unmount()

    expect(removed).toEqual(added)
  })

  it('지도가 아직 없으면 아무 데도 붙이지 않는다', () => {
    render(
      <MapAnchoredOverlay map={null} lat={37.4} lon={127.1}>
        <span data-testid="chip">12건</span>
      </MapAnchoredOverlay>,
    )

    expect(document.querySelector('[data-testid="chip"]')).toBeNull()
  })
})
