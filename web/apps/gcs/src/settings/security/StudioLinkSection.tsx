import type { components } from '@simi/api-platform'
import { apiRequest } from '@simi/auth'
import { useLanguage, useTranslate } from '@simi/i18n'
import { Button, Chip, Table, TableBody, TableCell, TableHead, TableHeader, TableRow, monthDayTimeText } from '@simi/ui'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { ApiErrorNotice } from '../../app/api_error'

type ServiceToken = components['schemas']['ServiceToken']
type PairingCodeView = components['schemas']['PairingCodeView']

const TOKENS = '/api/platform/v1/service-tokens'
const CODE = '/api/platform/v1/studio-link/code'
const TOKENS_KEY = ['platform', 'service-tokens'] as const

/**
 * The security section's Studio part (docs/ia.md 6절 Studio 짝짓기): open a pairing code, then see and revoke the
 * service tokens paired Studios hold. The settings window (G3-04) places it in the security section.
 */
export function StudioLinkSection() {
  const t = useTranslate()
  const language = useLanguage()
  const queryClient = useQueryClient()
  const tokens = useQuery({ queryKey: TOKENS_KEY, queryFn: () => apiRequest<ServiceToken[]>(TOKENS) })
  const code = useMutation({ mutationFn: () => apiRequest<PairingCodeView>(CODE, { method: 'POST' }) })
  const revoke = useMutation({
    mutationFn: (id: number) => apiRequest<ServiceToken>(`${TOKENS}/${id}/revoke`, { method: 'POST' }),
    onSettled: () => queryClient.invalidateQueries({ queryKey: TOKENS_KEY }),
  })

  return (
    <section className="flex flex-col gap-4">
      <h3 className="text-lg font-bold">{t('settings.security.studio.title')}</h3>

      <div className="flex flex-col gap-2 rounded-xl border border-border bg-card p-4 text-card-foreground">
        <p className="text-note text-muted-foreground">{t('settings.security.studio.code_help')}</p>
        <div>
          <Button type="button" onClick={() => code.mutate()} disabled={code.isPending}>
            {t('settings.security.studio.open_code')}
          </Button>
        </div>
        {code.data !== undefined && (
          <div className="flex flex-col gap-1" aria-live="polite">
            <output aria-label={t('settings.security.studio.code')} className="font-mono text-3xl tracking-widest">
              {code.data.code}
            </output>
            <span className="text-label text-muted-foreground">
              {t('settings.security.studio.code_expires', { minutes: Math.round(code.data.expires_in_s / 60) })}
            </span>
            <span className="text-label text-muted-foreground">
              {t('settings.security.studio.gcs_fingerprint')}{' '}
              <span className="font-mono">{code.data.gcs_fingerprint}</span>
            </span>
          </div>
        )}
        {code.error !== null && <ApiErrorNotice error={code.error} onRetry={() => code.mutate()} />}
      </div>

      <h4 className="font-bold">{t('settings.security.studio.tokens')}</h4>
      {tokens.error !== null && <ApiErrorNotice error={tokens.error} onRetry={() => void tokens.refetch()} />}
      {revoke.error !== null && <ApiErrorNotice error={revoke.error} />}
      {tokens.data !== undefined && tokens.data.length === 0 && (
        <p className="text-note text-muted-foreground">{t('settings.security.studio.no_tokens')}</p>
      )}
      {tokens.data !== undefined && tokens.data.length > 0 && (
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead>{t('settings.security.studio.name')}</TableHead>
              <TableHead>{t('settings.security.studio.scope')}</TableHead>
              <TableHead>{t('settings.security.studio.fingerprint')}</TableHead>
              <TableHead>{t('settings.security.studio.created')}</TableHead>
              <TableHead>{t('settings.security.studio.state')}</TableHead>
              <TableHead />
            </TableRow>
          </TableHeader>
          <TableBody>
            {tokens.data.map((token) => (
              <TableRow key={token.id}>
                <TableCell className="font-medium">{token.name}</TableCell>
                <TableCell className="font-mono">{token.scope}</TableCell>
                <TableCell className="font-mono" title={token.peer_fingerprint}>
                  {token.peer_fingerprint.slice(0, 16)}
                </TableCell>
                <TableCell>
                  <div>{monthDayTimeText(language, new Date(token.created_at_ms).toISOString())}</div>
                  <div className="text-label text-muted-foreground">{token.created_by}</div>
                </TableCell>
                <TableCell>
                  <Chip variant="soft" tone={token.revoked_at_ms == null ? 'ok' : 'muted'}>
                    {token.revoked_at_ms == null
                      ? t('settings.security.studio.live')
                      : t('settings.security.studio.revoked')}
                  </Chip>
                </TableCell>
                <TableCell>
                  {token.revoked_at_ms == null && (
                    <Button
                      type="button"
                      variant="outline"
                      size="sm"
                      disabled={revoke.isPending}
                      onClick={() => revoke.mutate(token.id)}
                    >
                      {t('settings.security.studio.revoke')}
                    </Button>
                  )}
                </TableCell>
              </TableRow>
            ))}
          </TableBody>
        </Table>
      )}
    </section>
  )
}
