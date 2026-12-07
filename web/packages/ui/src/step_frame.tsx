/**
 * 단계 화면 한 장의 틀(위 진행 표시, 가운데 내용, 아래 진행 줄과 버튼). 등록 마법사와 시뮬 기체 만들기가 같이 쓴다.
 * 오류는 내용 아래 한 줄로 붙인다(버튼 옆이면 좁은 창에서 버튼이 밀림).
 */
import type { ReactNode } from 'react'
import { TriangleAlert } from 'lucide-react'
import { StepProgress } from './step_progress'

export function StepFrame({
  labels,
  current,
  children,
  status,
  actions,
  error = null,
}: {
  labels: readonly string[]
  /** 현재 단계 번호(0부터). -1이면 시작 전. */
  current: number
  children: ReactNode
  status?: ReactNode
  actions: ReactNode
  error?: string | null
}) {
  return (
    <section className="flex h-full min-h-0 flex-col">
      <StepProgress labels={labels} current={current} />
      <div className="min-h-0 flex-1 overflow-y-auto px-5 py-5">
        <div className="flex flex-col gap-5">{children}</div>
        {error !== null && (
          <p
            role="alert"
            className="mt-5 flex items-center gap-2 rounded-md border border-destructive/40 bg-destructive/10 px-3 py-2 text-note text-destructive"
          >
            <TriangleAlert size={14} className="shrink-0" aria-hidden /> {error}
          </p>
        )}
      </div>
      <footer className="flex flex-shrink-0 flex-wrap items-center gap-2 border-t border-border px-5 py-3">
        <div className="min-w-0 flex-1 font-mono text-caption text-muted-foreground">{status}</div>
        <div className="flex flex-wrap items-center gap-2">{actions}</div>
      </footer>
    </section>
  )
}
