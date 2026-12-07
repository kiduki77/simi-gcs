import { Component, type ErrorInfo, type ReactNode } from 'react'

interface ErrorBoundaryProps {
  readonly children: ReactNode
}

interface ErrorBoundaryState {
  readonly error: Error | null
}

export class ErrorBoundary extends Component<ErrorBoundaryProps, ErrorBoundaryState> {
  public state: ErrorBoundaryState = { error: null }

  public static getDerivedStateFromError(error: Error): ErrorBoundaryState {
    return { error }
  }

  public componentDidCatch(error: Error, info: ErrorInfo): void {
    console.error('Unhandled application render error', error, info)
  }

  public render(): ReactNode {
    if (this.state.error) {
      return (
        <main className="flex min-h-screen items-center justify-center bg-slate-950 p-6 text-slate-200">
          <section className="max-w-lg rounded-lg border border-red-500/40 bg-slate-900 p-6 shadow-xl">
            <h1 className="text-lg font-bold text-red-300">Unable to render the ground station</h1>
            <p className="mt-2 text-sm text-slate-400">Reload the application. If this continues, check the browser console.</p>
          </section>
        </main>
      )
    }

    return this.props.children
  }
}
