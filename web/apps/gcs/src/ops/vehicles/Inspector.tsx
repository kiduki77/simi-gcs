import { useTranslate, type MessageKey } from '@simi/i18n'
import { Chip, cn, KeyValueRow } from '@simi/ui'
import { ChevronRight, Lock, X } from 'lucide-react'
import { useState, type ReactNode } from 'react'
import { Link } from 'react-router'
import { ConnectionText, ModeText, StatusText } from './labels'
import { ObservedText } from './ObservedText'
import { clearSelection } from './selection'
import { connectionOf, fixText, groundLockOf, secondsBetween, type Moment, type Vehicle } from './vehicle_view'

type Tab = 'flight' | 'ground'

/** The right panel for the focused vehicle. Flight facts and ground facts sit on separate tabs (docs/ia.md 운용). */
export function Inspector({ vehicle, serverTime }: { vehicle: Vehicle; serverTime: Moment }) {
  const t = useTranslate()
  const [tab, setTab] = useState<Tab>('flight')
  return (
    <aside
      aria-label={t('ops.inspector.label')}
      className="flex w-[360px] shrink-0 flex-col border-l border-border bg-card text-card-foreground"
    >
      <header className="flex items-center gap-2 border-b border-border px-4 py-2">
        <h2 className="text-lg font-bold">{t('ops.vehicle.name', { sysid: vehicle.sysid })}</h2>
        {vehicle.origin.kind === 'sim' && (
          <Chip variant="soft" tone="info">
            {t('ops.vehicle.sim')}
          </Chip>
        )}
        <span className="flex-1" />
        <ConnectionText connection={connectionOf(vehicle, serverTime)} />
        <button
          type="button"
          onClick={clearSelection}
          aria-label={t('common.close')}
          className="flex size-8 items-center justify-center rounded-md text-muted-foreground hover:bg-accent"
        >
          <X aria-hidden size={18} />
        </button>
      </header>
      <div role="tablist" className="flex gap-1 border-b border-border px-2">
        <TabButton tab="flight" current={tab} onPick={setTab} label="ops.inspector.flight" />
        <TabButton tab="ground" current={tab} onPick={setTab} label="ops.inspector.ground" />
      </div>
      <div role="tabpanel" className="min-h-0 flex-1 overflow-y-auto p-4">
        {tab === 'flight' ? (
          <FlightTab vehicle={vehicle} serverTime={serverTime} />
        ) : (
          <GroundTab vehicle={vehicle} />
        )}
      </div>
    </aside>
  )
}

function TabButton({
  tab,
  current,
  onPick,
  label,
}: {
  tab: Tab
  current: Tab
  onPick: (tab: Tab) => void
  label: MessageKey
}) {
  const t = useTranslate()
  const selected = tab === current
  return (
    <button
      type="button"
      role="tab"
      aria-selected={selected}
      onClick={() => onPick(tab)}
      className={cn(
        'border-b-2 px-3 py-2 text-sm font-bold',
        selected ? 'border-primary text-primary' : 'border-transparent text-muted-foreground hover:text-foreground',
      )}
    >
      {t(label)}
    </button>
  )
}

function Facts({ title, children }: { title: string; children: ReactNode }) {
  return (
    <section className="mb-4">
      <h3 className="mb-1 text-label font-bold text-muted-foreground">{title}</h3>
      <ul className="flex flex-col gap-1 text-sm">{children}</ul>
    </section>
  )
}

