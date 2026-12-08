import { Navigate, type RouteObject } from 'react-router'
import { ModelsScreen } from './ai/ModelsScreen'
import { AppShell } from './app/AppShell'
import { EmptyScreen } from './app/EmptyScreen'
import { FIRST_SCREEN } from './app/nav'
import { LazyMapScenePreview } from './dev/LazyMapScenePreview'
import { LoginScreen } from './login/LoginScreen'
import { VehiclesScreen } from './vehicles/VehiclesScreen'

export const BASENAME = '/gcs'

export const routes: RouteObject[] = [
  { path: '/login', element: <LoginScreen /> },
  {
    path: '/',
    element: <AppShell />,
    children: [
      { index: true, element: <Navigate to={FIRST_SCREEN} replace /> },
      { path: 'vehicles', element: <VehiclesScreen /> },
      { path: 'ai/models', element: <ModelsScreen /> },
      { path: 'dev/map-scene', element: <LazyMapScenePreview /> },
      { path: '*', element: <EmptyScreen /> },
    ],
  },
]
