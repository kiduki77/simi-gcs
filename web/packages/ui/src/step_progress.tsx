/**
 * 단계 진행 표시(번호 원과 이름을 가로선으로 연결). 클릭 이동용이 아니고 이전 단계는 각 화면의 이전·고치기가 한다.
 * current가 -1이면 시작 전.
 */
import { Check } from 'lucide-react'
import { cn } from './utils'

export function StepProgress({ labels, current }: { labels: readonly string[]; current: number }) {
  return (
    <ol className="flex flex-shrink-0 items-center gap-3 border-b border-border px-5 py-3">
      {labels.map((label, index) => {
        const done = index < current
        const active = index === current
        const last = index === labels.length - 1
        return (
          <li key={label} className={cn('flex min-w-0 items-center gap-2', !last && 'flex-1')}>
            <span
              aria-current={active ? 'step' : undefined}
              className={cn(
                'flex size-5 shrink-0 items-center justify-center rounded-full border text-label font-semibold',
                done
                  ? 'border-ok bg-ok text-background'
                  : active
                    ? 'border-primary bg-primary text-primary-foreground'
                    : 'border-border text-muted-foreground',
              )}
            >
              {done ? <Check size={12} aria-hidden /> : index + 1}
            </span>
            <span className={cn('truncate text-note', active ? 'font-semibold text-foreground' : 'text-muted-foreground')}>
              {label}
            </span>
            {!last && <span aria-hidden className={cn('h-px min-w-4 flex-1', done ? 'bg-ok/50' : 'bg-border')} />}
          </li>
        )
      })}
    </ol>
  )
}
