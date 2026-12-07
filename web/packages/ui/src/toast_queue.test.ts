import { describe, expect, it } from 'vitest'
import { createToastQueue, MAX_TOASTS } from './toast_queue'

interface FakeEvent {
  readonly id: string
  readonly text: string
}

function ids(queue: ReturnType<typeof createToastQueue<FakeEvent>>): string[] {
  return queue.getState().toasts.map((toast) => toast.id)
}

describe('toast queue', () => {
  it('새 토스트가 위에 오고 세 장을 넘으면 가장 오래된 것이 빠진다', () => {
    const queue = createToastQueue<FakeEvent>()
    for (const id of ['a', 'b', 'c', 'd']) queue.getState().show({ id, text: id })
    expect(ids(queue)).toEqual(['d', 'c', 'b'])
    expect(ids(queue)).toHaveLength(MAX_TOASTS)
  })

  it('같은 id가 다시 오면 자리와 수는 그대로 두고 사본만 바꾼다', () => {
    const queue = createToastQueue<FakeEvent>()
    expect(queue.getState().show({ id: 'a', text: 'first' })).toBe(true)
    queue.getState().show({ id: 'b', text: 'b' })
    expect(queue.getState().show({ id: 'a', text: 'again' })).toBe(false)
    expect(ids(queue)).toEqual(['b', 'a'])
    expect(queue.getState().toasts[1]?.event.text).toBe('again')
  })

  it('id를 따로 주면 사건 id 대신 그 id로 묶는다', () => {
    const queue = createToastQueue<FakeEvent>()
    queue.getState().show({ id: 'alert-1', text: 'x' }, 'bundle')
    queue.getState().show({ id: 'alert-2', text: 'y' }, 'bundle')
    expect(ids(queue)).toEqual(['bundle'])
  })

  it('닫기와 모두 닫기', () => {
    const queue = createToastQueue<FakeEvent>()
    queue.getState().show({ id: 'a', text: 'a' })
    queue.getState().show({ id: 'b', text: 'b' })
    queue.getState().dismiss('a')
    queue.getState().dismiss('missing')
    expect(ids(queue)).toEqual(['b'])
    queue.getState().dismissAll()
    expect(ids(queue)).toEqual([])
  })
})
