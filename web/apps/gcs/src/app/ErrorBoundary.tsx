import { useTranslate } from '@simi/i18n'
import { Button } from '@simi/ui'
import { Component, type ErrorInfo, type ReactNode } from 'react'

interface Props {
  readonly children: ReactNode
  /** A new value clears a caught error, so moving to another screen leaves a crashed one behind. */
  readonly resetKey?: string
}

interface State {
  readonly error: Error | null
  readonly resetKey: string | undefined
}

/** Catches a render error in its subtree and shows a reload card in place of it. */
export class ErrorBoundary extends Component<Props, State> {
  state: State = { error: null, resetKey: this.props.resetKey }

  static getDerivedStateFromError(error: Error): Partial<State> {
    return { error }
  }

  static getDerivedStateFromProps(props: Props, state: State): Partial<State> | null {
    return props.resetKey === state.resetKey ? null : { error: null, resetKey: props.resetKey }
  }

  componentDidCatch(error: Error, info: ErrorInfo): void {
    console.error('screen render failed', error, info.componentStack)
  }

  render(): ReactNode {
    return this.state.error === null ? this.props.children : <CrashCard />
  }
}

function CrashCard() {
  const t = useTranslate()
  return (
    <section role="alert" className="flex h-full min-h-60 items-center justify-center p-6">
      <div className="max-w-md rounded-xl border border-alarm/25 bg-card p-6 text-card-foreground shadow-xl">
        <h2 className="text-lg font-bold text-alarm">{t('app.crash.title')}</h2>
        <p className="mt-2 text-note text-muted-foreground">{t('app.crash.body')}</p>
        <Button className="mt-4" onClick={() => window.location.reload()}>
          {t('app.crash.reload')}
        </Button>
      </div>
    </section>
  )
}
