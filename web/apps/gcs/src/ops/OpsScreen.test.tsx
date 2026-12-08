import { useStreamStore } from '@simi/api-gcs/stream'
import { LanguageProvider } from '@simi/i18n'
import { act, fireEvent, render, screen, within } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { beforeEach, describe, expect, it } from 'vitest'
import { OpsScreen } from './OpsScreen'
import { liveVehicle, moment } from './test_vehicle'
import { clearSelection } from './vehicles/selection'
import type { Vehicle } from './vehicles/vehicle_view'

function lost(vehicle: Vehicle, sinceMs: number): Vehicle {
  return {
    ...vehicle,
    status: 'offline',
    link: { state: 'lost', since: moment(sinceMs), last_route: { link: 1, priority: 10, signed: false, autopilot_component: 1 } },
  }
}

function sendFrame(serverMs: number, vehicles: Vehicle[]) {
  act(() => useStreamStore.setState({ frame: { server_time: moment(serverMs), vehicles, alerts: [] }, heardAt: serverMs }))
}

function open(path = '/ops') {
  render(
    <LanguageProvider language="ko">
      <MemoryRouter initialEntries={[path]}>
        <OpsScreen />
      </MemoryRouter>
    </LanguageProvider>,
  )
}

beforeEach(() => {
  useStreamStore.setState({ frame: null, heardAt: null })
  clearSelection()
})

describe('operations screen', () => {
  it('shows every vehicle on the map and turns the one that stops talking gray with its age', () => {
    open()
    sendFrame(10_000, [liveVehicle(1, 10_000), liveVehicle(2, 10_000), liveVehicle(3, 10_000)])
    // jsdom gives the map no size, so OpenLayers keeps every marker hidden; the browser check sees them drawn.
    const map = screen.getByLabelText('운용 지도')
    const marker = (name: string) => within(map).getByRole('button', { name, hidden: true })
    for (const name of ['기체 1', '기체 2', '기체 3']) {
      expect(marker(name)).toBeInTheDocument()
    }

    sendFrame(18_000, [liveVehicle(1, 18_000), liveVehicle(2, 18_000), lost(liveVehicle(3, 10_000), 15_000)])
    expect(marker('기체 3, 마지막 수신 8초 전')).toBeInTheDocument()
    expect(marker('기체 1')).toBeInTheDocument()
  })

  it('opens the inspector for a picked row and closes it with Escape', () => {
    open()
    sendFrame(1_000, [liveVehicle(7, 1_000)])
    const list = screen.getByRole('region', { name: '기체 목록' })
    fireEvent.click(within(list).getByRole('button', { name: /^기체 7/ }))
    const inspector = screen.getByRole('complementary', { name: '기체 인스펙터' })
    expect(inspector).toHaveTextContent('LOITER')

    fireEvent.click(within(inspector).getByRole('tab', { name: '지상' }))
    expect(within(inspector).getByRole('link', { name: '기체 관리에서 열기' })).toHaveAttribute('href', '/vehicles/7')

    fireEvent.keyDown(window, { key: 'Escape' })
    expect(screen.queryByRole('complementary', { name: '기체 인스펙터' })).toBeNull()
  })

  it('opens with the vehicle named by ?focus picked', () => {
    open('/ops?focus=2')
    sendFrame(1_000, [liveVehicle(1, 1_000), liveVehicle(2, 1_000)])
    expect(screen.getByRole('complementary', { name: '기체 인스펙터' })).toHaveTextContent('기체 2')
  })

  it('says so when the GCS hears no vehicle', () => {
    open()
    sendFrame(1_000, [])
    expect(screen.getByText(/GCS가 듣고 있는 기체가 없습니다/)).toBeInTheDocument()
  })
})