function FlightTab({ vehicle, serverTime }: { vehicle: Vehicle; serverTime: Moment }) {
  const t = useTranslate()
  const { link, source } = vehicle
  return (
    <>
      <Facts title={t('ops.inspector.state')}>
        <KeyValueRow label={t('ops.field.status')} value={<StatusText status={vehicle.status} />} />
        <KeyValueRow
          label={t('ops.field.armed')}
          value={
            <ObservedText field={vehicle.armed}>
              {(armed) => t(armed.armed ? 'ops.armed.armed' : 'ops.armed.disarmed')}
            </ObservedText>
          }
        />
        <KeyValueRow label={t('ops.field.mode')} value={<ModeText field={vehicle.mode} />} />
      </Facts>
      <Facts title={t('ops.inspector.flight_values')}>
        <KeyValueRow
          mono
          label={t('ops.field.altitude')}
          value={<ObservedText field={vehicle.altitude}>{(v) => `${v.above_home_m.toFixed(1)} m`}</ObservedText>}
        />
        <KeyValueRow
          mono
          label={t('ops.field.ground_speed')}
          value={<ObservedText field={vehicle.velocity}>{(v) => `${v.ground_mps.toFixed(1)} m/s`}</ObservedText>}
        />
        <KeyValueRow
          mono
          label={t('ops.field.climb')}
          value={<ObservedText field={vehicle.velocity}>{(v) => `${v.climb_mps.toFixed(1)} m/s`}</ObservedText>}
        />
        <KeyValueRow
          mono
          label={t('ops.field.heading')}
          value={<ObservedText field={vehicle.heading}>{(v) => `${Math.round(v.deg)}°`}</ObservedText>}
        />
        <KeyValueRow
          mono
          label={t('ops.field.position')}
          value={
            <ObservedText field={vehicle.position}>
              {(v) => `${v.lat_deg.toFixed(6)}, ${v.lon_deg.toFixed(6)}`}
            </ObservedText>
          }
        />
        <KeyValueRow
          mono
          label={t('ops.field.home')}
          value={
            vehicle.home == null
              ? t('ops.value.not_set')
              : `${vehicle.home.position.lat_deg.toFixed(6)}, ${vehicle.home.position.lon_deg.toFixed(6)}`
          }
        />
      </Facts>
      <Facts title={t('ops.inspector.power_gps')}>
        <KeyValueRow
          mono
          label={t('ops.field.battery')}
          value={
            <ObservedText field={vehicle.battery}>
              {(b) =>
                [
                  b.voltage_v != null ? `${b.voltage_v.toFixed(1)} V` : null,
                  b.remaining_pct != null ? `${Math.round(b.remaining_pct)}%` : null,
                  b.current_a != null ? `${b.current_a.toFixed(1)} A` : null,
                ]
                  .filter((part) => part !== null)
                  .join(' · ') || t('ops.value.not_reported')
              }
            </ObservedText>
          }
        />
        <KeyValueRow
          mono
          label={t('ops.field.gps')}
          value={
            <ObservedText field={vehicle.gps}>
              {(g) =>
                g.satellites != null
                  ? t('ops.gps.with_satellites', { fix: fixText(g.fix), n: g.satellites })
                  : fixText(g.fix)
              }
            </ObservedText>
          }
        />
      </Facts>
      <Facts title={t('ops.inspector.link')}>
        <KeyValueRow
          label={t('ops.field.link')}
          value={
            link.state === 'alive'
              ? t('ops.link.alive_detail', {
                  link: link.route.link,
                  n: secondsBetween(link.last_heartbeat, serverTime),
                })
              : link.state === 'lost'
                ? t('ops.link.lost_detail', {
                    link: link.last_route.link,
                    n: secondsBetween(link.since, serverTime),
                  })
                : t('ops.link.never_seen')
          }
        />
        <KeyValueRow
          label={t('ops.field.source')}
          value={
            source.switched == null
              ? t(source.current === 'companion' ? 'ops.source.companion' : 'ops.source.mavlink')
              : t('ops.source.switched', {
                  source: t(source.current === 'companion' ? 'ops.source.companion' : 'ops.source.mavlink'),
                  reason: t(
                    source.switched.reason === 'companion_heard'
                      ? 'ops.source.companion_heard'
                      : 'ops.source.companion_silent',
                  ),
                  n: secondsBetween(source.switched.at, serverTime),
                })
          }
        />
      </Facts>
    </>
  )
}

function GroundTab({ vehicle }: { vehicle: Vehicle }) {
  const t = useTranslate()
  const lock = groundLockOf(vehicle)
  if (lock !== 'open') {
    return (
      <p className="flex items-start gap-2 rounded-lg border border-caution/40 bg-caution/10 p-3 text-note text-caution-soft">
        <Lock aria-hidden size={16} className="mt-0.5 shrink-0" />
        {t(lock === 'armed' ? 'ops.ground.locked_armed' : 'ops.ground.locked_unknown')}
      </p>
    )
  }
  const { identity, profile, origin, link } = vehicle
  const route = link.state === 'alive' ? link.route : link.state === 'lost' ? link.last_route : null
  return (
    <>
      <Facts title={t('ops.inspector.identity')}>
        <KeyValueRow
          label={t('ops.field.identity')}
          tone={identity.state === 'ok' ? 'default' : 'alarm'}
          value={
            identity.state === 'ok'
              ? t('ops.identity.ok')
              : identity.state === 'conflict'
                ? t('ops.identity.conflict', { links: identity.links.join(', ') })
                : t('ops.identity.restricted', { board: identity.kept })
          }
        />
        <KeyValueRow
          label={t('ops.field.profile')}
          value={
            profile.state === 'resolved'
              ? `${t(profile.firmware === 'px4' ? 'ops.firmware.px4' : 'ops.firmware.ardupilot')} · ${t(CLASS_LABEL[profile.class])}`
              : t('ops.profile.unresolved')
          }
        />
        <KeyValueRow
          label={t('ops.field.origin')}
          value={
            origin.kind === 'real' ? t('ops.origin.real') : t('ops.origin.sim', { studio: origin.studio, run: origin.run_id })
          }
        />
      </Facts>
      {route !== null && (
        <Facts title={t('ops.inspector.route')}>
          <KeyValueRow mono label={t('ops.field.route_link')} value={route.link} />
          <KeyValueRow mono label={t('ops.field.route_priority')} value={route.priority} />
          <KeyValueRow label={t('ops.field.route_signed')} value={t(route.signed ? 'ops.route.signed' : 'ops.route.unsigned')} />
          <KeyValueRow mono label={t('ops.field.route_component')} value={route.autopilot_component} />
        </Facts>
      )}
      <Link
        to={`/vehicles/${vehicle.sysid}`}
        className="flex items-center justify-between rounded-lg border border-border px-3 py-2 text-sm font-bold hover:bg-accent"
      >
        {t('ops.ground.manage')}
        <ChevronRight aria-hidden size={16} />
      </Link>
    </>
  )
}

const CLASS_LABEL: Record<'multicopter' | 'fixed_wing' | 'vtol', MessageKey> = {
  multicopter: 'ops.class.multicopter',
  fixed_wing: 'ops.class.fixed_wing',
  vtol: 'ops.class.vtol',
}
