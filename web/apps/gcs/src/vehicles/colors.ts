import type { components } from '@simi/api-fleet'

export type VehicleColor = components['schemas']['VehicleColor']

/** The eight vehicle identity colors (DESIGN.md drone-blue..drone-red), in the order the server picks free ones. */
export const VEHICLE_COLORS: Readonly<Record<VehicleColor, string>> = {
  blue: '#3B82F6',
  emerald: '#10B981',
  purple: '#8B5CF6',
  orange: '#F97316',
  pink: '#EC4899',
  cyan: '#06B6D4',
  yellow: '#EAB308',
  red: '#EF4444',
}

export const VEHICLE_COLOR_ORDER = Object.keys(VEHICLE_COLORS) as readonly VehicleColor[]

/** An unregistered vehicle has no identity color. */
export const UNREGISTERED_COLOR = '#94A3B8'
