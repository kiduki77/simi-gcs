import { describe, expect, it } from 'vitest'
import { render, screen } from '@testing-library/react'
import { LanguageProvider } from '@simi/i18n'
import type { LocalBasemap } from './basemap'
import { BasemapNotice } from './BasemapNotice'

function renderNotice(local: LocalBasemap) {
  return render(
    <LanguageProvider language="ko">
      <BasemapNotice local={local} />
    </LanguageProvider>,
  )
}

describe('BasemapNotice', () => {
  it('받아 둔 지도가 없거나 정상이면 아무것도 표시하지 않는다', () => {
    expect(renderNotice({ kind: 'none' }).container).toBeEmptyDOMElement()
    expect(
      renderNotice({
        kind: 'ready',
        tiles: { url: '/t/{z}/{x}/{y}', minZoom: 16, maxZoom: 18 },
        regions: [[126.9, 37.5, 127.0, 37.6]],
      }).container,
    ).toBeEmptyDOMElement()
  })

  it('배경지도 자체를 열 수 없는 장애는 사유와 함께 표시한다', () => {
    renderNotice({ kind: 'unavailable', detail: '파일을 열 수 없음' })
    expect(screen.getByText('오프라인 지도를 열지 못했습니다')).toBeInTheDocument()
    expect(screen.getByText('파일을 열 수 없음')).toBeInTheDocument()
  })
})
