import { useRef, useState, type CSSProperties, type PointerEvent as ReactPointerEvent } from 'react'

/**
 * 떠 있는 창(DialogContent floating)을 제목줄로 잡아 옮긴다.
 * 지도 위 창은 무언가를 가리므로 옮길 수 있어야 하고, 옮긴 위치는 화면 밖으로 나가지 않는다.
 */
export function useDraggableDialog() {
  /** className이 정한 처음 위치에서 옮긴 양(절대 좌표 아님) */
  const [offset, setOffset] = useState<{ x: number; y: number } | null>(null)
  /** 끄는 중인지. 손을 뗄 때 굳힐 마지막 이동량을 들고 있는다. */
  const draggingRef = useRef<{ x: number; y: number } | null>(null)

  const onPointerDown = (event: ReactPointerEvent<HTMLElement>) => {
    if (event.button !== 0) return
    // 옮길 대상은 DialogContent가 붙이는 slot으로 찾는다(부모를 세어 올라가면 헤더 구조가 바뀔 때 엉뚱한 요소를 잡음)
    const panel = event.currentTarget.closest<HTMLElement>('[data-slot="dialog-content"]')
    if (panel === null) return

    // rect는 적용된 translate까지 반영한 현재 위치다. 이동량을 빼면 className의 원점이 나오고 화면 밖 판정은 그 원점 기준.
    const rect = panel.getBoundingClientRect()
    const grabX = event.clientX - rect.left
    const grabY = event.clientY - rect.top
    const baseX = rect.left - (offset?.x ?? 0)
    const baseY = rect.top - (offset?.y ?? 0)

    const moveTo = (clientX: number, clientY: number) => {
      // 창이 화면보다 크면 max가 음수가 되므로 0으로 눌러 왼쪽·위를 살린다.
      const maxLeft = Math.max(0, window.innerWidth - rect.width)
      const maxTop = Math.max(0, window.innerHeight - rect.height)
      const left = Math.min(Math.max(0, clientX - grabX), maxLeft)
      const top = Math.min(Math.max(0, clientY - grabY), maxTop)
      const next = { x: left - baseX, y: top - baseY }
      draggingRef.current = next
      panel.style.translate = `${next.x}px ${next.y}px`
    }

    const onMove = (move: PointerEvent) => moveTo(move.clientX, move.clientY)
    const onUp = () => {
      window.removeEventListener('pointermove', onMove)
      window.removeEventListener('pointerup', onUp)
      window.removeEventListener('pointercancel', onUp)
      // 여기서만 React가 안다. 창을 닫았다 열어도 위치가 남는 것은 이 state 덕분.
      const last = draggingRef.current
      draggingRef.current = null
      if (last !== null) setOffset(last)
    }
    // window에서 듣는다(빠르게 끌면 포인터가 손잡이 밖으로 먼저 나가 손잡이에 걸면 드래그가 끊김)
    window.addEventListener('pointermove', onMove)
    window.addEventListener('pointerup', onUp)
    // 창 밖으로 나가거나 포커스를 잃어 pointerup이 안 오는 경우에도 굳힌다.
    window.addEventListener('pointercancel', onUp)

    // 제목 글자가 선택되면 창 대신 텍스트가 끌린다.
    event.preventDefault()
    // 누른 순간 한 번 재 둔다. 이동량은 0이라 위치는 그대로지만 화면 밖에 걸쳐 있었다면 안으로 들어온다.
    moveTo(event.clientX, event.clientY)
  }

  return {
    /** 아직 안 옮겼으면 undefined(호출부 className의 처음 위치 유지) */
    style:
      offset === null ? undefined : ({ translate: `${offset.x}px ${offset.y}px` } as CSSProperties),
    /** 손잡이에 펼친다. 보이는 표시(cursor-move)는 호출부가 className으로 붙인다. */
    handleProps: {
      onPointerDown,
      // 터치에서 기본 스크롤이 먼저 먹으면 드래그가 시작되지 않는다.
      style: { touchAction: 'none' } as CSSProperties,
    },
  }
}
