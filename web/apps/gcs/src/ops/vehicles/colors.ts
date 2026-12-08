/**
 * Identity colors. A vehicle keeps its color while it stays in the frame, and a new vehicle takes the first color no
 * present vehicle holds (spec OPS-25; counting vehicles reused taken colors). Registry colors replace this once
 * the fleet registry reaches the frame. Gray is never an identity color: it means a lost link.
 */
export const VEHICLE_COLORS = [
  '#2563eb',
  '#ea580c',
  '#16a34a',
  '#9333ea',
  '#db2777',
  '#0891b2',
  '#ca8a04',
  '#4f46e5',
] as const

export const LOST_COLOR = '#6b7280'

export type ColorAssignment = ReadonlyMap<number, string>

export function assignColors(previous: ColorAssignment, sysids: readonly number[]): ColorAssignment {
  const next = new Map<number, string>()
  for (const sysid of sysids) {
    const kept = previous.get(sysid)
    if (kept !== undefined) next.set(sysid, kept)
  }
  const taken = new Set(next.values())
  for (const sysid of [...sysids].sort((a, b) => a - b)) {
    if (next.has(sysid)) continue
    const free = VEHICLE_COLORS.find((color) => !taken.has(color))
    // More vehicles than colors: reuse by sysid rather than leave a vehicle without one.
    const color = free ?? VEHICLE_COLORS[sysid % VEHICLE_COLORS.length] ?? VEHICLE_COLORS[0]
    next.set(sysid, color)
    taken.add(color)
  }
  return next
}
