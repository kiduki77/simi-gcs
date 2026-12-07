import { StrictMode } from 'react'
import { createRoot } from 'react-dom/client'
import { LanguageProvider } from '@simi/i18n'
import { ErrorBoundary } from '@simi/ui'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { createBrowserRouter, RouterProvider } from 'react-router'
import { BASENAME, routes } from './routes'
import './index.css'

const queryClient = new QueryClient()
const router = createBrowserRouter(routes, { basename: BASENAME })

const root = document.getElementById('root')
if (root === null) throw new Error('index.html has no #root element')

createRoot(root).render(
  <StrictMode>
    <ErrorBoundary>
      <QueryClientProvider client={queryClient}>
        <LanguageProvider language="ko">
          <RouterProvider router={router} />
        </LanguageProvider>
      </QueryClientProvider>
    </ErrorBoundary>
  </StrictMode>,
)
