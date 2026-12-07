import { describe, expect, it } from 'vitest'
import { en } from './messages_en'
import { ko } from './messages_ko'
import { hasMessage, translate } from './translate'

describe('translate', () => {
  it('두 카탈로그가 같은 키를 갖는다', () => {
    expect(Object.keys(en).sort()).toEqual(Object.keys(ko).sort())
  })

  it('빈 문구를 남기지 않는다', () => {
    for (const [key, text] of [...Object.entries(ko), ...Object.entries(en)]) {
      expect(text.trim(), key).not.toBe('')
    }
  })

  it('{name} 자리를 채운다', () => {
    expect(translate('ko', 'time.seconds_ago', { n: 12 })).toBe('12초 전')
    expect(translate('en', 'time.seconds_ago', { n: 12 })).toBe('12s ago')
  })

  it('값이 없는 자리는 지우지 않고 그대로 남긴다', () => {
    // 조용히 비우면 문장은 말이 되는데 사실만 빠져 무엇이 빠졌는지 알 수 없다.
    expect(translate('ko', 'time.seconds_ago')).toContain('{n}')
    expect(translate('ko', 'time.seconds_ago', {})).toContain('{n}')
  })

  it('hasMessage는 런타임에 만들어진 키를 판정한다', () => {
    expect(hasMessage('common.close')).toBe(true)
    expect(hasMessage('error.보지도_못한_코드')).toBe(false)
  })

  it('카탈로그에 없는 키는 tsc가 막는다', () => {
    // @ts-expect-error MessageKey rejects a key missing from the catalog; `pnpm typecheck` fails if it ever compiles.
    expect(translate('ko', 'no.such_key')).toBeUndefined()
  })
})
