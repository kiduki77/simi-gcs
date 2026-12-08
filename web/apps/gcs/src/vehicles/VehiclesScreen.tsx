import type { components } from '@simi/api-fleet'
import type { components as gcs } from '@simi/api-gcs'
import { useStreamStore } from '@simi/api-gcs/stream'
import { apiRequest } from '@simi/auth'
import { useTranslate, type MessageKey } from '@simi/i18n'
import {
  Button,
  Checkbox,
  Chip,
  Input,
  Label,
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
  cn,
} from '@simi/ui'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useState, type FormEvent } from 'react'
import { ApiErrorNotice } from '../app/api_error'
import { UNREGISTERED_COLOR, VEHICLE_COLORS, VEHICLE_COLOR_ORDER, type VehicleColor } from './colors'

type RegistryList = components['schemas']['RegistryList']
type RegistryVehicle = components['schemas']['RegistryVehicle']
type RegistryPatch = components['schemas']['RegistryPatch']
type FrameVehicle = gcs['schemas']['FrameVehicle']

const API = '/api/fleet/v1/vehicles'
const LIST_KEY = ['fleet', 'vehicles'] as const
const MAX_NOTES = 2000
const TEXTAREA =
  'border-input bg-input-background min-h-20 w-full rounded-md border px-3 py-2 text-base outline-none md:text-sm focus-visible:border-ring focus-visible:ring-ring/50 focus-visible:ring-[3px] disabled:opacity-50'

/** A sysid the registry knows, the stream hears, or both. */
interface Row {
  readonly sysid: number
  readonly registered: RegistryVehicle | undefined
  readonly live: FrameVehicle | undefined
}

function rowsOf(registered: readonly RegistryVehicle[], live: readonly FrameVehicle[]): Row[] {
  const sysids = new Set([...registered.map((vehicle) => vehicle.sysid), ...live.map((vehicle) => vehicle.sysid)])
  return [...sysids]
    .sort((a, b) => a - b)
    .map((sysid) => ({
      sysid,
      registered: registered.find((vehicle) => vehicle.sysid === sysid),
      live: live.find((vehicle) => vehicle.sysid === sysid),
    }))
}

function linkKey(live: FrameVehicle | undefined): MessageKey {
  switch (live?.link.state) {
    case 'alive':
      return 'vehicles.link_alive'
    case 'lost':
      return 'vehicles.link_lost'
    default:
      return 'vehicles.link_none'
  }
}

function Swatch({ color, className }: { color: string; className?: string }) {
  return <span aria-hidden className={cn('inline-block size-3 shrink-0 rounded-full', className)} style={{ background: color }} />
}

function ArmedChip({ live }: { live: FrameVehicle | undefined }) {
  const t = useTranslate()
  if (live === undefined) return null
  const armed = live.armed
  if (armed.state === 'unknown') {
    return (
      <Chip variant="soft" tone="muted">
        {t('vehicles.armed_unknown')}
      </Chip>
    )
  }
  return armed.value.armed ? (
    <Chip variant="soft" tone="caution">
      {t('vehicles.armed')}
    </Chip>
  ) : (
    <Chip variant="soft" tone="muted">
      {t('vehicles.disarmed')}
    </Chip>
  )
}

