/**
 * 작은 상태 칩(높이 20). 한두 단어(승인됨, 적용됨, 진행 중, 탭 개수 등).
 * 톤은 ChipTone, 모양은 soft(옅은 배경), outline(옅은 테두리+배경), outline-strong(조금 진한 테두리).
 */
import type { ComponentProps, ReactNode } from 'react'

import { cn } from './utils'

export type ChipTone = 'ok' | 'info' | 'link' | 'caution' | 'alarm' | 'muted' | 'neutral'

const SOFT = {
  ok: 'bg-ok/15 text-ok',
  info: 'bg-primary/15 text-primary',
  caution: 'bg-caution/15 text-caution',
  alarm: 'bg-destructive/15 text-destructive',
  muted: 'bg-secondary text-muted-foreground',
  // 개수 0·전체는 칠할 사실이 없어 글자를 본문색으로
  neutral: 'bg-secondary text-foreground',
} as const satisfies Partial<Record<ChipTone, string>>

const OUTLINE = {
  ok: 'border-ok/25 bg-ok/[0.08] text-ok',
  info: 'border-primary/25 bg-primary/[0.08] text-primary',
  link: 'border-notice-link/25 bg-notice-link/[0.08] text-notice-link',
  caution: 'border-caution/25 bg-caution/[0.08] text-caution',
  alarm: 'border-alarm/25 bg-alarm/[0.08] text-alarm',
  muted: 'border-muted-foreground/20 bg-muted-foreground/[0.08] text-muted-foreground',
} as const satisfies Partial<Record<ChipTone, string>>

const OUTLINE_STRONG = {
  caution: 'border-caution/30 bg-caution/10 text-caution',
  alarm: 'border-alarm/30 bg-alarm/10 text-alarm',
  muted: OUTLINE.muted,
} as const satisfies Partial<Record<ChipTone, string>>

export type SoftChipTone = keyof typeof SOFT
export type OutlineChipTone = keyof typeof OUTLINE
export type StrongChipTone = keyof typeof OUTLINE_STRONG

type ChipLook =
  | { variant: 'soft'; tone: SoftChipTone; size?: 'sm' | 'md' }
  | { variant: 'outline'; tone: OutlineChipTone; size?: never }
  | { variant: 'outline-strong'; tone: StrongChipTone; size?: never }

type ChipProps = ChipLook & Omit<ComponentProps<'span'>, 'children'> & { children: ReactNode }

export function Chip(props: ChipProps) {
  const { variant, tone, size, className, children, ...rest } = props
  let look: string
  switch (variant) {
    case 'soft':
      look = cn('rounded px-1.5', size === 'md' ? 'text-label' : 'text-label', SOFT[tone])
      break
    case 'outline':
      look = cn('rounded border px-[7px] text-label', OUTLINE[tone])
      break
    case 'outline-strong':
      look = cn('rounded border px-[7px] text-label', OUTLINE_STRONG[tone])
      break
  }
  return (
    <span
      {...rest}
      data-tone={tone}
      className={cn('inline-flex h-5 shrink-0 items-center whitespace-nowrap font-medium', look, className)}
    >
      {children}
    </span>
  )
}
