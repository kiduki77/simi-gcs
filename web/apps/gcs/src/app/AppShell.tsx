import { connectStream, streamUrl, useGcsLost, useStreamStore } from '@simi/api-gcs/stream'
import { checkSession, logout, refreshSession, sessionLost, useSession, type Me } from '@simi/auth'
import { useTranslate } from '@simi/i18n'
import { Button, cn, Popover, PopoverContent, PopoverTrigger } from '@simi/ui'
import { Bell, CircleUser, LogOut, Settings, Users } from 'lucide-react'
import { useEffect, useState } from 'react'
import { Link, Navigate, NavLink, Outlet, useLocation } from 'react-router'
import { USERS_SETTINGS, UsersDialog } from '../settings/users/UsersDialog'
import { ApiErrorNotice } from './api_error'
import { CenterCard } from './CenterCard'
import { ErrorBoundary } from './ErrorBoundary'
import { SCREENS, screenAt } from './nav'

/** The frame of every signed-in screen. Anyone else is sent to the login screen and comes back afterwards. */
export function AppShell() {
  const t = useTranslate()
  const session = useSession()
  const location = useLocation()
  switch (session.kind) {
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
    case 'signed_out':
    case 'password_change': {
      const next = encodeURIComponent(`${location.pathname}${location.search}`)
      return <Navigate to={`/login?next=${next}`} replace />
    }
    case 'signed_in':
      return <SignedInShell me={session.me} />
  }
}

function SignedInShell({ me }: { me: Me }) {
  const t = useTranslate()
  const { pathname } = useLocation()
  const screen = screenAt(pathname)

  useEffect(
    () =>
      connectStream({
        url: streamUrl(window.location),
        onUnauthorized: sessionLost,
        // 4403 on a live session means the account now has to change its password; /me says so.
        onForbidden: () => void refreshSession().catch(() => undefined),
      }),
    [],
  )

  return (
    <div className="flex h-screen min-h-0 bg-background text-foreground">
      <nav
        aria-label={t('app.nav.label')}
        className="flex w-14 shrink-0 flex-col items-center gap-1 border-r border-border bg-sidebar py-2 text-sidebar-foreground"
      >
        {SCREENS.map(({ label, icon: Icon, to, prefix }) => (
          <NavLink key={prefix} to={to} className={() => railClass(screen?.prefix === prefix)}>
            <Icon aria-hidden size={20} />
            <span className="text-label">{t(label)}</span>
          </NavLink>
        ))}
        <div className="flex-1" />
        <button type="button" disabled title={t('app.shell.coming_soon')} className={railClass(false)}>
          <Settings aria-hidden size={20} />
          <span className="text-label">{t('app.nav.settings')}</span>
        </button>
        <AccountMenu me={me} />
      </nav>
      <div className="flex min-w-0 flex-1 flex-col">
        <header className="flex h-11 shrink-0 items-center gap-3 border-b border-border bg-card px-4">
          <h1 className="text-lg font-bold">{screen === undefined ? t('app.name') : t(screen.label)}</h1>
          <div className="flex-1" />
          <GcsStatus />
          <button
            type="button"
            disabled
            aria-label={t('app.shell.notifications')}
            title={t('app.shell.coming_soon')}
            className="flex size-8 items-center justify-center rounded-md text-muted-foreground disabled:opacity-50"
          >
            <Bell aria-hidden size={18} />
          </button>
        </header>
        <GcsLostBanner />
        <main className="relative min-h-0 min-w-0 flex-1">
          <ErrorBoundary resetKey={pathname}>
            <Outlet />
          </ErrorBoundary>
        </main>
        <UsersDialog me={me} />
      </div>
    </div>
  )
}

function railClass(selected: boolean): string {
  return cn(
    'flex w-11 flex-col items-center gap-0.5 rounded-[10px] py-1.5 transition-colors disabled:opacity-50',
    selected ? 'bg-primary/10 text-primary' : 'text-muted-foreground hover:bg-accent hover:text-accent-foreground',
  )
}

function GcsStatus() {
  const t = useTranslate()
  const lost = useGcsLost()
  const heard = useStreamStore((state) => state.frame !== null)
  const label = lost ? t('app.shell.gcs_lost') : heard ? t('app.shell.gcs_live') : t('app.shell.checking')
  return (
    <span role="status" className="flex items-center gap-1.5 text-note text-muted-foreground">
      <span
        aria-hidden
        className={cn('size-2.5 rounded-full', lost ? 'bg-alarm' : heard ? 'bg-ok' : 'bg-muted-foreground/50')}
      />
      {label}
    </span>
  )
}

function GcsLostBanner() {
  const t = useTranslate()
  if (!useGcsLost()) return null
  return (
    <div className="shrink-0 border-b border-alarm/40 bg-alarm px-4 py-2 text-white" role="alert">
      <p className="text-note font-bold">{t('app.shell.gcs_lost')}</p>
      <p className="text-caption">{t('app.shell.gcs_lost_detail')}</p>
    </div>
  )
}

function AccountMenu({ me }: { me: Me }) {
  const t = useTranslate()
  const [error, setError] = useState<unknown>(null)
  const [busy, setBusy] = useState(false)
  const leave = async () => {
    setBusy(true)
    setError(null)
    try {
      await logout()
    } catch (failure) {
      setError(failure)
      setBusy(false)
    }
  }
  return (
    <Popover>
      <PopoverTrigger className={railClass(false)}>
        <CircleUser aria-hidden size={20} />
        <span className="text-label">{t('app.nav.account')}</span>
      </PopoverTrigger>
      <PopoverContent side="right" align="end" className="flex w-64 flex-col gap-3">
        <div className="flex flex-col">
          <span className="text-sm font-bold">{me.username}</span>
          <span className="text-note text-muted-foreground">
            {t(me.role === 'admin' ? 'app.shell.role_admin' : 'app.shell.role_operator')}
          </span>
        </div>
        {me.role === 'admin' && <ManageUsersLink />}
        {error !== null && <ApiErrorNotice error={error} onRetry={() => void leave()} />}
        <Button variant="outline" disabled={busy} onClick={() => void leave()}>
          <LogOut aria-hidden />
          {t('app.shell.logout')}
        </Button>
      </PopoverContent>
    </Popover>
  )
}

/** The admin's shortcut to the users (docs/ia.md 7절 결정 1). */
function ManageUsersLink() {
  const t = useTranslate()
  const { pathname, search } = useLocation()
  const params = new URLSearchParams(search)
  params.set('settings', USERS_SETTINGS)
  return (
    <Button variant="outline" asChild>
      <Link to={{ pathname, search: `?${params.toString()}`, hash: 'users' }}>
        <Users aria-hidden />
        {t('users.manage')}
      </Link>
    </Button>
  )
}
