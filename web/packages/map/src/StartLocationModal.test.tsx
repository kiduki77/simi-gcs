/**
 * 찍은 위치가 저장되는 위치와 같은지, 저장 실패 시 창이 닫히지 않는지 검증한다.
 * 실패하고도 닫히면 저장된 줄 알고 나가 다음 로그인에 지도가 옛 위치로 열린다.
 */
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { act, render, screen } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import type OlMap from 'ol/Map'
import { StartLocationModal } from './StartLocationModal'
import { NO_BASEMAP } from './basemap'
import { toMapCoord } from './coordinate_transform'

/** 이 창이 지도에 건 click 핸들러. 테스트가 직접 호출한다. */
let clickHandler: ((event: { coordinate: number[] }) => void) | null = null

// jsdom has no canvas, so OL cannot render or turn a pointer into a map click; the test calls the click handler itself.
vi.mock('./create_map', () => ({
  createMap: () => {
    const map = {
      addLayer: () => {},
      removeLayer: () => {},
      on: (type: string, handler: (event: { coordinate: number[] }) => void) => {
        if (type === 'click') clickHandler = handler
      },
      un: () => {},
      setTarget: () => {},
      getSize: () => [800, 600],
      getView: () => ({
        setCenter: () => {},
        calculateExtent: () => [0, 0, 1, 1],
        getCenter: () => [0, 0],
        getZoom: () => 15,
      }),
    } as unknown as OlMap
    return map
  },
}))

const GOHEUNG = { lat: 34.611195, lon: 127.205936 }

function clickMapAt(lat: number, lon: number) {
  const [x, y] = toMapCoord(lat, lon)
  act(() => {
    clickHandler?.({ coordinate: [x, y] })
  })
}

beforeEach(() => {
  clickHandler = null
})

describe('StartLocationModal', () => {
  it('찍기 전에는 적용할 것이 없다', () => {
    render(
      <StartLocationModal isOpen onClose={vi.fn()} current={null} onApply={vi.fn()} basemap={NO_BASEMAP} />,
    )

    expect(screen.getByText('안 정함')).toBeInTheDocument()
    expect(screen.getByRole('button', { name: '적용' })).toBeDisabled()
    // 미설정 계정에서 지우기는 아무 일도 안 하는 버튼이 된다.
    expect(screen.queryByRole('button', { name: /지우기/ })).not.toBeInTheDocument()
  })

  it('지도에서 찍은 자리를 그대로 저장한다', async () => {
    const onApply = vi.fn().mockResolvedValue(undefined)
    const onClose = vi.fn()
    render(
      <StartLocationModal isOpen onClose={onClose} current={null} onApply={onApply} basemap={NO_BASEMAP} />,
    )

    clickMapAt(GOHEUNG.lat, GOHEUNG.lon)

    // 누르기 전에 좌표로 확인된다(찍은 것과 저장될 것이 같다는 근거)
    expect(screen.getByText('34.611195, 127.205936')).toBeInTheDocument()

    await userEvent.click(screen.getByRole('button', { name: '적용' }))

    const [saved] = onApply.mock.calls[0] as [{ lat: number; lon: number }]
    expect(saved.lat).toBeCloseTo(GOHEUNG.lat, 6)
    expect(saved.lon).toBeCloseTo(GOHEUNG.lon, 6)
    expect(onClose).toHaveBeenCalled()
  })

  it('저장에 실패하면 창을 닫지 않고 사유를 적는다', async () => {
    const onApply = vi.fn().mockRejectedValue(new Error('저장소에 연결할 수 없습니다'))
    const onClose = vi.fn()
    render(
      <StartLocationModal isOpen onClose={onClose} current={null} onApply={onApply} basemap={NO_BASEMAP} />,
    )

    clickMapAt(GOHEUNG.lat, GOHEUNG.lon)
    await userEvent.click(screen.getByRole('button', { name: '적용' }))

    expect(screen.getByText('저장소에 연결할 수 없습니다')).toBeInTheDocument()
    expect(onClose).not.toHaveBeenCalled()
  })

  it('정해 둔 계정은 지울 수 있고, 지우기는 null을 보낸다', async () => {
    const onApply = vi.fn().mockResolvedValue(undefined)
    render(
      <StartLocationModal isOpen onClose={vi.fn()} current={GOHEUNG} onApply={onApply} basemap={NO_BASEMAP} />,
    )

    // 열자마자 현재 값이 찍혀 있다(어디로 정해졌는지 확인하려고 여는 경우)
    expect(screen.getByText('34.611195, 127.205936')).toBeInTheDocument()

    await userEvent.click(screen.getByRole('button', { name: /지우기/ }))

    expect(onApply).toHaveBeenCalledWith(null)
  })
})
