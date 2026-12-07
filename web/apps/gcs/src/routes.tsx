import type { RouteObject } from 'react-router'
import { AppFrame, EmptyScreen } from './AppFrame'

export const BASENAME = '/gcs'

export const routes: RouteObject[] = [
  {
    path: '/',
    element: <AppFrame />,
    children: [
      { index: true, element: <EmptyScreen /> },
      { path: '*', element: <EmptyScreen /> },
    ],
  },
]
