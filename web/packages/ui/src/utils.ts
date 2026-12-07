import { type ClassValue, clsx } from "clsx"
import { extendTailwindMerge } from "tailwind-merge"

/**
 * tailwind-merge에 저장소 고유 font-size 토큰(text-label, text-caption, text-note)을 알려 준다.
 * 모르는 text-*는 전부 색으로 분류돼 같은 cn() 안의 text-slate-500과 충돌해 나중 것만 남는다.
 */
const twMerge = extendTailwindMerge({
  extend: {
    classGroups: {
      "font-size": [{ text: ["label", "caption", "note"] }],
    },
  },
})

export function cn(...inputs: ClassValue[]) {
  return twMerge(clsx(inputs))
}
