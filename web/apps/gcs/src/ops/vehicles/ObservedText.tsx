import { useTranslate } from '@simi/i18n'
import { cn } from '@simi/ui'
import type { ReactNode } from 'react'
import type { Observed } from './vehicle_view'

/**
 * One observed value as the server judged it. Fresh draws plainly, stale draws faded and says so, unknown draws a dash.
 * The judgment is the snapshot's `state`; how old `at` looks to this browser never changes it.
 */
export function ObservedText<T>({
  field,
  children,
  className,
}: {
  field: Observed<T>
  children: (value: T) => ReactNode
  className?: string
}) {
  const t = useTranslate()
  switch (field.state) {
    case 'unknown':
      return (
        <span className={cn('text-muted-foreground', className)} title={t('ops.value.unknown')}>
          —<span className="sr-only">{t('ops.value.unknown')}</span>
        </span>
      )
    case 'stale':
      return (
        <span className={cn('italic text-muted-foreground opacity-70', className)} title={t('ops.value.stale')}>
          {children(field.value)}
          <span className="sr-only"> {t('ops.value.stale')}</span>
        </span>
      )
    case 'fresh':
      return <span className={className}>{children(field.value)}</span>
  }
}
