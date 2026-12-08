import { LanguageProvider } from '@simi/i18n'
import { render, screen, within } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { liveVehicle, moment } from '../test_vehicle'
import { Inspector } from './Inspector'
import { VehicleList } from './VehicleList'
import type { Vehicle } from './vehicle_view'

function showList(vehicles: Vehicle[], serverMs: number) {
  render(
    <LanguageProvider language="ko">
      <MemoryRouter>
        <VehicleList vehicles={vehicles} serverTime={moment(serverMs)} />
      </MemoryRouter>
    </LanguageProvider>,
  )
}

function row(name: string): HTMLElement {
  return screen.getByRole('button', { name: new RegExp(`^${name}`) })
}

afterEach(() => {
  vi.useRealTimers()
})

describe('stale_badge_from_snapshot_only', () => {
  it('draws a field stale only when the snapshot says stale, however old its time looks to the browser', () => {
    // The browser clock is a day past every observation; the server still calls these fields fresh.
    vi.useFakeTimers({ now: Date.now() + 86_400_000 })
    const fresh = liveVehicle(1, 1_000)
    const at = moment(60_000)
    const staleAltitude = liveVehicle(2, 60_000, {
      altitude: { state: 'stale', at, value: { above_home_m: 12.5 } },
    })
    showList([fresh, staleAltitude], 60_000)

    expect(row('기체 1')).toHaveTextContent('0.2 m')
    expect(within(row('기체 1')).queryByText('오래된 값')).toBeNull()

    const altitude = within(row('기체 2')).getByText('12.5 m')
    expect(altitude).toHaveTextContent('오래된 값')
    expect(within(row('기체 2')).getAllByText('오래된 값')).toHaveLength(1)
  })

  it('draws an unknown field as unknown, never as a value', () => {
    const vehicle = liveVehicle(3, 5_000, { battery: { state: 'unknown' }, gps: { state: 'unknown' } })
    showList([vehicle], 5_000)
    expect(within(row('기체 3')).getAllByText('모름')).toHaveLength(2)
    expect(row('기체 3')).not.toHaveTextContent('87%')
  })

  it('names a lost vehicle with the seconds since it was last heard, on server time', () => {
    const vehicle = liveVehicle(4, 10_000, {
      status: 'offline',
      link: {
        state: 'lost',
        since: moment(15_000),
        last_route: { link: 1, priority: 10, signed: false, autopilot_component: 1 },
      },
    })
    showList([vehicle], 22_400)
    expect(row('기체 4')).toHaveTextContent('마지막 수신 12초 전')
  })

  it('folds the ground tab while the armed state is unknown', async () => {
    const vehicle = liveVehicle(5, 1_000, { armed: { state: 'unknown' } })
    render(
      <LanguageProvider language="ko">
        <MemoryRouter>
          <Inspector vehicle={vehicle} serverTime={moment(1_000)} />
        </MemoryRouter>
      </LanguageProvider>,
    )
    screen.getByRole('tab', { name: '지상' }).click()
    expect(await screen.findByText(/시동 상태를 모릅니다/)).toBeInTheDocument()
    expect(screen.queryByRole('link', { name: '기체 관리에서 열기' })).toBeNull()
  })
})
