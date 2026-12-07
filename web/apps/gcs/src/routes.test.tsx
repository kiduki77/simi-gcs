import { LanguageProvider } from '@simi/i18n'
import { render, screen } from '@testing-library/react'
import { createMemoryRouter, RouterProvider } from 'react-router'
import { describe, expect, it } from 'vitest'
import { BASENAME, routes } from './routes'

function renderAt(path: string, language: 'ko' | 'en') {
  const router = createMemoryRouter(routes, { basename: BASENAME, initialEntries: [path] })
  render(
    <LanguageProvider language={language}>
      <RouterProvider router={router} />
    </LanguageProvider>,
  )
}

describe('app shell', () => {
  it('어느 경로에서나 앱 틀과 빈 화면을 그린다', () => {
    renderAt('/gcs/ops', 'ko')
    expect(screen.getByRole('heading', { level: 1 })).toHaveTextContent('Simi GCS')
    expect(screen.getByRole('heading', { level: 2 })).toHaveTextContent('화면 준비 중')
  })

  it('언어를 바꾸면 문구가 그 언어로 나온다', () => {
    renderAt('/gcs/', 'en')
    expect(screen.getByRole('heading', { level: 2 })).toHaveTextContent('Screens on the way')
  })
})
