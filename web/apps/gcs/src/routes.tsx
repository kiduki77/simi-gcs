import type { RouteObject } from 'react-router'
import { AppFrame, EmptyScreen } from './AppFrame'
import { LazyMapScenePreview } from './dev/LazyMapScenePreview'

export const BASENAME = '/gcs'

export const routes: RouteObject[] = [
  {
    path: '/',
    element: <AppFrame />,
    children: [
      { index: true, element: <EmptyScreen /> },
      { path: 'dev/map-scene', element: <LazyMapScenePreview /> },
      { path: '*', element: <EmptyScreen /> },
    ],
  },
]
