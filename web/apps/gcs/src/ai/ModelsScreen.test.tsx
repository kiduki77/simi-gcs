import { LanguageProvider } from '@simi/i18n'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { fireEvent, render, screen, waitFor } from '@testing-library/react'
import { createMemoryRouter, RouterProvider } from 'react-router'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { BASENAME, routes } from '../routes'

const LIST = {
  models: [
    {
      model_id: 'acme.det',
      versions: [
        {
          version: '1.0.0',
          lifecycle: 'awaiting_approval',
          release_digest: 'sha256:00',
          warnings: ['unsigned'],
          created_at: 1,
        },
      ],
    },
  ],
  imports: [
    {
      id: 'abc',
      source_format: 'onnx',
      filename: 'det.onnx',
      state: 'interrupted',
      checks: [{ key: 'file_format', state: 'passed', value: 'onnx', detail: null }],
      created_at: 1,
    },
  ],
}

function json(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json' } })
}

function renderScreen() {
  const router = createMemoryRouter(routes, { basename: BASENAME, initialEntries: ['/gcs/ai/models'] })
  render(
    <QueryClientProvider client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}>
      <LanguageProvider language="ko">
        <RouterProvider router={router} />
      </LanguageProvider>
    </QueryClientProvider>,
  )
}

afterEach(() => {
  vi.unstubAllGlobals()
})

describe('/gcs/ai/models', () => {
  it('등록된 버전과 중단된 가져오기를 보여 주고 다시 검사한다', async () => {
    const fetch = vi.fn((input: RequestInfo | URL) =>
      Promise.resolve(String(input).endsWith('/recheck') ? json(LIST.imports[0], 202) : json(LIST)),
    )
    vi.stubGlobal('fetch', fetch)
    renderScreen()

    expect(await screen.findByText('acme.det')).toBeInTheDocument()
    expect(screen.getByText('승인 대기')).toBeInTheDocument()
    expect(screen.getByText('det.onnx')).toBeInTheDocument()
    expect(screen.getByText('중단됨')).toBeInTheDocument()
    expect(screen.getByText('파일 형식 · onnx')).toBeInTheDocument()

    fireEvent.click(screen.getByRole('button', { name: '다시 검사' }))
    await waitFor(() =>
      expect(fetch).toHaveBeenCalledWith(
        '/api/fleet/v1/models/imports/abc/recheck',
        expect.objectContaining({ method: 'POST' }),
      ),
    )
  })

  it('올리기가 거부되면 그 코드를 보여 준다', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn((_input: RequestInfo | URL, init?: RequestInit) =>
        Promise.resolve(
          init?.method === 'POST'
            ? json({ code: 'unsupported_model_file' }, 422)
            : json({ models: [], imports: [] }),
        ),
      ),
    )
    renderScreen()
    expect(await screen.findByText(/등록된 모델이 없습니다/)).toBeInTheDocument()

    const file = new File(['x'], 'model.zip')
    fireEvent.change(screen.getByLabelText('모델 올리기'), { target: { files: [file] } })
    expect(await screen.findByText('unsupported_model_file')).toBeInTheDocument()
  })
})
