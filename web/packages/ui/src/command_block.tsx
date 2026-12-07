/**
 * 터미널에 옮겨 칠 명령 한 줄과 복사 버튼. 손으로 옮기면 틀리기 쉬워(예: sudo dxsky setup --video) 복사 버튼을 붙인다.
 * 클립보드가 없는 환경에서는 조용히 넘어간다.
 */
import { Check, Copy } from 'lucide-react'
import { useCopyToClipboard } from './use_copy_to_clipboard'
import { cn } from './utils'

export function CommandBlock({
  command,
  copyLabel,
  className,
}: {
  command: string
  /** 복사 버튼의 접근성 이름(문구 묶음이 줌) */
  copyLabel: string
  className?: string
}) {
  const { copied, copy } = useCopyToClipboard()
  return (
    <div className={cn('flex min-w-0 items-center gap-2 rounded-md border border-border bg-background px-3 py-2', className)}>
      <code className="min-w-0 flex-1 truncate font-mono text-caption text-ok">{command}</code>
      <button
        type="button"
        aria-label={`${copyLabel}: ${command}`}
        onClick={() => void copy(command)}
        className="shrink-0 rounded p-0.5 text-muted-foreground hover:bg-accent hover:text-foreground"
      >
        {copied ? <Check size={13} aria-hidden /> : <Copy size={13} aria-hidden />}
      </button>
    </div>
  )
}
