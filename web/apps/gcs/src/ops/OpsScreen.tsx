import { useStreamStore } from '@simi/api-gcs/stream'
import { useTranslate } from '@simi/i18n'
import { useEffect } from 'react'
import { useSearchParams } from 'react-router'
import { OpsMap } from './map/OpsMap'
import { followStream } from './ops_view'
import { Inspector } from './vehicles/Inspector'
import { clearSelection, pickAndShow, useSelection } from './vehicles/selection'
import { VehicleList } from './vehicles/VehicleList'

/** `/gcs/ops`: the vehicle list on the left, the map in the middle, the inspector on the right (docs/ia.md 운용). */
export function OpsScreen() {
  const t = useTranslate()
  const frame = useStreamStore((state) => state.frame)
  const focus = useSelection((state) => state.focus)
  const [params] = useSearchParams()
  const focusParam = Number(params.get('focus'))

  useEffect(followStream, [])

  // `?focus=<sysid>` opens the screen with that vehicle picked and in view.
  useEffect(() => {
    if (!Number.isInteger(focusParam) || focusParam <= 0) return
    pickAndShow(focusParam)
  }, [focusParam])

  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.key === 'Escape' && !isTyping(event.target)) clearSelection()
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [])

  if (frame === null) {
    return (
      <section className="flex h-full items-center justify-center">
        <p className="text-note text-muted-foreground">{t('ops.waiting')}</p>
      </section>
    )
  }
  const focused = frame.vehicles.find((vehicle) => vehicle.sysid === focus)
  return (
    <div className="flex h-full min-h-0">
      <section
        aria-label={t('ops.list.label')}
        className="w-[340px] shrink-0 overflow-y-auto border-r border-border bg-surface"
      >
        <VehicleList vehicles={frame.vehicles} serverTime={frame.server_time} />
      </section>
      <section className="relative min-w-0 flex-1">
        <OpsMap vehicles={frame.vehicles} serverTime={frame.server_time} />
      </section>
      {focused !== undefined && <Inspector vehicle={focused} serverTime={frame.server_time} />}
    </div>
  )
}

function isTyping(target: EventTarget | null): boolean {
  return target instanceof HTMLElement && (target.isContentEditable || ['INPUT', 'TEXTAREA', 'SELECT'].includes(target.tagName))
}
