/**
 * 시각 문자열(상대 시각 "방금·12초 전·5분 전·3시간 전·2일 전·3주 전·1달 전", 날짜 "9월 28일").
 * 순수 함수이며 지금 시각은 인자로 받는다. 단위마다 내림, 10초 이내는 방금. 날짜는 현지 기준.
 */
import { localeOf, type Language, type Translate } from '@simi/i18n'

const NO_TIME = '—'

function parsedMs(iso: string | null | undefined): number | null {
  if (iso === null || iso === undefined) return null
  const at = Date.parse(iso)
  return Number.isNaN(at) ? null : at
}

/** 상대 시각. 모르는 시각은 —. */
export function relativeTimeText(t: Translate, iso: string | null | undefined, now: number): string {
  const at = parsedMs(iso)
  if (at === null) return NO_TIME
  const seconds = Math.max(0, Math.floor((now - at) / 1000))
  if (seconds < 10) return t('time.just_now')
  if (seconds < 60) return t('time.seconds_ago', { n: seconds })
  const minutes = Math.floor(seconds / 60)
  if (minutes < 60) return t('time.minutes_ago', { n: minutes })
  const hours = Math.floor(minutes / 60)
  if (hours < 24) return t('time.hours_ago', { n: hours })
  const days = Math.floor(hours / 24)
  if (days < 7) return t('time.days_ago', { n: days })
  if (days < 30) return t('time.weeks_ago', { n: Math.floor(days / 7) })
  return t('time.months_ago', { n: Math.floor(days / 30) })
}

/** 날짜. 모르는 시각은 null(호출부가 대체 문구를 고른다). */
export function monthDayText(language: Language, iso: string | null | undefined): string | null {
  const at = parsedMs(iso)
  if (at === null) return null
  return new Intl.DateTimeFormat(localeOf(language), { month: 'long', day: 'numeric' }).format(at)
}

/** 날짜 + 시각. 모르는 시각은 —. */
export function monthDayTimeText(language: Language, iso: string | null | undefined): string {
  const at = parsedMs(iso)
  if (at === null) return NO_TIME
  const time = new Date(at).toLocaleTimeString(localeOf(language), { hour: '2-digit', minute: '2-digit', hour12: false })
  return `${monthDayText(language, iso)} ${time}`
}
