/**
 * 글자를 클립보드에 복사하고 1.5초간 복사됨을 표시한다.
 * 클립보드가 없는 환경(비보안 컨텍스트, jsdom)에서는 조용히 넘어간다(값은 화면에도 보이므로).
 */
import { useCallback, useEffect, useRef, useState } from 'react'

const COPIED_MS = 1_500

export function useCopyToClipboard(): { copied: boolean; copy: (text: string) => Promise<void> } {
  const [copied, setCopied] = useState(false)
  const timer = useRef<number | null>(null)

  useEffect(
    () => () => {
      if (timer.current !== null) window.clearTimeout(timer.current)
    },
    [],
  )

  const copy = useCallback(async (text: string) => {
    if (timer.current !== null) window.clearTimeout(timer.current)
    timer.current = null
    try {
      await navigator.clipboard?.writeText(text)
      setCopied(true)
      timer.current = window.setTimeout(() => setCopied(false), COPIED_MS)
    } catch {
      setCopied(false)
    }
  }, [])

  return { copied, copy }
}
