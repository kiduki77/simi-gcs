import { useTranslate } from '@simi/i18n'
import { Chip, cn } from '@simi/ui'
import type { MouseEvent, ReactNode } from 'react'
import { useOpsView } from '../ops_view'
import { LOST_COLOR } from './colors'
import { ConnectionText, ModeText, StatusText } from './labels'
import { ObservedText } from './ObservedText'
import { pick, pickAndShow, useSelection } from './selection'
import { connectionOf, fixText, listOrder, type Moment, type Vehicle } from './vehicle_view'

/** The left column of the operations screen: real vehicles, then sim vehicles, one row each. */
export function VehicleList({
  vehicles,
  serverTime,
}: {
  vehicles: readonly Vehicle[]
  serverTime: Moment
}) {
  const t = useTranslate()
  const { real, sim } = listOrder(vehicles)
  if (vehicles.length === 0) {
    return <p className="p-4 text-note text-muted-foreground">{t('ops.list.empty')}</p>
  }
  return (
    <div className="flex flex-col gap-3 p-2">
      {real.length > 0 && <Group title={t('ops.list.real')} vehicles={real} serverTime={serverTime} />}
      {sim.length > 0 && <Group title={t('ops.list.sim')} vehicles={sim} serverTime={serverTime} />}
    </div>
  )
}

function Group({
  title,
  vehicles,
  serverTime,
}: {
  title: string
  vehicles: readonly Vehicle[]
  serverTime: Moment
}) {
  return (
    <section aria-label={title} className="flex flex-col gap-1">
      <h2 className="px-1 text-label font-bold text-muted-foreground">
        {title} {vehicles.length}
      </h2>
      <ul className="flex flex-col gap-1">
        {vehicles.map((vehicle) => (
          <li key={vehicle.sysid}>
            <VehicleRow vehicle={vehicle} serverTime={serverTime} />
          </li>
        ))}
      </ul>
    </section>
  )
}

function VehicleRow({
  vehicle,
  serverTime,
}: {
  vehicle: Vehicle
  serverTime: Moment
}) {
  const t = useTranslate()
  const color = useOpsView((state) => state.colors.get(vehicle.sysid))
  const selected = useSelection((state) => state.selected.includes(vehicle.sysid))
  const connection = connectionOf(vehicle, serverTime)
  const live = connection.kind === 'live'
  const choose = (event: MouseEvent) => {
    // A row picked on its own also brings the vehicle into view; Shift only adds it to the selection.
    if (event.shiftKey) pick(vehicle.sysid, true)
    else pickAndShow(vehicle.sysid)
  }
  return (
    <button
      type="button"
      aria-pressed={selected}
      onClick={choose}
      className={cn(
        'flex w-full items-stretch gap-2 overflow-hidden rounded-lg border bg-card text-left text-card-foreground',
        selected ? 'border-primary ring-1 ring-primary' : 'border-border hover:bg-accent',
      )}
    >
      <span aria-hidden className="w-1.5 shrink-0" style={{ backgroundColor: live ? color : LOST_COLOR }} />
      <span className={cn('flex min-w-0 flex-1 flex-col gap-1 py-2 pr-2', !live && 'text-muted-foreground')}>
        <span className="flex items-center gap-2">
          <span className="truncate text-sm font-bold">{t('ops.vehicle.name', { sysid: vehicle.sysid })}</span>
          {vehicle.origin.kind === 'sim' && (
            <Chip variant="soft" tone="info">
              {t('ops.vehicle.sim')}
            </Chip>
          )}
          <span className="flex-1" />
          <ConnectionText connection={connection} />
        </span>
        <span className="flex items-center gap-2 text-note">
          <StatusText status={vehicle.status} />
          <ModeText field={vehicle.mode} />
          <ObservedText field={vehicle.armed}>
            {(armed) =>
              armed.armed ? (
                <Chip variant="soft" tone="caution">
                  {t('ops.armed.armed')}
                </Chip>
              ) : (
                t('ops.armed.disarmed')
              )
            }
          </ObservedText>
        </span>
        <span className="grid grid-cols-4 gap-1 font-mono text-caption">
          <Reading label={t('ops.reading.bat')}>
            <ObservedText field={vehicle.battery}>
              {(battery) =>
                battery.remaining_pct != null
                  ? `${Math.round(battery.remaining_pct)}%`
                  : battery.voltage_v != null
                    ? `${battery.voltage_v.toFixed(1)} V`
                    : '—'
              }
            </ObservedText>
          </Reading>
          <Reading label={t('ops.reading.alt')}>
            <ObservedText field={vehicle.altitude}>{(altitude) => `${altitude.above_home_m.toFixed(1)} m`}</ObservedText>
          </Reading>
          <Reading label={t('ops.reading.spd')}>
            <ObservedText field={vehicle.velocity}>{(velocity) => `${velocity.ground_mps.toFixed(1)} m/s`}</ObservedText>
          </Reading>
          <Reading label={t('ops.reading.gps')}>
            <ObservedText field={vehicle.gps}>
              {(gps) => (gps.satellites != null ? `${fixText(gps.fix)}·${gps.satellites}` : fixText(gps.fix))}
            </ObservedText>
          </Reading>
        </span>
      </span>
    </button>
  )
}

function Reading({ label, children }: { label: string; children: ReactNode }) {
  return (
    <span className="flex min-w-0 flex-col">
      <span className="text-label text-muted-foreground">{label}</span>
      <span className="truncate">{children}</span>
    </span>
  )
}
