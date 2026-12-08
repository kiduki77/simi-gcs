import type { components } from '@simi/api-fleet'
import { useTranslate } from '@simi/i18n'
import { Button, Chip, InlineNotice, Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from '@simi/ui'
import type { SoftChipTone } from '@simi/ui'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useRef } from 'react'

type ModelList = components['schemas']['ModelList']
type Import = components['schemas']['Import']
type CheckState = components['schemas']['CheckState']

const API = '/api/fleet/v1/models'
const LIST_KEY = ['fleet', 'models'] as const

class ApiFailure extends Error {
  constructor(readonly code: string) {
    super(code)
  }
}

async function call<T>(path: string, init?: RequestInit): Promise<T> {
  const response = await fetch(path, { credentials: 'same-origin', ...init })
  const body: unknown = await response.json().catch(() => null)
  if (!response.ok) {
    const code = (body as { code?: unknown } | null)?.code
    throw new ApiFailure(typeof code === 'string' ? code : 'internal_error')
  }
  return body as T
}

const CHECK_TONE: Record<CheckState, SoftChipTone> = {
  pending: 'muted',
  running: 'info',
  passed: 'ok',
  warning: 'caution',
  failed: 'alarm',
  skipped: 'muted',
}

/** `/gcs/ai/models`: upload a model, follow its checks, see the registered versions. */
export function ModelsScreen() {
  const t = useTranslate()
  const queryClient = useQueryClient()
  const fileInput = useRef<HTMLInputElement>(null)
  const list = useQuery({
    queryKey: LIST_KEY,
    queryFn: () => call<ModelList>(API),
    refetchInterval: (query) =>
      query.state.data?.imports.some((item) => item.state === 'checking') === true ? 1000 : false,
  })
  const refresh = () => queryClient.invalidateQueries({ queryKey: LIST_KEY })
  const upload = useMutation({
    mutationFn: (file: File) => {
      const form = new FormData()
      form.append('file', file)
      return call<Import>(`${API}/imports`, { method: 'POST', body: form })
    },
    onSettled: refresh,
  })
  const recheck = useMutation({
    mutationFn: (id: string) => call<Import>(`${API}/imports/${id}/recheck`, { method: 'POST' }),
    onSettled: refresh,
  })
  const failure = upload.error ?? recheck.error ?? list.error
  const failureCode = failure instanceof ApiFailure ? failure.code : 'internal_error'

  return (
    <section className="flex h-full flex-col gap-4 overflow-y-auto p-6">
      <header className="flex items-center justify-between">
        <h2 className="text-xl font-bold">{t('ai.models.title')}</h2>
        <input
          ref={fileInput}
          type="file"
          accept=".onnx,.dxmodel"
          className="hidden"
          aria-label={t('ai.models.upload')}
          onChange={(event) => {
            const file = event.target.files?.[0]
            if (file !== undefined) upload.mutate(file)
            event.target.value = ''
          }}
        />
        <Button onClick={() => fileInput.current?.click()} disabled={upload.isPending}>
          {upload.isPending ? t('ai.models.uploading') : t('ai.models.upload')}
        </Button>
      </header>

      {failure !== null && (
        <InlineNotice
          severity="warning"
          title={t('ai.models.failed')}
          detail={failureCode}
          detailIsRaw
        />
      )}

      {list.data?.imports.map((item) => (
        <article key={item.id} className="rounded-xl border border-border bg-card p-4 text-card-foreground">
          <div className="flex items-center gap-2">
            <h3 className="min-w-0 flex-1 truncate font-medium">{item.filename}</h3>
            <Chip variant="soft" tone={item.state === 'interrupted' ? 'caution' : 'info'}>
              {t(`ai.models.import_state.${item.state}`)}
            </Chip>
            {item.state === 'interrupted' && (
              <Button size="sm" variant="outline" onClick={() => recheck.mutate(item.id)}>
                {t('ai.models.recheck')}
              </Button>
            )}
          </div>
          {item.rejection != null && (
            <p className="mt-2 font-mono text-label text-muted-foreground">{item.rejection.reason}</p>
          )}
          <ul className="mt-3 flex flex-wrap gap-2">
            {item.checks.map((check) => (
              <li key={check.key}>
                <Chip variant="soft" tone={CHECK_TONE[check.state]} title={check.detail ?? undefined}>
                  {t(`ai.models.check.${check.key}`)}
                  {check.value != null && ` · ${String(check.value)}`}
                </Chip>
              </li>
            ))}
          </ul>
        </article>
      ))}

      {list.data !== undefined && list.data.models.length === 0 && list.data.imports.length === 0 && (
        <p className="text-note text-muted-foreground">{t('ai.models.empty')}</p>
      )}

      {list.data !== undefined && list.data.models.length > 0 && (
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead>{t('ai.models.model')}</TableHead>
              <TableHead>{t('ai.models.version')}</TableHead>
              <TableHead>{t('ai.models.lifecycle')}</TableHead>
              <TableHead>{t('ai.models.warnings')}</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {list.data.models.flatMap((model) =>
              model.versions.map((version) => (
                <TableRow key={`${model.model_id}@${version.version}`}>
                  <TableCell className="font-mono">{model.model_id}</TableCell>
                  <TableCell className="font-mono">{version.version}</TableCell>
                  <TableCell>
                    <Chip variant="soft" tone={version.lifecycle === 'validation_failed' ? 'alarm' : 'info'}>
                      {t(`ai.models.lifecycle.${version.lifecycle}`)}
                    </Chip>
                  </TableCell>
                  <TableCell className="font-mono text-label">{version.warnings.join(', ')}</TableCell>
                </TableRow>
              )),
            )}
          </TableBody>
        </Table>
      )}
    </section>
  )
}