/** `/gcs/vehicles`: the vehicle registry. Admins register vehicles and set their name, color, map visibility and notes. */
export function VehiclesScreen() {
  const t = useTranslate()
  const list = useQuery({ queryKey: LIST_KEY, queryFn: () => apiRequest<RegistryList>(API) })
  const live = useStreamStore((state) => state.frame?.vehicles) ?? []
  const [selected, setSelected] = useState<number | null>(null)
  const [typedSysid, setTypedSysid] = useState('')

  if (list.error !== null) {
    return (
      <section className="p-6">
        <ApiErrorNotice error={list.error} onRetry={() => void list.refetch()} />
      </section>
    )
  }
  if (list.data === undefined) return null

  const canEdit = list.data.can_edit
  const rows = rowsOf(list.data.vehicles, live)
  const typed = Number(typedSysid)
  const typedValid = Number.isInteger(typed) && typed >= 1 && typed <= 250
  const selectedRow =
    selected === null ? undefined : (rows.find((row) => row.sysid === selected) ?? { sysid: selected, registered: undefined, live: undefined })

  return (
    <div className="flex h-full min-h-0">
      <section className="flex min-w-0 flex-1 flex-col gap-4 overflow-y-auto p-6">
        <div className="flex flex-wrap items-end gap-3">
          <h2 className="text-xl font-bold">{t('vehicles.title')}</h2>
          <div className="flex-1" />
          {canEdit && (
            <form
              className="flex items-end gap-2"
              onSubmit={(event) => {
                event.preventDefault()
                if (!typedValid) return
                setSelected(typed)
                setTypedSysid('')
              }}
            >
              <Label className="flex-col items-start">
                {t('vehicles.register_sysid')}
                <Input
                  inputMode="numeric"
                  className="w-28"
                  value={typedSysid}
                  placeholder="1–250"
                  onChange={(event) => setTypedSysid(event.target.value)}
                />
              </Label>
              <Button type="submit" variant="outline" disabled={!typedValid}>
                {t('vehicles.register')}
              </Button>
            </form>
          )}
        </div>

        {rows.length === 0 ? (
          <p className="text-note text-muted-foreground">{t('vehicles.empty')}</p>
        ) : (
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>{t('vehicles.name')}</TableHead>
                <TableHead>sysid</TableHead>
                <TableHead>{t('vehicles.link')}</TableHead>
                <TableHead>{t('vehicles.armed_column')}</TableHead>
                <TableHead>{t('vehicles.on_map')}</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {rows.map((row) => (
                <TableRow
                  key={row.sysid}
                  aria-selected={row.sysid === selected}
                  className={cn('cursor-pointer', row.sysid === selected && 'bg-primary/10')}
                  onClick={() => setSelected(row.sysid)}
                >
                  <TableCell>
                    <span className="flex items-center gap-2">
                      <Swatch color={row.registered === undefined ? UNREGISTERED_COLOR : VEHICLE_COLORS[row.registered.color]} />
                      {row.registered === undefined ? (
                        <span className="text-muted-foreground">{t('vehicles.unregistered')}</span>
                      ) : (
                        <span className="font-medium">{row.registered.name}</span>
                      )}
                    </span>
                  </TableCell>
                  <TableCell className="font-mono">{row.sysid}</TableCell>
                  <TableCell>{t(linkKey(row.live))}</TableCell>
                  <TableCell>
                    <ArmedChip live={row.live} />
                  </TableCell>
                  <TableCell>
                    {row.registered === undefined ? '' : t(row.registered.visible ? 'vehicles.shown' : 'vehicles.hidden')}
                  </TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        )}
      </section>

      {selectedRow !== undefined && (
        <VehiclePanel
          key={`${selectedRow.sysid}:${selectedRow.registered?.updated_at ?? 'new'}`}
          row={selectedRow}
          taken={list.data.vehicles.map((vehicle) => vehicle.color)}
          canEdit={canEdit}
          onClose={() => setSelected(null)}
        />
      )}
    </div>
  )
}

function firstFree(taken: readonly VehicleColor[]): VehicleColor {
  return VEHICLE_COLOR_ORDER.find((color) => !taken.includes(color)) ?? 'blue'
}

function changes(current: RegistryVehicle | undefined, draft: Draft): RegistryPatch {
  if (current === undefined) return { name: draft.name, color: draft.color, visible: draft.visible, notes: draft.notes }
  const patch: RegistryPatch = {}
  if (draft.name.trim() !== current.name) patch.name = draft.name
  if (draft.color !== current.color) patch.color = draft.color
  if (draft.visible !== current.visible) patch.visible = draft.visible
  if (draft.notes !== current.notes) patch.notes = draft.notes
  return patch
}

interface Draft {
  readonly name: string
  readonly color: VehicleColor
  readonly visible: boolean
  readonly notes: string
}

/** The right-hand summary of one vehicle: what the registry holds, editable by admins. */
function VehiclePanel({
  row,
  taken,
  canEdit,
  onClose,
}: {
  row: Row
  taken: readonly VehicleColor[]
  canEdit: boolean
  onClose: () => void
}) {
  const t = useTranslate()
  const queryClient = useQueryClient()
  const current = row.registered
  const [draft, setDraft] = useState<Draft>(() => ({
    name: current?.name ?? '',
    color: current?.color ?? firstFree(taken),
    visible: current?.visible ?? true,
    notes: current?.notes ?? '',
  }))
  const save = useMutation({
    mutationFn: (patch: RegistryPatch) =>
      apiRequest<RegistryVehicle>(`${API}/${row.sysid}`, { method: 'PATCH', body: JSON.stringify(patch) }),
    onSuccess: (saved) => {
      queryClient.setQueryData<RegistryList>(LIST_KEY, (list) =>
        list === undefined
          ? list
          : {
              ...list,
              vehicles: [...list.vehicles.filter((vehicle) => vehicle.sysid !== saved.sysid), saved].sort(
                (a, b) => a.sysid - b.sysid,
              ),
            },
      )
    },
  })
  const patch = changes(current, draft)
  const dirty = Object.keys(patch).length > 0
  const nameMissing = draft.name.trim() === ''
  const submit = (event: FormEvent) => {
    event.preventDefault()
    if (dirty && !nameMissing) save.mutate(patch)
  }

  return (
    <aside
      aria-label={t('vehicles.panel_label', { sysid: row.sysid })}
      className="flex w-[360px] shrink-0 flex-col gap-4 overflow-y-auto border-l border-border bg-card p-4 text-card-foreground"
    >
      <div className="flex items-center gap-2">
        <Swatch color={current === undefined ? UNREGISTERED_COLOR : VEHICLE_COLORS[current.color]} className="size-4" />
        <h3 className="text-lg font-bold">{current?.name ?? t('vehicles.unregistered')}</h3>
        <span className="font-mono text-note text-muted-foreground">sysid {row.sysid}</span>
        <div className="flex-1" />
        <Button variant="ghost" size="sm" onClick={onClose}>
          {t('common.close')}
        </Button>
      </div>
      <div className="flex items-center gap-2 text-note">
        <span>{t(linkKey(row.live))}</span>
        <ArmedChip live={row.live} />
      </div>

      {!canEdit && <p className="text-note text-muted-foreground">{t('vehicles.admin_only')}</p>}

      <form className="flex flex-col gap-3" onSubmit={submit}>
        <fieldset disabled={!canEdit || save.isPending} className="flex flex-col gap-3">
          <Label className="flex-col items-start">
            {t('vehicles.name')}
            <Input
              value={draft.name}
              maxLength={64}
              onChange={(event) => setDraft({ ...draft, name: event.target.value })}
            />
          </Label>
          <div className="flex flex-col gap-1.5">
            <span className="text-sm font-medium">{t('vehicles.color')}</span>
            <div role="radiogroup" aria-label={t('vehicles.color')} className="flex flex-wrap gap-2">
              {VEHICLE_COLOR_ORDER.map((color) => (
                <button
                  key={color}
                  type="button"
                  role="radio"
                  aria-checked={draft.color === color}
                  aria-label={t(`vehicles.color_${color}`)}
                  title={t(`vehicles.color_${color}`)}
                  onClick={() => setDraft({ ...draft, color })}
                  className={cn(
                    'size-7 rounded-full border-2 transition-shadow disabled:opacity-50',
                    draft.color === color ? 'border-foreground ring-2 ring-ring/50' : 'border-transparent',
                  )}
                  style={{ background: VEHICLE_COLORS[color] }}
                />
              ))}
            </div>
          </div>
          <Label className="items-center gap-2">
            <Checkbox
              checked={draft.visible}
              onCheckedChange={(checked) => setDraft({ ...draft, visible: checked === true })}
            />
            {t('vehicles.visible')}
          </Label>
          <Label className="flex-col items-start">
            {t('vehicles.notes')}
            <textarea
              className={TEXTAREA}
              value={draft.notes}
              maxLength={MAX_NOTES}
              onChange={(event) => setDraft({ ...draft, notes: event.target.value })}
            />
          </Label>
        </fieldset>
        {save.error !== null && <ApiErrorNotice error={save.error} />}
        {canEdit && (
          <Button type="submit" disabled={!dirty || nameMissing || save.isPending}>
            {current === undefined ? t('vehicles.register') : t('vehicles.save')}
          </Button>
        )}
      </form>
    </aside>
  )
}
