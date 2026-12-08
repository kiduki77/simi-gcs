import { ApiError, checkSession, createFirstAdmin, firstAdminNeeded, login, logout, useSession } from '@simi/auth'
import { useTranslate } from '@simi/i18n'
import { Button, InlineNotice, Input } from '@simi/ui'
import { useMutation, useQuery } from '@tanstack/react-query'
import { useState } from 'react'
import { Navigate, useSearchParams } from 'react-router'
import { ApiErrorNotice } from '../app/api_error'
import { CenterCard } from '../app/CenterCard'
import { FIRST_SCREEN } from '../app/nav'
import { Field, Form } from './form_parts'
import { SignupForm } from './SignupForm'

const FIRST_ADMIN_KEY = ['auth', 'first-admin'] as const

/** Where to go after login. Only a path inside the app, so a crafted link cannot send the user elsewhere. */
function nextPath(raw: string | null): string {
  if (raw === null || !raw.startsWith('/') || raw.startsWith('//') || raw.startsWith('/login')) return FIRST_SCREEN
  return raw
}

/** `/gcs/login`: one card whose state is login, signup, first admin, or a required password change (docs/ia.md 3절). */
export function LoginScreen() {
  const t = useTranslate()
  const session = useSession()
  const [params] = useSearchParams()
  switch (session.kind) {
    case 'signed_in':
      return <Navigate to={nextPath(params.get('next'))} replace />
    case 'checking':
      return (
        <CenterCard>
          <p className="text-note text-muted-foreground">{t('app.shell.checking')}</p>
        </CenterCard>
      )
    case 'check_failed':
      return (
        <CenterCard>
          <ApiErrorNotice error={session.error} onRetry={() => void checkSession()} />
        </CenterCard>
      )
    case 'password_change':
      return <PasswordChangeRequired />
    case 'signed_out':
      return <SignedOut expired={session.expired} />
  }
}

function SignedOut({ expired }: { expired: boolean }) {
  const t = useTranslate()
  const [signingUp, setSigningUp] = useState(false)
  const firstAdmin = useQuery({ queryKey: FIRST_ADMIN_KEY, queryFn: firstAdminNeeded, retry: false })
  if (firstAdmin.isPending) {
    return (
      <CenterCard>
        <p className="text-note text-muted-foreground">{t('app.shell.checking')}</p>
      </CenterCard>
    )
  }
  if (firstAdmin.isError) {
    return (
      <CenterCard>
        <ApiErrorNotice error={firstAdmin.error} onRetry={() => void firstAdmin.refetch()} />
      </CenterCard>
    )
  }
  if (firstAdmin.data) return <FirstAdminForm onAdminExists={() => void firstAdmin.refetch()} />
  if (signingUp) return <SignupForm onBack={() => setSigningUp(false)} />
  return <LoginForm expired={expired} onSignUp={() => setSigningUp(true)} />
}

function LoginForm({ expired, onSignUp }: { expired: boolean; onSignUp: () => void }) {
  const t = useTranslate()
  const [username, setUsername] = useState('')
  const [password, setPassword] = useState('')
  const submit = useMutation({ mutationFn: () => login(username, password) })
  return (
    <CenterCard title={t('login.title')}>
      <Form onSubmit={() => submit.mutate()}>
        {expired && !submit.isError && <InlineNotice severity="warning" title={t('login.expired')} />}
        <Field label={t('login.username')}>
          {(id) => (
            <Input id={id} autoComplete="username" required value={username} onChange={(e) => setUsername(e.target.value)} />
          )}
        </Field>
        <Field label={t('login.password')}>
          {(id) => (
            <Input
              id={id}
              type="password"
              autoComplete="current-password"
              required
              value={password}
              onChange={(e) => setPassword(e.target.value)}
            />
          )}
        </Field>
        {submit.isError && <ApiErrorNotice error={submit.error} onRetry={() => submit.mutate()} />}
        <Button type="submit" size="lg" disabled={submit.isPending}>
          {submit.isPending ? t('login.submitting') : t('login.submit')}
        </Button>
        <Button type="button" variant="ghost" onClick={onSignUp}>
          {t('signup.open')}
        </Button>
      </Form>
    </CenterCard>
  )
}

function FirstAdminForm({ onAdminExists }: { onAdminExists: () => void }) {
  const t = useTranslate()
  const [username, setUsername] = useState('')
  const [password, setPassword] = useState('')
  const [installToken, setInstallToken] = useState('')
  const submit = useMutation({
    mutationFn: () => createFirstAdmin({ username, password, install_token: installToken.trim() }),
    onError: (error) => {
      if (error instanceof ApiError && error.code === 'first_admin_exists') onAdminExists()
    },
  })
  return (
    <CenterCard title={t('login.first_admin_title')}>
      <Form onSubmit={() => submit.mutate()}>
        <p className="text-note text-muted-foreground">{t('login.first_admin_body')}</p>
        <Field label={t('login.username')}>
          {(id) => (
            <Input id={id} autoComplete="username" required value={username} onChange={(e) => setUsername(e.target.value)} />
          )}
        </Field>
        <Field label={t('login.password')} hint={t('login.password_hint')}>
          {(id) => (
            <Input
              id={id}
              type="password"
              autoComplete="new-password"
              required
              value={password}
              onChange={(e) => setPassword(e.target.value)}
            />
          )}
        </Field>
        <Field label={t('login.install_token')} hint={t('login.install_token_hint')}>
          {(id) => (
            <Input
              id={id}
              autoComplete="off"
              spellCheck={false}
              required
              className="font-mono"
              value={installToken}
              onChange={(e) => setInstallToken(e.target.value)}
            />
          )}
        </Field>
        {submit.isError && <ApiErrorNotice error={submit.error} onRetry={() => submit.mutate()} />}
        <Button type="submit" size="lg" disabled={submit.isPending}>
          {submit.isPending ? t('login.submitting') : t('login.first_admin_submit')}
        </Button>
      </Form>
    </CenterCard>
  )
}

function PasswordChangeRequired() {
  const t = useTranslate()
  const leave = useMutation({ mutationFn: logout })
  return (
    <CenterCard title={t('login.password_change_title')}>
      <div className="flex flex-col gap-4">
        <p className="text-note text-muted-foreground">{t('login.password_change_body')}</p>
        {leave.isError && <ApiErrorNotice error={leave.error} onRetry={() => leave.mutate()} />}
        <Button variant="outline" disabled={leave.isPending} onClick={() => leave.mutate()}>
          {t('app.shell.logout')}
        </Button>
      </div>
    </CenterCard>
  )
}
