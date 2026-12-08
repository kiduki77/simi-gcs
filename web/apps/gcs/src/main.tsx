import { StrictMode } from 'react'
import { createRoot } from 'react-dom/client'
import { useSessionStore } from '@simi/auth'
import { LanguageProvider } from '@simi/i18n'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { createBrowserRouter, RouterProvider } from 'react-router'
import { ErrorBoundary } from './app/ErrorBoundary'
import { BASENAME, routes } from './routes'
import './index.css'

const queryClient = new QueryClient()
const router = createBrowserRouter(routes, { basename: BASENAME })

// Nothing read under one account may show under the next.
useSessionStore.subscribe(({ session }) => {
  if (session.kind === 'signed_out') queryClient.clear()
})

const root = document.getElementById('root')
if (root === null) throw new Error('index.html has no #root element')

createRoot(root).render(
  <StrictMode>
    <LanguageProvider language="ko">
      <ErrorBoundary>
        <QueryClientProvider client={queryClient}>
          <RouterProvider router={router} />
        </QueryClientProvider>
      </ErrorBoundary>
    </LanguageProvider>
  </StrictMode>,
)
