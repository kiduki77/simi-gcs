/**
 * 지도 마커를 스냅샷 사이로 보간하는 계산. 지도를 모르고 숫자만 받는다.
 * 서버 텔레메트리는 0.5초 주기라 좌표를 바로 꽂으면 기체가 초당 두 번 순간이동한다.
 */

/** 두 스냅샷 사이를 메우는 시간(ms). 디자인 값이 아니라 서버 스냅샷 주기라서 motion_tokens에 두지 않았다. */
export const SNAPSHOT_PERIOD_MS = 500

/**
 * 마커 한 대의 이동. 좌표는 EPSG:3857(m) 가정이지만 등간격 직선 보간이 성립하면 무엇이든 된다.
 * x·y는 지금 그리는 값이며 다음 이동의 출발점이 된다(가던 중이면 그 자리에서 이어서).
 */
export interface MarkerTween {
  readonly fromX: number
  readonly fromY: number
  readonly toX: number
  readonly toY: number
  readonly x: number
  readonly y: number
  readonly startedAt: number
  readonly durationMs: number
}

/** 흐른 시간을 0..1로 접는다. durationMs가 0이면(감소모션) 바로 끝난 것으로 처리한다. */
export function progressOf(elapsedMs: number, durationMs: number): number {
  if (durationMs <= 0 || elapsedMs >= durationMs) return 1
  if (elapsedMs <= 0) return 0
  return elapsedMs / durationMs
}

/** 끝에서는 계산하지 않고 목표를 그대로 돌려준다(부동소수점 오차로 isSettled 등식이 안 맞는 것 방지). */
export function interpolate(from: number, to: number, t: number): number {
  if (t >= 1) return to
  if (t <= 0) return from
  return from + (to - from) * t
}

/** 새 목표로 이동 시작. previous가 없으면(처음 보는 기체) 보간 없이 꽂는다(다른 기체 자리에서 날아오는 것 방지). */
export function beginTween(
  previous: MarkerTween | null,
  toX: number,
  toY: number,
  startedAt: number,
  durationMs: number,
): MarkerTween {
  const fromX = previous === null ? toX : previous.x
  const fromY = previous === null ? toY : previous.y
  return {
    fromX,
    fromY,
    toX,
    toY,
    x: interpolate(fromX, toX, progressOf(0, durationMs)),
    y: interpolate(fromY, toY, progressOf(0, durationMs)),
    startedAt,
    durationMs,
  }
}

/** 지금 시각에서 그릴 위치로 옮긴다. */
export function advanceTween(tween: MarkerTween, now: number): MarkerTween {
  const t = progressOf(now - tween.startedAt, tween.durationMs)
  return {
    ...tween,
    x: interpolate(tween.fromX, tween.toX, t),
    y: interpolate(tween.fromY, tween.toY, t),
  }
}

/** 더 움직일 것이 없는지. rAF 루프를 멈춰도 되는지 판정한다. */
export function isSettled(tween: MarkerTween): boolean {
  return tween.x === tween.toX && tween.y === tween.toY
}

/**
 * 목표 방위를 이전에 그린 각에 가장 가까운 등가각(누적각)으로 바꾼다.
 * 359도에서 1도로 갈 때 그대로 이으면 358도를 거꾸로 도는 틀린 그림이 된다.
 */
export function unwrapAngle(previousUnwrapped: number, targetDeg: number): number {
  const delta = (((targetDeg - previousUnwrapped + 180) % 360) + 360) % 360 - 180
  return previousUnwrapped + delta
}
