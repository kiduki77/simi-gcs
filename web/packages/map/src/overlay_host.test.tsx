import { describe, expect, it } from 'vitest'
import { useRef } from 'react'
import { createPortal } from 'react-dom'
import { render } from '@testing-library/react'
import { overlayHost } from './overlay_host'

describe('overlayHost', () => {
  it('같은 열쇠에는 같은 노드를 준다 — 스냅샷마다 새로 만들면 OL이 매번 새 노드를 앉힌다', () => {
    const hosts = new Map<string, HTMLDivElement>()

    expect(overlayHost(hosts, 'v1')).toBe(overlayHost(hosts, 'v1'))
    expect(overlayHost(hosts, 'v1')).not.toBe(overlayHost(hosts, 'v2'))
  })

  /**
   * OL이 하는 일(껍데기를 자기 DOM으로 옮김)을 흉내 낸 뒤 항목을 빼 본다.
   * 껍데기가 React 노드였다면 removeChild NotFoundError가 난다.
   */
  it('OL이 껍데기를 옮겨 간 뒤에 항목이 빠져도 React가 죽지 않는다', () => {
    const olContainer = document.createElement('div')
    document.body.appendChild(olContainer)

    function Markers({ ids }: { ids: readonly string[] }) {
      const hosts = useRef(new Map<string, HTMLDivElement>())
      return (
        <>
          {ids.map((id) => {
            const host = overlayHost(hosts.current, id)
            // OL 동작: 껍데기를 자기 DOM으로 옮긴다.
            olContainer.appendChild(host)
            return createPortal(<span data-testid={id}>{id}</span>, host, id)
          })}
        </>
      )
    }

    const { rerender, queryByTestId } = render(<Markers ids={['v1', 'v2']} />)
    expect(queryByTestId('v1')).toBeInTheDocument()

    expect(() => rerender(<Markers ids={['v2']} />)).not.toThrow()
    expect(queryByTestId('v1')).not.toBeInTheDocument()
    expect(queryByTestId('v2')).toBeInTheDocument()
  })
})
