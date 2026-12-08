import type { components } from '@simi/api-fleet'
import { useTranslate } from '@simi/i18n'
import {
  Button,
  Chip,
  InlineNotice,
  Input,
  Label,
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@simi/ui'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useState } from 'react'

type ModelList = components['schemas']['ModelList']
type Model = components['schemas']['Model']
type TensorInfo = components['schemas']['TensorInfo']

const API = '/api/fleet/v1/models'
const LIST_KEY = ['fleet', 'models'] as const
const ACCEPT = '.onnx,.pt,.pth,.engine,.plan,.tflite,.blob,.dxmodel'
const TEXTAREA =
  'border-input bg-input-background min-h-16 w-full rounded-md border px-3 py-2 text-base outline-none md:text-sm focus-visible:border-ring focus-visible:ring-ring/50 focus-visible:ring-[3px]'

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

function sizeText(bytes: number): string {
  const units = ['B', 'KiB', 'MiB', 'GiB']
  let value = bytes
  let unit = 0
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024
    unit += 1
  }
  return `${unit === 0 ? value : value.toFixed(1)} ${units[unit]}`
}

function tensorText(tensor: TensorInfo): string {
  return `${tensor.name} ${tensor.elem_type ?? ''}[${tensor.shape.join('×')}]`
}

function Io({ model }: { model: Model }) {
  const t = useTranslate()
  const metadata = model.metadata
  if (metadata?.kind === 'onnx') {
    return (
      <div className="font-mono text-label">
        <div>{metadata.inputs.map(tensorText).join(', ')}</div>
        <div>→ {metadata.outputs.map(tensorText).join(', ')}</div>
        {metadata.opset != null && <div className="text-muted-foreground">opset {metadata.opset}</div>}
      </div>
    )
  }
  if (metadata?.kind === 'dxmodel') {
    return <div className="text-label">{metadata.labels.join(', ')}</div>
  }
  if (metadata?.kind === 'unavailable') {
    return <span className="text-label text-muted-foreground">{t('ai.models.metadata_unavailable')}</span>
  }
  return null
}

/** `/gcs/ai/models`: upload a model file and see the models stored. */
export function ModelsScreen() {
  const t = useTranslate()
  const queryClient = useQueryClient()
  const [file, setFile] = useState<File | null>(null)
  const list = useQuery({ queryKey: LIST_KEY, queryFn: () => call<ModelList>(API) })
  const upload = useMutation({
    mutationFn: (form: FormData) => call<Model>(API, { method: 'POST', body: form }),
    onSettled: () => queryClient.invalidateQueries({ queryKey: LIST_KEY }),
  })
  const failure = upload.error ?? list.error
  const failureCode = failure instanceof ApiFailure ? failure.code : 'internal_error'

  return (
    <section className="flex h-full flex-col gap-4 overflow-y-auto p-6">
      <h2 className="text-xl font-bold">{t('ai.models.title')}</h2>

      <form
        className="grid gap-3 rounded-xl border border-border bg-card p-4 text-card-foreground md:grid-cols-2"
        onSubmit={(event) => {
          event.preventDefault()
          if (file === null) return
          const element = event.currentTarget
          const form = new FormData(element)
          form.set('file', file)
          upload.mutate(form, {
            onSuccess: () => {
              element.reset()
              setFile(null)
            },
          })
        }}
      >
        <Label className="flex-col items-start md:col-span-2">
          {t('ai.models.file')}
          <Input
            name="file"
            type="file"
            accept={ACCEPT}
            onChange={(event) => setFile(event.target.files?.[0] ?? null)}
          />
        </Label>
        <Label className="flex-col items-start">
          {t('ai.models.name')}
          <Input name="name" />
        </Label>
        <Label className="flex-col items-start">
          {t('ai.models.version')}
          <Input name="version" />
        </Label>
        <Label className="flex-col items-start">
          {t('ai.models.labels')}
          <textarea name="labels" className={TEXTAREA} placeholder={t('ai.models.labels_hint')} />
        </Label>
        <Label className="flex-col items-start">
          {t('ai.models.notes')}
          <textarea name="notes" className={TEXTAREA} />
        </Label>
        <div className="md:col-span-2">
          <Button type="submit" disabled={file === null || upload.isPending}>
            {upload.isPending ? t('ai.models.uploading') : t('ai.models.upload')}
          </Button>
        </div>
      </form>

      {failure !== null && (
        <InlineNotice severity="warning" title={t('ai.models.failed')} detail={failureCode} detailIsRaw />
      )}

      {list.data !== undefined && list.data.models.length === 0 && (
        <p className="text-note text-muted-foreground">{t('ai.models.empty')}</p>
      )}

      {list.data !== undefined && list.data.models.length > 0 && (
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead>{t('ai.models.model')}</TableHead>
              <TableHead>{t('ai.models.version')}</TableHead>
              <TableHead>{t('ai.models.format')}</TableHead>
              <TableHead>{t('ai.models.size')}</TableHead>
              <TableHead>sha256</TableHead>
              <TableHead>{t('ai.models.io')}</TableHead>
              <TableHead>{t('ai.models.drone')}</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {list.data.models.map((model) => (
              <TableRow key={model.sha256}>
                <TableCell>
                  <div className="font-medium">{model.name ?? model.filename}</div>
                  {model.name != null && <div className="text-label text-muted-foreground">{model.filename}</div>}
                </TableCell>
                <TableCell className="font-mono">{model.version ?? ''}</TableCell>
                <TableCell className="font-mono">{model.format}</TableCell>
                <TableCell>{sizeText(model.size)}</TableCell>
                <TableCell className="font-mono" title={model.sha256}>
                  {model.sha256.slice(0, 12)}
                </TableCell>
                <TableCell>
                  <Io model={model} />
                </TableCell>
                <TableCell>
                  <Chip variant="soft" tone={model.drone_runtime_supported ? 'ok' : 'muted'}>
                    {model.drone_runtime_supported ? t('ai.models.drone_supported') : t('ai.models.drone_unsupported')}
                  </Chip>
                </TableCell>
              </TableRow>
            ))}
          </TableBody>
        </Table>
      )}
    </section>
  )
}
