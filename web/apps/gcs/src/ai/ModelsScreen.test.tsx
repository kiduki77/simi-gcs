import { LanguageProvider } from '@simi/i18n'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { fireEvent, render, screen, waitFor } from '@testing-library/react'
import { createMemoryRouter, RouterProvider } from 'react-router'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { BASENAME, routes } from '../routes'

const ONNX = {
  sha256: 'ab12cd34ef56'.padEnd(64, '0'),
  format: 'onnx',
  drone_runtime_supported: true,
  size: 2048,
  filename: 'det.onnx',
  name: '사람 탐지',
  version: '1.2.0',
  labels: ['person'],
  notes: null,
  metadata: {
    kind: 'onnx',
    ir_version: 8,
    opset: 17,
    producer: 'pytorch',
    inputs: [{ name: 'images', elem_type: 'float32', shape: ['1', '3', '640', '640'] }],
    outputs: [{ name: 'boxes', elem_type: 'float32', shape: ['1', '84', '8400'] }],
  },
  uploaded_by: 'user:admin',
  uploaded_at: 1,
}

const PT = {
  ...ONNX,
  sha256: 'ff'.repeat(32),
  format: 'pytorch',
  drone_runtime_supported: false,
  size: 5,
  filename: 'det.pt',
  name: null,
  version: null,
  metadata: null,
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
  it('형식, 크기, sha256 앞부분, ONNX 입출력, 드론 지원을 보여 준다', async () => {
    vi.stubGlobal('fetch', vi.fn(() => Promise.resolve(json({ models: [ONNX, PT] }))))
    renderScreen()

    expect(await screen.findByText('사람 탐지')).toBeInTheDocument()
    expect(screen.getByText('2.0 KiB')).toBeInTheDocument()
    expect(screen.getByText('ab12cd34ef56')).toBeInTheDocument()
    expect(screen.getByText('images float32[1×3×640×640]')).toBeInTheDocument()
    expect(screen.getByText('→ boxes float32[1×84×8400]')).toBeInTheDocument()
    expect(screen.getByText('드론에서 실행')).toBeInTheDocument()
    expect(screen.getByText('det.pt')).toBeInTheDocument()
    expect(screen.getByText('드론 미지원')).toBeInTheDocument()
  })

  it('양식의 이름, 버전, 라벨, 메모를 파일과 함께 보낸다', async () => {
    const fetch = vi.fn((_input: RequestInfo | URL, init?: RequestInit) =>
      Promise.resolve(init?.method === 'POST' ? json(PT, 201) : json({ models: [] })),
    )
    vi.stubGlobal('fetch', fetch)
    renderScreen()
    expect(await screen.findByText(/등록된 모델이 없습니다/)).toBeInTheDocument()

    fireEvent.change(screen.getByLabelText('모델 파일'), { target: { files: [new File(['x'], 'det.pt')] } })
    fireEvent.change(screen.getByLabelText('이름'), { target: { value: '사람 탐지' } })
    fireEvent.change(screen.getByLabelText('버전'), { target: { value: '1.2.0' } })
    fireEvent.change(screen.getByLabelText('라벨'), { target: { value: 'person\ncar' } })
    fireEvent.change(screen.getByLabelText('메모'), { target: { value: '사내 시험 통과' } })
    fireEvent.click(screen.getByRole('button', { name: '모델 올리기' }))

    await waitFor(() => expect(fetch.mock.calls.some(([, init]) => init?.method === 'POST')).toBe(true))
    const [path, init] = fetch.mock.calls.find(([, init]) => init?.method === 'POST')!
    expect(path).toBe('/api/fleet/v1/models')
    const form = init!.body as FormData
    expect((form.get('file') as File).name).toBe('det.pt')
    expect(form.get('name')).toBe('사람 탐지')
    expect(form.get('version')).toBe('1.2.0')
    expect(form.get('labels')).toBe('person\ncar')
    expect(form.get('notes')).toBe('사내 시험 통과')
  })

  it('올리기가 거부되면 그 코드를 보여 준다', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn((_input: RequestInfo | URL, init?: RequestInit) =>
        Promise.resolve(
          init?.method === 'POST' ? json({ code: 'unsupported_model_file' }, 422) : json({ models: [] }),
        ),
      ),
    )
    renderScreen()
    await screen.findByText(/등록된 모델이 없습니다/)
    fireEvent.change(screen.getByLabelText('모델 파일'), { target: { files: [new File(['x'], 'model.zip')] } })
    fireEvent.click(screen.getByRole('button', { name: '모델 올리기' }))
    expect(await screen.findByText('unsupported_model_file')).toBeInTheDocument()
  })
})
