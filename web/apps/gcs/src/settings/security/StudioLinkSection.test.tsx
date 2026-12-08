import { LanguageProvider } from '@simi/i18n'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { StudioLinkSection } from './StudioLinkSection'

const LIVE = {
  id: 2,
  name: 'studio-lab',
  scope: 'sim_attach',
  peer_fingerprint: 'ab'.repeat(32),
  created_by: 'user:admin',
  created_at_ms: Date.UTC(2026, 11, 8, 3, 0),
  expires_at_ms: null,
  revoked_at_ms: null,
}
const REVOKED = { ...LIVE, id: 1, name: 'studio-old', revoked_at_ms: Date.UTC(2026, 11, 8, 4, 0) }

function json(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json' } })
}

function renderSection() {
  render(
    <QueryClientProvider client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}>
      <LanguageProvider language="ko">
        <StudioLinkSection />
      </LanguageProvider>
    </QueryClientProvider>,
  )
}

afterEach(() => {
  vi.unstubAllGlobals()
})

describe('StudioLinkSection', () => {
  it('shows a pairing code with its lifetime and the GCS fingerprint', async () => {
    const fetch = vi.fn(async (path: string, init?: RequestInit) => {
      if (path === '/api/platform/v1/studio-link/code' && init?.method === 'POST') {
        return json({ code: '042917', expires_in_s: 600, gcs_fingerprint: 'cd'.repeat(32) }, 201)
      }
      return json([])
    })
    vi.stubGlobal('fetch', fetch)
    renderSection()
    expect(await screen.findByText('짝지은 Studio가 없습니다.')).toBeInTheDocument()
    fireEvent.click(screen.getByRole('button', { name: '짝짓기 코드 띄우기' }))
    expect(await screen.findByRole('status', { name: '짝짓기 코드' })).toHaveTextContent('042917')
    expect(screen.getByText('10분 뒤 만료')).toBeInTheDocument()
    expect(screen.getByText('cd'.repeat(32))).toBeInTheDocument()
  })

  it('lists tokens and revokes only a live one', async () => {
    let revoked = false
    const fetch = vi.fn(async (path: string, init?: RequestInit) => {
      if (path === '/api/platform/v1/service-tokens/2/revoke' && init?.method === 'POST') {
        revoked = true
        return json({ ...LIVE, revoked_at_ms: 1 })
      }
      return json(revoked ? [{ ...LIVE, revoked_at_ms: 1 }, REVOKED] : [LIVE, REVOKED])
    })
    vi.stubGlobal('fetch', fetch)
    renderSection()
    const live = (await screen.findByText('studio-lab')).closest('tr')!
    const old = screen.getByText('studio-old').closest('tr')!
    expect(within(old).getByText('폐기됨')).toBeInTheDocument()
    expect(within(old).queryByRole('button')).toBeNull()
    fireEvent.click(within(live).getByRole('button', { name: '폐기' }))
    await waitFor(() => expect(within(screen.getByText('studio-lab').closest('tr')!).getByText('폐기됨')).toBeInTheDocument())
    expect(fetch).toHaveBeenCalledWith('/api/platform/v1/service-tokens/2/revoke', expect.objectContaining({ method: 'POST' }))
  })

  it('names a refusal by its code', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => json({ code: 'forbidden', status: 403, params: {} }, 403)),
    )
    renderSection()
    expect(await screen.findByRole('alert')).toHaveTextContent('이 작업을 할 권한이 없습니다')
  })
})
