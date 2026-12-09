// Module hooks that let Node run the old GCS frontend's plain TypeScript modules in place: `@/` maps to
// the old `frontend/src/`, extensionless imports get `.ts`, and the few browser-only modules the plan
// code imports but the dump never calls are replaced by stubs.

import { existsSync } from 'node:fs'
import { pathToFileURL } from 'node:url'

let src = ''

export function initialize(data) {
  src = data.src
}

const STUBS = {
  zustand: `export function create(init) {
    let state
    const get = () => state
    const set = (part) => { state = { ...state, ...(typeof part === 'function' ? part(state) : part) } }
    state = init(set, get)
    return Object.assign(() => state, { getState: get })
  }`,
  '@/i18n/translate': `export const translate = () => ''
    export const formatMessage = (text) => text
    export const hasMessage = () => false`,
  '@/i18n/active_language': `export const activeLanguage = () => 'ko'`,
}

function typescriptFile(path) {
  for (const candidate of [`${path}.ts`, `${path}/index.ts`, path]) {
    if (existsSync(candidate)) return pathToFileURL(candidate).href
  }
  return null
}

export async function resolve(specifier, context, next) {
  if (specifier in STUBS) return { url: `stub:${specifier}`, shortCircuit: true }
  if (specifier.startsWith('@/')) {
    const url = typescriptFile(`${src}/${specifier.slice(2)}`)
    if (url === null) throw new Error(`old frontend has no module ${specifier}`)
    return { url, shortCircuit: true }
  }
  if (specifier.startsWith('.') && context.parentURL?.startsWith('file:')) {
    const url = typescriptFile(new URL(specifier, context.parentURL).pathname.replace(/^\/([A-Za-z]:)/, '$1'))
    if (url !== null) return { url, shortCircuit: true }
  }
  return next(specifier, context)
}

export async function load(url, context, next) {
  if (url.startsWith('stub:')) {
    return { format: 'module', source: STUBS[url.slice(5)], shortCircuit: true }
  }
  return next(url, context)
}
