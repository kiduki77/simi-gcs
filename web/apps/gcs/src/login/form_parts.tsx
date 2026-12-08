import { Label } from '@simi/ui'
import { useId, type FormEvent, type ReactNode } from 'react'

export function Form({ onSubmit, children }: { onSubmit: () => void; children: ReactNode }) {
  const submit = (event: FormEvent) => {
    event.preventDefault()
    onSubmit()
  }
  return (
    <form className="flex flex-col gap-4" onSubmit={submit}>
      {children}
    </form>
  )
}

/** A labelled input. `error` replaces the hint and is announced with the input. */
export function Field({
  label,
  hint,
  error,
  children,
}: {
  label: string
  hint?: string
  error?: string
  children: (id: string, describedBy: string | undefined) => ReactNode
}) {
  const id = useId()
  const noteId = `${id}-note`
  const note = error ?? hint
  return (
    <div className="flex flex-col gap-1.5">
      <Label htmlFor={id}>{label}</Label>
      {children(id, note === undefined ? undefined : noteId)}
      {note !== undefined && (
        <p id={noteId} className={error === undefined ? 'text-caption text-muted-foreground' : 'text-caption text-alarm'}>
          {note}
        </p>
      )}
    </div>
  )
}
