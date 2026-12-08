import type { RouteObject } from 'react-router'
import { AppFrame, EmptyScreen } from './AppFrame'
import { ModelsScreen } from './ai/ModelsScreen'
import { LazyMapScenePreview } from './dev/LazyMapScenePreview'

export const BASENAME = '/gcs'

export const routes: RouteObject[] = [
  {
    path: '/',
    element: <AppFrame />,
    children: [
      { index: true, element: <EmptyScreen /> },
      { path: 'ai/models', element: <ModelsScreen /> },
      { path: 'dev/map-scene', element: <LazyMapScenePreview /> },
      { path: '*', element: <EmptyScreen /> },
    ],
  },
]
