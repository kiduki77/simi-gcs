import { useTranslate } from '@simi/i18n'

/** The place of a screen that a later PR builds. */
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
