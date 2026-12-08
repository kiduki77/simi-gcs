/**
 * What the operations screen keeps across frames: identity colors and track tails. It follows the stream store
 * while the screen is open.
 */
import { useStreamStore, type OpsFrame } from '@simi/api-gcs/stream'
import { create } from 'zustand'
import { extendTrails, type Trails } from './map/trail'
import { assignColors, type ColorAssignment } from './vehicles/colors'

interface OpsViewState {
  readonly colors: ColorAssignment
  readonly trails: Trails
}

export const useOpsView = create<OpsViewState>(() => ({ colors: new Map(), trails: new Map() }))

function take(frame: OpsFrame) {
  useOpsView.setState((state) => ({
    colors: assignColors(
      state.colors,
      frame.vehicles.map((vehicle) => vehicle.sysid),
    ),
    trails: extendTrails(state.trails, frame.vehicles),
  }))
}

/** Folds every new frame into the view until the returned function is called. */
export function followStream(): () => void {
  const current = useStreamStore.getState().frame
  if (current !== null) take(current)
  return useStreamStore.subscribe((state, previous) => {
    if (state.frame !== null && state.frame !== previous.frame) take(state.frame)
  })
}
