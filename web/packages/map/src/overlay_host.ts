/**
 * OpenLayers Overlay에 주는 껍데기 노드. React가 만들지 않는다.
 * Overlay는 받은 노드를 자기 DOM으로 옮기므로 React 노드를 주면 항목 제거 시 NotFoundError가 난다.
 */

/** 그 키의 껍데기. 없으면 만들어 담는다. 수명은 이 Map을 가진 쪽이 정한다. */
export function overlayHost(hosts: Map<string, HTMLDivElement>, key: string): HTMLDivElement {
  const existing = hosts.get(key)
  if (existing) return existing
  const created = document.createElement('div')
  hosts.set(key, created)
  return created
}
