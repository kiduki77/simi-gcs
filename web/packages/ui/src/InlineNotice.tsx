/**
 * 창·패널 안에서 생긴 결과를 그 자리에 표시하는 알림 상자.
 * 알림함에는 남기지 않으므로 notify()를 부르지 않는다. 색·아이콘은 토스트와 같은 표를 쓴다.
 */
import type { ReactNode } from 'react'
import { motion, useReducedMotion } from 'motion/react'
import { severityStyle, type NoticeSeverity } from './severity_style'
import { MOTION_DURATION } from './motion_tokens'
import { cn } from './utils'

const SURFACE: Record<NoticeSeverity, string> = {
  critical: 'bg-alarm/[0.06] border-alarm/25',
  warning: 'bg-caution/[0.06] border-caution/25',
  notice: 'bg-notice-link/[0.06] border-notice-link/25',
  success: 'bg-ok/[0.06] border-ok/25',
}

export interface InlineNoticeAction {
  readonly label: ReactNode
  readonly onClick: () => void
  readonly disabled?: boolean
}

export function InlineNotice({
  severity,
  title,
  detail,
  detailIsRaw = false,
  action,
  className,
}: {
  severity: NoticeSeverity
  title: ReactNode
  detail?: ReactNode
  detailIsRaw?: boolean
  action?: InlineNoticeAction
  className?: string
}) {
  const reduce = useReducedMotion() === true
  const { Icon, accent } = severityStyle(severity)
  return (
    <motion.div
      role={severity === 'critical' || severity === 'warning' ? 'alert' : 'status'}
      data-severity={severity}
      initial={reduce ? { opacity: 0 } : { opacity: 0, y: -4 }}
      animate={reduce ? { opacity: 1 } : { opacity: 1, y: 0 }}
      exit={
        reduce
          ? { opacity: 0, transition: { duration: MOTION_DURATION.instant } }
          : { opacity: 0, y: -4, transition: { duration: MOTION_DURATION.fast, ease: 'easeIn' } }
      }
      transition={{ duration: reduce ? MOTION_DURATION.instant : MOTION_DURATION.normal, ease: 'easeOut' }}
      className="overflow-hidden"
    >
      <div
        className={cn(
          'flex w-full items-start gap-2.5 rounded-lg border py-3 pl-3.5 pr-3',
          SURFACE[severity],
          className,
        )}
      >
        <span className="flex h-5 shrink-0 items-center">
          <Icon aria-hidden size={16} className={accent} />
        </span>
        <div className="flex min-w-0 flex-1 flex-col gap-[3px]">
          <p className="text-note font-medium leading-5 text-foreground">{title}</p>
          {detail !== undefined && detail !== null && (
            <p
              className={cn(
                'break-words text-muted-foreground',
                detailIsRaw ? 'font-mono text-label' : 'text-caption',
              )}
            >
              {detail}
            </p>
          )}
        </div>
        {action !== undefined && (
          <button
            type="button"
            onClick={action.onClick}
            disabled={action.disabled}
            className="flex h-[30px] shrink-0 items-center rounded-md border border-input bg-card px-3 text-caption
                       font-medium text-foreground transition-colors hover:bg-accent focus-visible:outline-2
                       focus-visible:outline-offset-2 focus-visible:outline-ring disabled:opacity-50"
          >
            {action.label}
          </button>
        )}
      </div>
    </motion.div>
  )
}
