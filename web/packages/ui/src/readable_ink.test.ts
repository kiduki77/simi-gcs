import { describe, expect, it } from 'vitest'
import { readableInk } from './readable_ink'

// The eight vehicle identity colors from DESIGN.md (drone-blue..drone-red). The palette module itself is not ported yet.
const DRONE_COLORS = [
  { id: 'blue', hex: '#3B82F6' },
  { id: 'emerald', hex: '#10B981' },
  { id: 'purple', hex: '#8B5CF6' },
  { id: 'orange', hex: '#F97316' },
  { id: 'pink', hex: '#EC4899' },
  { id: 'cyan', hex: '#06B6D4' },
  { id: 'yellow', hex: '#EAB308' },
  { id: 'red', hex: '#EF4444' },
] as const

describe('readableInk', () => {
  it('노랑 위에서는 어두운 잉크를 고른다 — 흰 글자가 1.9:1이라 사라진다', () => {
    expect(readableInk('#EAB308')).toBe('#0B1120')
  })

  it('나머지 기체 색 위에서는 흰 잉크다', () => {
    const dark = DRONE_COLORS.filter((color) => readableInk(color.hex) === '#0B1120')
    expect(dark.map((color) => color.id)).toEqual(['yellow'])
  })

  it('파랑에서 뒤집지 않는다 — 최대 대비가 아니라 문턱값으로 고른다', () => {
    // 대비만 보면 남색 글자가 이기지만(5.0:1 대 3.8:1) 파란 원반의 남색 번호는 운용 화면에서 읽히지 않는다.
    expect(readableInk('#3B82F6')).toBe('#ffffff')
  })

  it('모르는 값은 흰색이다 — 여덟 중 일곱이 흰색이라 가장 덜 틀린다', () => {
    expect(readableInk('')).toBe('#ffffff')
    expect(readableInk('rgb(1,2,3)')).toBe('#ffffff')
  })
})
