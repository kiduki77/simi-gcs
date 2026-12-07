/**
 * 떠 있는 창을 끄는 동안 React가 렌더링하지 않는지 검증한다.
 * pointermove마다 state를 올리면 창이 매 프레임 다시 그려져 지연이 되므로 DOM에 직접 쓰고 손을 뗄 때 한 번만 굳힌다.
 */
import { useRef } from 'react'
import { describe, expect, it } from 'vitest'
import { fireEvent, render, screen } from '@testing-library/react'
import { useDraggableDialog } from './use_draggable_dialog'

function Harness({ renders }: { renders: { count: number } }) {
  const drag = useDraggableDialog()
  const seen = useRef(renders)
  seen.current.count += 1
  return (
    <div data-slot="dialog-content" data-testid="panel" style={drag.style}>
      <div data-testid="handle" {...drag.handleProps} />
    </div>
  )
}

function grab(clientX: number, clientY: number) {
  fireEvent(
    screen.getByTestId('handle'),
    new MouseEvent('pointerdown', { bubbles: true, clientX, clientY, button: 0 }),
  )
}

describe('useDraggableDialog', () => {
  it('끄는 동안에는 다시 그리지 않고, 손을 뗄 때 한 번만 굳힌다', () => {
    const renders = { count: 0 }
    render(<Harness renders={renders} />)
    const panel = screen.getByTestId('panel')
    const mounted = renders.count

    grab(10, 10)
    for (let step = 1; step <= 10; step += 1) {
      fireEvent(window, new MouseEvent('pointermove', { clientX: 10 + step * 5, clientY: 10 + step * 4 }))
    }

    // 창은 이미 따라와 있다(마지막 이동이 DOM에 적혀 있음)
    expect(panel.style.translate).toBe('50px 40px')
    // 그런데 React는 한 번도 더 렌더링하지 않았다. 이게 이 훅의 핵심.
    expect(renders.count).toBe(mounted)

    fireEvent(window, new MouseEvent('pointerup', {}))
    expect(renders.count).toBe(mounted + 1)
    expect(panel.style.translate).toBe('50px 40px')
  })

  /** 레이아웃을 건드리는 left/top으로 돌아가면 창이 다시 끊긴다. */
  it('자리를 레이아웃 속성으로 쓰지 않는다', () => {
    render(<Harness renders={{ count: 0 }} />)
    const panel = screen.getByTestId('panel')

    grab(0, 0)
    fireEvent(window, new MouseEvent('pointermove', { clientX: 30, clientY: 20 }))
    fireEvent(window, new MouseEvent('pointerup', {}))

    expect(panel.style.left).toBe('')
    expect(panel.style.top).toBe('')
  })

  it('뗀 자리는 남고, 뗀 뒤에는 더 따라오지 않는다', () => {
    const renders = { count: 0 }
    render(<Harness renders={renders} />)
    const panel = screen.getByTestId('panel')

    grab(10, 10)
    fireEvent(window, new MouseEvent('pointermove', { clientX: 210, clientY: 130 }))
    fireEvent(window, new MouseEvent('pointerup', {}))
    expect(panel.style.translate).toBe('200px 120px')

    fireEvent(window, new MouseEvent('pointermove', { clientX: 400, clientY: 400 }))
    expect(panel.style.translate).toBe('200px 120px')
  })

  /** 두 번째 드래그는 이미 옮긴 위치에서 이어져야 한다(이동량을 절대 좌표로 쓰면 잡는 순간 처음 위치로 튐) */
  it('다시 잡으면 옮겨 둔 자리에서 이어진다', () => {
    render(<Harness renders={{ count: 0 }} />)
    const panel = screen.getByTestId('panel')

    grab(0, 0)
    fireEvent(window, new MouseEvent('pointermove', { clientX: 100, clientY: 100 }))
    fireEvent(window, new MouseEvent('pointerup', {}))
    expect(panel.style.translate).toBe('100px 100px')

    // jsdom은 transform을 rect에 반영하지 않는다(항상 0). 원점을 rect만으로 잡으면 이동량이 100 어긋나므로 훅이 든 이동량을 빼야 맞다.
    grab(100, 100)
    fireEvent(window, new MouseEvent('pointermove', { clientX: 150, clientY: 130 }))
    expect(panel.style.translate).toBe('150px 130px')
  })

  /** 창 밖으로 나가 pointerup이 안 오는 경우에도 위치는 굳어야 한다. */
  it('pointercancel도 손을 뗀 것으로 본다', () => {
    const renders = { count: 0 }
    render(<Harness renders={renders} />)
    const panel = screen.getByTestId('panel')

    grab(0, 0)
    fireEvent(window, new MouseEvent('pointermove', { clientX: 80, clientY: 60 }))
    fireEvent(window, new MouseEvent('pointercancel', {}))
    expect(panel.style.translate).toBe('80px 60px')

    fireEvent(window, new MouseEvent('pointermove', { clientX: 500, clientY: 500 }))
    expect(panel.style.translate).toBe('80px 60px')
  })

  /** 화면 밖으로 나가면 되찾을 수 없으므로 오른쪽·아래는 화면 안에서 멈춘다. */
  it('화면 밖으로 나가지 않는다', () => {
    const renders = { count: 0 }
    render(<Harness renders={renders} />)
    const panel = screen.getByTestId('panel')

    grab(0, 0)
    fireEvent(window, new MouseEvent('pointermove', { clientX: -50, clientY: -50 }))
    expect(panel.style.translate).toBe('0px 0px')

    fireEvent(window, new MouseEvent('pointermove', { clientX: 99999, clientY: 99999 }))
    expect(panel.style.translate).toBe(`${window.innerWidth}px ${window.innerHeight}px`)
  })
})
