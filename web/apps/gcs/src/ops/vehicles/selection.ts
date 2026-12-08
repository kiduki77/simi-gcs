/**
 * Which vehicles the operator picked. `focus` is the one the inspector shows; `selected` is what later command
 * targets read. A plain pick replaces the selection, an additive pick (Shift) toggles one vehicle.
 */
import { create } from 'zustand'

/** A request to bring one vehicle into view. `seq` makes a repeated request for the same vehicle count again. */
export interface ShowRequest {
  readonly sysid: number
  readonly seq: number
}

interface SelectionState {
  readonly selected: readonly number[]
  readonly focus: number | null
  readonly show: ShowRequest | null
}

export const useSelection = create<SelectionState>(() => ({ selected: [], focus: null, show: null }))

export function pick(sysid: number, additive: boolean): void {
  useSelection.setState((state) => {
    if (!additive) return { selected: [sysid], focus: sysid }
    if (!state.selected.includes(sysid)) return { selected: [...state.selected, sysid], focus: sysid }
    const selected = state.selected.filter((one) => one !== sysid)
    return { selected, focus: state.focus === sysid ? (selected.at(-1) ?? null) : state.focus }
  })
}

/** Picks one vehicle and asks the map to bring it into view. */
export function pickAndShow(sysid: number): void {
  useSelection.setState((state) => ({
    selected: [sysid],
    focus: sysid,
    show: { sysid, seq: (state.show?.seq ?? 0) + 1 },
  }))
}

export function clearSelection(): void {
  useSelection.setState({ selected: [], focus: null })
}
