import type { MessageKey } from './messages_ko'

export const en = {
  'app.name': 'Simi GCS',
  'app.shell.empty_title': 'Screens on the way',
  'app.shell.empty_body': 'Operations, planning, and review screens land here in the next phases.',
  'common.close': 'Close',
  'time.just_now': 'just now',
  'time.seconds_ago': '{n}s ago',
  'time.minutes_ago': '{n} min ago',
  'time.hours_ago': '{n} h ago',
  'time.days_ago': '{n} d ago',
  'time.weeks_ago': '{n} wk ago',
  'time.months_ago': '{n} mo ago',
} as const satisfies Record<MessageKey, string>
