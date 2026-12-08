import '@testing-library/jest-dom/vitest'

// jsdom lacks ResizeObserver, which OpenLayers needs to build a map; the map never draws here (no canvas).
globalThis.ResizeObserver ??= class {
  observe() {}
  unobserve() {}
  disconnect() {}
}
