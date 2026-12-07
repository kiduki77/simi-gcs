/**
 * 지도 위 떠 있는 카드(motion.div drag + re-resizable)의 리사이즈 손잡이 규칙. 현재는 캡처 카드가 쓴다.
 * 같은 조합의 카드를 새로 만들면 같은 함정에 빠지므로 규칙을 여기 둔다.
 */

/** 손잡이를 상자 안쪽으로 들이고 덮개(조준면 등) 위로 올린다. */
export const RESIZE_HANDLE_STYLES = {
  top: { top: 0, zIndex: 30 },
  right: { right: 0, zIndex: 30 },
  bottom: { bottom: 0, zIndex: 30 },
  left: { left: 0, zIndex: 30 },
  topRight: { top: 0, right: 0, zIndex: 30 },
  bottomRight: { right: 0, bottom: 0, zIndex: 30 },
  bottomLeft: { bottom: 0, left: 0, zIndex: 30 },
  topLeft: { top: 0, left: 0, zIndex: 30 },
} as const

/** 우·하·우하만 쓴다. re-resizable은 크기만 바꾸고 원점은 두므로 왼쪽·위로 늘리면 카드가 밀려난다. */
export const RESIZE_ENABLE_CORNER = {
  top: false,
  right: true,
  bottom: true,
  left: false,
  topRight: false,
  bottomRight: true,
  bottomLeft: false,
  topLeft: false,
} as const

/** 손잡이 칸을 채우는 요소. corner면 잡을 곳을 보이게 그린다. onPointerDown을 끊는 것이 존재 이유. */
function ResizeGrip({ corner = false }: { corner?: boolean }) {
  return (
    <div
      className="absolute inset-0 flex items-end justify-end"
      onPointerDown={(e) => e.stopPropagation()}
    >
      {corner && (
        <div className="m-1 h-3 w-3 rounded-br border-b-2 border-r-2 border-slate-500 opacity-50 transition-opacity hover:opacity-100" />
      )}
    </div>
  )
}

/** 여덟 손잡이에 같은 요소를 쓴다. 보이는 표시는 우하 모서리 하나뿐. */
export const RESIZE_HANDLES = {
  top: <ResizeGrip />,
  right: <ResizeGrip />,
  bottom: <ResizeGrip />,
  left: <ResizeGrip />,
  topRight: <ResizeGrip />,
  bottomRight: <ResizeGrip corner />,
  bottomLeft: <ResizeGrip />,
  topLeft: <ResizeGrip />,
}
