import type { MessageKey } from '@simi/i18n'
import { BrainCircuit, History, Plane, Radar, Route, type LucideIcon } from 'lucide-react'

/** One screen on the rail (docs/ia.md 2절 앱 틀). `prefix` claims every path under it. */
export interface Screen {
  readonly label: MessageKey
  readonly icon: LucideIcon
  readonly to: string
  readonly prefix: string
}

/** The five screens, top to bottom. Settings and the account sit apart at the rail's foot. */
export const SCREENS: readonly Screen[] = [
  { label: 'app.nav.ops', icon: Radar, to: '/ops', prefix: '/ops' },
  { label: 'app.nav.plan', icon: Route, to: '/plan', prefix: '/plan' },
  { label: 'app.nav.review', icon: History, to: '/review', prefix: '/review' },
  { label: 'app.nav.vehicles', icon: Plane, to: '/vehicles', prefix: '/vehicles' },
  { label: 'app.nav.ai', icon: BrainCircuit, to: '/ai/models', prefix: '/ai' },
]

export const FIRST_SCREEN = '/ops'

export function screenAt(pathname: string): Screen | undefined {
  return SCREENS.find((screen) => pathname === screen.prefix || pathname.startsWith(`${screen.prefix}/`))
}
