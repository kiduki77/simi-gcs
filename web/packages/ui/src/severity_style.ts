/** One severity picks the icon and accent color, shared by inline notices and (later) toasts and the inbox. */
import { CircleAlert, CircleCheck, Info, TriangleAlert, type LucideIcon } from 'lucide-react'

export type NoticeSeverity = 'critical' | 'warning' | 'notice' | 'success'

export interface SeverityStyle {
  readonly Icon: LucideIcon
  readonly accent: string
}

const SEVERITY_STYLES: Record<NoticeSeverity, SeverityStyle> = {
  critical: { Icon: CircleAlert, accent: 'text-alarm' },
  warning: { Icon: TriangleAlert, accent: 'text-caution' },
  notice: { Icon: Info, accent: 'text-notice-link' },
  success: { Icon: CircleCheck, accent: 'text-ok' },
}

export function severityStyle(severity: NoticeSeverity): SeverityStyle {
  return SEVERITY_STYLES[severity]
}
