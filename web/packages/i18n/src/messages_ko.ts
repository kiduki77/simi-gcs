/**
 * Korean catalog. It is the source of the vocabulary: `MessageKey` is its key set and the English catalog must match it.
 * Keys are flat `<screen>.<name>` so grep finds them.
 */
export const ko = {
  'app.name': 'Simi GCS',
  'app.shell.empty_title': '화면 준비 중',
  'app.shell.empty_body': '운용, 계획, 검토 화면이 다음 단계에서 이 자리에 들어옵니다.',
  'common.close': '닫기',
  'basemap.unavailable': '오프라인 지도를 열지 못했습니다',
  'dev.map_scene.map': '지도',
  'dev.map_scene.scene': '3D 장면',
  'map.recenter': '기준 위치로',
  'map.zoom_in': '확대',
  'map.zoom_out': '축소',
  'map.basemap_picker': '배경지도 선택',
  'map.basemap_normal': '기본 지도',
  'map.basemap_satellite': '위성 지도',
  'map.start_location_title': '시작 위치',
  'map.start_location_none': '안 정함',
  'map.start_location_picked': '찍은 자리',
  'map.start_location_apply': '적용',
  'map.start_location_cancel': '취소',
  'map.start_location_clear': '지우기',
  'map.start_location_hint': '지도를 눌러 위치를 찍은 뒤 «적용»을 누르세요. 지도를 끌어서는 위치가 찍히지 않습니다.',
  'map.start_location_failed': '시작 위치를 바꾸지 못했습니다.',
  'time.just_now': '방금',
  'time.seconds_ago': '{n}초 전',
  'time.minutes_ago': '{n}분 전',
  'time.hours_ago': '{n}시간 전',
  'time.days_ago': '{n}일 전',
  'time.weeks_ago': '{n}주 전',
  'time.months_ago': '{n}개월 전',
} as const

export type MessageKey = keyof typeof ko
