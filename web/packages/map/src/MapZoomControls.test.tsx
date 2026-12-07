import { describe, expect, it, vi } from 'vitest'
import { render, screen } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { NO_BASEMAP } from './basemap'
import { MapZoomControls } from './MapZoomControls'

const HOME = { center: [0, 0], zoom: 12 }

describe('MapZoomControls', () => {
  it('3D 보기를 넘기면 버튼이 지도 대신 그 보기를 움직인다', async () => {
    const scene = { zoomIn: vi.fn(), zoomOut: vi.fn(), fit: vi.fn() }
    render(<MapZoomControls map={null} home={HOME} basemap={NO_BASEMAP.online} scene={scene} />)

    await userEvent.click(screen.getByTitle('확대'))
    await userEvent.click(screen.getByTitle('축소'))
    await userEvent.click(screen.getByTitle('기준 위치로'))

    expect(scene.zoomIn).toHaveBeenCalledOnce()
    expect(scene.zoomOut).toHaveBeenCalledOnce()
    expect(scene.fit).toHaveBeenCalledOnce()
  })

  it('배경 선택 카드를 함께 둔다', () => {
    render(<MapZoomControls map={null} home={HOME} basemap={NO_BASEMAP.online} />)
    expect(screen.getByRole('group', { name: '배경지도 선택' })).toBeInTheDocument()
  })
})
