/**
 * 3D 재생용 궤적(미터 좌표계의 자세 있는 점열).
 * Web Mercator는 위도에 따라 수평 거리가 늘어나 고도(m)와 축척이 달라지므로, 원점 기준 동/북 미터로 변환해 쓴다.
 */
/** One recorded telemetry sample, as much of it as the 3D replay reads. */
export interface TrackPoint {
  readonly observedAtIso: string
  readonly lat: number | null
  readonly lon: number | null
  readonly altRelM: number | null
  readonly rollRad: number | null
  readonly pitchRad: number | null
  readonly yawRad: number | null
}

const METERS_PER_DEGREE_LAT = 110_540
const METERS_PER_DEGREE_LON = 111_320

export interface GeographicOrigin {
  readonly lat: number
  readonly lon: number
}

export interface LocalMeters {
  readonly east: number
  readonly north: number
}

export interface PoseSample extends LocalMeters {
  readonly tMs: number
  readonly up: number
  readonly rollRad: number
  readonly pitchRad: number
  readonly yawRad: number
}

export interface ReplayTrack3D {
  readonly origin: GeographicOrigin
  readonly samples: readonly PoseSample[]
}

export function toLocalMeters(origin: GeographicOrigin, lat: number, lon: number): LocalMeters {
  const latitudeRadians = (origin.lat * Math.PI) / 180
  return {
    east: (lon - origin.lon) * METERS_PER_DEGREE_LON * Math.cos(latitudeRadians),
    north: (lat - origin.lat) * METERS_PER_DEGREE_LAT,
  }
}

export function fromLocalMeters(
  origin: GeographicOrigin,
  east: number,
  north: number,
): GeographicOrigin {
  const latitudeRadians = (origin.lat * Math.PI) / 180
  return {
    lat: origin.lat + north / METERS_PER_DEGREE_LAT,
    lon: origin.lon + east / (METERS_PER_DEGREE_LON * Math.cos(latitudeRadians)),
  }
}

/** 두 각(rad) 사이를 짧은 쪽으로 보간. 아니면 359°에서 1°로 갈 때 한 바퀴 돈다. */
export function lerpAngle(from: number, to: number, t: number): number {
  const twoPi = Math.PI * 2
  let delta = (to - from) % twoPi
  if (delta > Math.PI) delta -= twoPi
  if (delta < -Math.PI) delta += twoPi
  return from + delta * t
}

function isFiniteNumber(value: number | null | undefined): value is number {
  return typeof value === 'number' && Number.isFinite(value)
}

export function buildReplayTrack(points: readonly TrackPoint[]): ReplayTrack3D | null {
  const located = points.filter(
    (point): point is TrackPoint & { lat: number; lon: number } =>
      point.lat !== null && point.lon !== null,
  )
  const first = located[0]
  if (first === undefined || located.length < 2) return null
  const origin: GeographicOrigin = { lat: first.lat, lon: first.lon }

  const samples: PoseSample[] = []
  let roll = 0
  let pitch = 0
  let yaw = 0
  for (const point of located) {
    const tMs = Date.parse(point.observedAtIso)
    if (Number.isNaN(tMs)) continue
    // 빠진 자세는 직전 값을 잇는다. NaN 회전이 들어가면 mesh가 사라진다.
    if (isFiniteNumber(point.rollRad)) roll = point.rollRad
    if (isFiniteNumber(point.pitchRad)) pitch = point.pitchRad
    if (isFiniteNumber(point.yawRad)) yaw = point.yawRad
    samples.push({
      tMs,
      ...toLocalMeters(origin, point.lat, point.lon),
      up: isFiniteNumber(point.altRelM) ? point.altRelM : 0,
      rollRad: roll,
      pitchRad: pitch,
      yawRad: yaw,
    })
  }
  return samples.length < 2 ? null : { origin, samples }
}

export function poseAt(track: ReplayTrack3D, cursorMs: number | null): PoseSample | null {
  const samples = track.samples
  const first = samples[0]
  const last = samples[samples.length - 1]
  if (first === undefined || last === undefined) return null
  if (cursorMs === null || cursorMs <= first.tMs) return first
  if (cursorMs >= last.tMs) return last

  // 이분 탐색. 6천 점을 프레임마다 훑으면 프레임 예산을 쓴다.
  let low = 0
  let high = samples.length - 1
  while (high - low > 1) {
    const mid = (low + high) >> 1
    const sample = samples[mid]
    if (sample === undefined) break
    if (sample.tMs <= cursorMs) low = mid
    else high = mid
  }
  const before = samples[low]
  const after = samples[high]
  if (before === undefined || after === undefined) return first
  const width = after.tMs - before.tMs
  const t = width <= 0 ? 0 : (cursorMs - before.tMs) / width
  return {
    tMs: cursorMs,
    east: before.east + (after.east - before.east) * t,
    north: before.north + (after.north - before.north) * t,
    up: before.up + (after.up - before.up) * t,
    rollRad: lerpAngle(before.rollRad, after.rollRad, t),
    pitchRad: lerpAngle(before.pitchRad, after.pitchRad, t),
    yawRad: lerpAngle(before.yawRad, after.yawRad, t),
  }
}

export function travelledSegments(track: ReplayTrack3D, cursorMs: number | null): number {
  const samples = track.samples
  const first = samples[0]
  const last = samples[samples.length - 1]
  if (first === undefined || last === undefined) return 0
  if (cursorMs === null || cursorMs <= first.tMs) return 0
  if (cursorMs >= last.tMs) return samples.length - 1

  let low = 0
  let high = samples.length - 1
  while (high - low > 1) {
    const mid = (low + high) >> 1
    const sample = samples[mid]
    if (sample === undefined) break
    if (sample.tMs <= cursorMs) low = mid
    else high = mid
  }
  return low + 1
}
