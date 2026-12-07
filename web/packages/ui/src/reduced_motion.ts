/** OS에서 움직임 줄이기를 켰는지. 켰으면 재생·이동 애니메이션을 건너뛴다. */
export function prefersReducedMotion(): boolean {
  return window.matchMedia('(prefers-reduced-motion: reduce)').matches
}
