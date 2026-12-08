import { useTranslate, type MessageKey } from '@simi/i18n'
import { cn } from '@simi/ui'
import { ObservedText } from './ObservedText'
import type { Connection, Vehicle, VehicleStatus } from './vehicle_view'

const STATUS_LABEL: Record<VehicleStatus, MessageKey> = {
  unknown: 'ops.status.unknown',
  offline: 'ops.status.offline',
  landed: 'ops.status.landed',
  ready: 'ops.status.ready',
  flying: 'ops.status.flying',
  returning: 'ops.status.returning',
}

export function StatusText({ status }: { status: VehicleStatus }) {
  const t = useTranslate()
  return <span className={cn(status === 'unknown' && 'text-muted-foreground')}>{t(STATUS_LABEL[status])}</span>
}

/** The mode name, or the raw custom mode when Simi does not know the name. */
export function ModeText({ field }: { field: Vehicle['mode'] }) {
  const t = useTranslate()
  return (
    <ObservedText field={field}>
      {(mode) =>
        mode.name ?? (mode.custom_mode != null ? t('ops.mode.custom', { n: mode.custom_mode }) : t('ops.mode.none'))
      }
    </ObservedText>
  )
}

/** The link dot with its words: live, lost n seconds ago, or never heard. */
export function ConnectionText({ connection }: { connection: Connection }) {
  const t = useTranslate()
  switch (connection.kind) {
    case 'live':
      return (
        <span className="flex items-center gap-1 text-caption text-ok">
          <span aria-hidden className="size-2 rounded-full bg-ok" />
          {t('ops.link.live')}
        </span>
      )
    case 'lost':
      return (
        <span className="flex items-center gap-1 text-caption font-bold text-alarm">
          <span aria-hidden className="size-2 rounded-full bg-alarm" />
          {connection.heardAgoS === null
            ? t('ops.link.lost')
            : t('ops.link.lost_ago', { n: connection.heardAgoS })}
        </span>
      )
    case 'never_seen':
      return (
        <span className="flex items-center gap-1 text-caption text-muted-foreground">
          <span aria-hidden className="size-2 rounded-full bg-muted-foreground/50" />
          {t('ops.link.never_seen')}
        </span>
      )
  }
}
