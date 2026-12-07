import { describe, expect, it } from 'vitest'

import { translate, type Translate } from '@simi/i18n'
import { monthDayText, relativeTimeText } from './time_text'

const t: Translate = (key, params) => translate('ko', key, params)
const NOW = Date.parse('2026-10-07T12:00:00Z')

function ago(seconds: number): string {
  return new Date(NOW - seconds * 1000).toISOString()
}

describe('relativeTimeText', () => {
  it.each([
    [0, '방금'],
    [9, '방금'],
    [10, '10초 전'],
    [119, '1분 전'],
    [3599, '59분 전'],
    [3600 * 23 + 3599, '23시간 전'],
    [86_400 * 6, '6일 전'],
    [86_400 * 7, '1주 전'],
    [86_400 * 30, '1개월 전'],
  ])('%i초 지난 시각은 «%s» — 단위마다 내린다', (seconds, text) => {
    expect(relativeTimeText(t, ago(seconds), NOW)).toBe(text)
  })

  it('모르는 시각과 미래 시각', () => {
    expect(relativeTimeText(t, null, NOW)).toBe('—')
    expect(relativeTimeText(t, 'not-a-date', NOW)).toBe('—')
    expect(relativeTimeText(t, ago(-30), NOW)).toBe('방금')
  })
})

describe('monthDayText', () => {
  it('언어마다 달 이름을 쓰고, 모르는 시각은 null', () => {
    expect(monthDayText('ko', '2026-09-28T03:00:00Z')).toBe('9월 28일')
    expect(monthDayText('en', '2026-09-28T03:00:00Z')).toBe('September 28')
    expect(monthDayText('ko', null)).toBeNull()
  })
})
