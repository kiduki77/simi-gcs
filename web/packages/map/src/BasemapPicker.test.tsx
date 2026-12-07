import { beforeEach, describe, expect, it } from 'vitest'
import { render, screen } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { NO_BASEMAP } from './basemap'
import { BasemapPicker } from './BasemapPicker'
import { BASEMAP_STORAGE_KEY, useMapViewStore } from './map_view_store'

beforeEach(() => {
  localStorage.clear()
  useMapViewStore.setState({ basemap: 'normal' })
})

describe('BasemapPicker', () => {
  it('기본/위성 선택을 모든 지도용 store와 브라우저에 함께 기억한다', async () => {
    render(<BasemapPicker map={null} online={NO_BASEMAP.online} />)
    const normal = screen.getByRole('button', { name: '기본 지도' })
    const satellite = screen.getByRole('button', { name: '위성 지도' })

    expect(normal).toHaveAttribute('aria-pressed', 'true')
    await userEvent.click(satellite)

    expect(satellite).toHaveAttribute('aria-pressed', 'true')
    expect(useMapViewStore.getState().basemap).toBe('satellite')
    expect(localStorage.getItem(BASEMAP_STORAGE_KEY)).toBe('satellite')
  })
})
