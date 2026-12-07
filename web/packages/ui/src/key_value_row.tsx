/**
 * 키·값 한 줄(왼쪽 회색 이름, 오른쪽 값). card(기본)는 설정 카드·정보 묶음의 li, panel은 표적 정보·지향 패널 줄.
 * 값이 기체 원문·수치·식별자면 mono. chip은 값 앞의 출처 칩.
 */
import type { ReactNode } from 'react'

import { cn } from './utils'

export type ValueTone = 'default' | 'ok' | 'info' | 'caution' | 'alarm' | 'muted'

export const VALUE_TONE_TEXT: Record<ValueTone, string> = {
  default: 'text-foreground',
  ok: 'text-ok',
  info: 'text-primary',
  caution: 'text-caution-soft',
  alarm: 'text-alarm',
  muted: 'text-muted-foreground',
}

export function KeyValueRow({
  label,
  value,
  look = 'card',
  tone = 'default',
  mono = false,
  lead,
  chip,
  trailing,
  valueClassName,
  testId,
}: {
  label: ReactNode
  value: ReactNode
  look?: 'card' | 'panel'
  tone?: ValueTone
  mono?: boolean
  lead?: ReactNode
  chip?: ReactNode
  trailing?: ReactNode
  valueClassName?: string
  testId?: string
}) {
  const content = (
    <>
      {lead}
      <span className={look === 'card' ? 'shrink-0 text-muted-foreground' : 'text-label text-muted-foreground'}>
        {label}
      </span>
      <span
        className={cn(
          'ml-auto flex items-center justify-end gap-2',
          look === 'card' ? 'min-w-0' : 'pl-2',
        )}
      >
        {chip}
        <span
          className={cn(
            look === 'card'
              ? 'min-w-0 text-right font-medium [overflow-wrap:anywhere]'
              : 'font-mono text-label',
            mono && look === 'card' && 'font-mono text-label',
            VALUE_TONE_TEXT[tone],
            valueClassName,
          )}
        >
          {value}
        </span>
        {trailing}
      </span>
    </>
  )
  if (look === 'panel') {
    return (
      <div data-testid={testId} className="flex items-center gap-2">
        {content}
      </div>
    )
  }
  return (
    <li data-testid={testId} className="flex min-h-[38px] items-center gap-3 px-4 py-2 text-caption">
      {content}
    </li>
  )
}
