import { useStreamStore, type OpsFrame } from '@simi/api-gcs/stream'
import { LanguageProvider } from '@simi/i18n'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { VehiclesScreen } from './VehiclesScreen'

const ALPHA = {
  sysid: 3,
  name: 'Alpha',
  color: 'blue',
  visible: true,
  notes: 'frame 2',
  registered_at: 1,
  updated_at: 1,
}

type Vehicle = OpsFrame['vehicles'][number]

function heard(sysid: number, armed: boolean): Vehicle {
  return {
    sysid,
    registry: null,
    link: { state: 'alive', last_heartbeat: { wall_ms: 0, mono_ms: 0 }, route: {} },
    armed: { state: 'fresh', at: { wall_ms: 0, mono_ms: 0 }, value: { armed, basis: 'telemetry' } },
  } as unknown as Vehicle
}

function json(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json' } })
}

function serve(canEdit: boolean, onPatch: (path: string, body: Record<string, unknown>) => Response) {
  const fetch = vi.fn((input: RequestInfo | URL, init?: RequestInit) => {
    if (init?.method === 'PATCH') return Promise.resolve(onPatch(String(input), JSON.parse(String(init.body))))
    return Promise.resolve(json({ vehicles: [ALPHA], can_edit: canEdit }))
  })
  vi.stubGlobal('fetch', fetch)
  return fetch
}

function renderScreen() {
  render(
    <QueryClientProvider client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}>
      <LanguageProvider language="ko">
        <VehiclesScreen />
      </LanguageProvider>
    </QueryClientProvider>,
  )
}

class NoResizeObserver {
  observe() {}
  unobserve() {}
  disconnect() {}
}

beforeEach(() => {
  vi.stubGlobal('ResizeObserver', NoResizeObserver)
  useStreamStore.setState({
    frame: { server_time: { wall_ms: 0, mono_ms: 0 }, vehicles: [heard(3, true), heard(9, false)] },
    heardAt: 0,
  })
})

afterEach(() => {
  vi.unstubAllGlobals()
  useStreamStore.setState({ frame: null, heardAt: null })
})

describe('/gcs/vehicles', () => {
  it('names registered vehicles and lists heard ones that nobody registered', async () => {
    serve(true, () => json({}, 500))
    renderScreen()
    const alpha = (await screen.findByText('Alpha')).closest('tr')!
    expect(within(alpha).getByText('3')).toBeInTheDocument()
    expect(within(alpha).getByText('연결됨')).toBeInTheDocument()
    expect(within(alpha).getByText('시동')).toBeInTheDocument()
    expect(within(alpha).getByText('보임')).toBeInTheDocument()
    const nine = screen.getByText('9').closest('tr')!
    expect(within(nine).getByText('미등록')).toBeInTheDocument()
  })

  it('locks the fields for an operator and says why', async () => {
    serve(false, () => json({}, 500))
    renderScreen()
    fireEvent.click(await screen.findByText('Alpha'))
    expect(screen.getByText('등록부는 관리자만 바꿀 수 있습니다.')).toBeInTheDocument()
    expect(screen.getByLabelText('이름')).toBeDisabled()
    expect(screen.queryByRole('button', { name: '저장' })).toBeNull()
    expect(screen.queryByRole('button', { name: '등록' })).toBeNull()
  })

  it('sends only what the admin changed and shows the saved name', async () => {
    const fetch = serve(true, (_path, body) => json({ ...ALPHA, ...body, updated_at: 2 }))
    renderScreen()
    fireEvent.click(await screen.findByText('Alpha'))
    fireEvent.change(screen.getByLabelText('이름'), { target: { value: 'Bravo' } })
    fireEvent.click(screen.getByRole('radio', { name: '빨강' }))
    fireEvent.click(screen.getByRole('button', { name: '저장' }))

    expect(await screen.findByRole('heading', { name: 'Bravo' })).toBeInTheDocument()
    const [path, init] = fetch.mock.calls.find(([, init]) => init?.method === 'PATCH')!
    expect(path).toBe('/api/fleet/v1/vehicles/3')
    expect(JSON.parse(String(init!.body))).toEqual({ name: 'Bravo', color: 'red' })
    expect(within(screen.getByRole('table')).getByText('Bravo')).toBeInTheDocument()
  })

  it('registers a heard vehicle with a name and the first free color', async () => {
    const fetch = serve(true, (_path, body) => json({ ...ALPHA, ...body, sysid: 9 }))
    renderScreen()
    fireEvent.click(await screen.findByText('미등록'))
    const panel = screen.getByRole('complementary', { name: '기체 9' })
    const register = within(panel).getByRole('button', { name: '등록' })
    expect(register).toBeDisabled()
    fireEvent.change(within(panel).getByLabelText('이름'), { target: { value: 'Charlie' } })
    fireEvent.click(register)

    await waitFor(() => expect(fetch.mock.calls.some(([, init]) => init?.method === 'PATCH')).toBe(true))
    const [path, init] = fetch.mock.calls.find(([, init]) => init?.method === 'PATCH')!
    expect(path).toBe('/api/fleet/v1/vehicles/9')
    expect(JSON.parse(String(init!.body))).toEqual({ name: 'Charlie', color: 'emerald', visible: true, notes: '' })
  })

  it('shows a refused name in place', async () => {
    serve(true, () => json({ code: 'vehicle_name_taken', status: 409, params: {} }, 409))
    renderScreen()
    fireEvent.click(await screen.findByText('Alpha'))
    fireEvent.change(screen.getByLabelText('이름'), { target: { value: 'Taken' } })
    fireEvent.click(screen.getByRole('button', { name: '저장' }))
    expect(await screen.findByText('다른 기체가 이미 쓰는 이름입니다.')).toBeInTheDocument()
  })
})
