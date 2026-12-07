import { lazy, Suspense } from 'react'

// Loaded on demand so OpenLayers and three stay out of the shell bundle.
const MapScenePreview = lazy(async () => ({ default: (await import('./MapScenePreview')).MapScenePreview }))

export function LazyMapScenePreview() {
  return (
    <Suspense fallback={null}>
      <MapScenePreview />
    </Suspense>
  )
}
