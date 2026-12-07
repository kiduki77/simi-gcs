import { useTranslate } from '@simi/i18n'
import { Outlet } from 'react-router'

/** The frame every screen sits in: a fixed sidebar beside the full-bleed map area (DESIGN.md Layout). */
export function AppFrame() {
  const t = useTranslate()
  return (
    <div className="flex h-screen min-h-0 bg-background text-foreground">
      <aside className="flex w-[420px] shrink-0 flex-col border-r border-border bg-sidebar text-sidebar-foreground">
        <header className="flex h-14 shrink-0 items-center border-b border-border px-4">
          <h1 className="text-xl font-bold">{t('app.name')}</h1>
        </header>
        <div className="min-h-0 flex-1" />
      </aside>
      <main className="relative min-w-0 flex-1">
        <Outlet />
      </main>
    </div>
  )
}

export function EmptyScreen() {
  const t = useTranslate()
  return (
    <section className="flex h-full items-center justify-center p-6">
      <div className="max-w-md rounded-xl border border-border bg-card p-6 text-card-foreground">
        <h2 className="text-xl font-bold">{t('app.shell.empty_title')}</h2>
        <p className="mt-2 text-note text-muted-foreground">{t('app.shell.empty_body')}</p>
      </div>
    </section>
  )
}
