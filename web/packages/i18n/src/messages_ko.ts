/**
 * Korean catalog. It is the source of the vocabulary: `MessageKey` is its key set and the English catalog must match it.
 * Keys are flat `<screen>.<name>` so grep finds them.
 */
export const ko = {
  'app.name': 'Simi GCS',
  'app.shell.empty_title': '화면 준비 중',
  'app.shell.empty_body': '운용, 계획, 검토 화면이 다음 단계에서 이 자리에 들어옵니다.',
  'common.close': '닫기',
  'time.just_now': '방금',
  'time.seconds_ago': '{n}초 전',
  'time.minutes_ago': '{n}분 전',
  'time.hours_ago': '{n}시간 전',
  'time.days_ago': '{n}일 전',
  'time.weeks_ago': '{n}주 전',
  'time.months_ago': '{n}개월 전',
} as const

export type MessageKey = keyof typeof ko
