import type { ReactNode } from 'react'

/** Login and first-run screens: one card in the middle, no app frame (docs/ia.md 2절). */
export function CenterCard({ title, children }: { title?: string; children: ReactNode }) {
  return (
    <main className="flex min-h-screen items-center justify-center bg-background p-6 text-foreground">
      <section className="w-full max-w-sm rounded-xl border border-border bg-card p-6 text-card-foreground shadow-xl">
        {title !== undefined && <h1 className="mb-4 text-xl font-bold">{title}</h1>}
        {children}
      </section>
    </main>
  )
}
