/**
 * 눈금이 있는 숫자 입력. 브라우저 스피너를 끄고 화살표를 직접 그린다(네이티브는 테마를 안 따르고 32px에 안 들어감).
 * 눈금이 정수가 아니면 화살표를 붙이지 않는다(위경도 0.000001은 클릭으로 옮길 일이 없음).
 * 값을 지운 채 칸을 떠나면 원래 값으로 돌린다(지운 값은 저장되지 않으므로 칸만 비어 보이지 않게).
 */
import { useEffect, useState } from 'react'
import { ChevronDown, ChevronUp } from 'lucide-react'
import { Input } from './input'
import { cn } from './utils'

interface NumberInputProps
  extends Omit<React.ComponentProps<'input'>, 'value' | 'onChange' | 'type'> {
  readonly value: number | undefined
  /** 파싱된 값. 칸이 비면 호출하지 않는다(빈 칸은 0이 아님). */
  readonly onValueChange: (value: number) => void
  readonly min?: number
  readonly max?: number
  readonly step?: number
}

export function NumberInput({
  value,
  onValueChange,
  min,
  max,
  step = 1,
  className,
  disabled,
  onBlur,
  ...rest
}: NumberInputProps) {
  const [draft, setDraft] = useState(() => (value === undefined ? '' : String(value)))

  // 바깥에서 값이 바뀌면(스테퍼, 일괄 변경, 다른 명령 선택) 칸을 맞춘다.
  // 타이핑이 만든 값과 같으면 건드리지 않는다(1.50을 1.5로 고칠 때 커서가 튐)
  useEffect(() => {
    if (value === undefined) return
    if (Number(draft) === value && draft.trim() !== '') return
    setDraft(String(value))
    // draft는 의도적으로 뺀다(타이핑 중 자기 자신을 되돌리는 루프가 됨)
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [value])

  const steppable = Number.isInteger(step)

  const nudge = (direction: 1 | -1) => {
    const base = value ?? min ?? 0
    const next = clamp(round(base + step * direction, step), min, max)
    setDraft(String(next))
    onValueChange(next)
  }

  return (
    <div className="relative">
      <Input
        {...rest}
        type="number"
        inputMode="decimal"
        disabled={disabled}
        min={min}
        max={max}
        step={step}
        value={draft}
        onBlur={(event) => {
          if (value !== undefined && (draft.trim() === '' || !Number.isFinite(Number(draft)))) setDraft(String(value))
          onBlur?.(event)
        }}
        onChange={(event) => {
          setDraft(event.target.value)
          const parsed = Number(event.target.value)
          if (event.target.value.trim() !== '' && Number.isFinite(parsed)) onValueChange(parsed)
        }}
        className={cn(
          // 네이티브 스피너를 끈다. 소수 칸에서는 이것만 남고 화살표는 없다.
          '[appearance:textfield] [&::-webkit-inner-spin-button]:appearance-none [&::-webkit-outer-spin-button]:appearance-none',
          steppable && 'pr-7',
          className,
        )}
      />
      {steppable && (
        <div className="absolute inset-y-px right-px flex w-6 flex-col overflow-hidden rounded-r-md border-l border-border">
          <StepButton direction={1} disabled={disabled} onNudge={nudge} />
          <StepButton direction={-1} disabled={disabled} onNudge={nudge} />
        </div>
      )}
    </div>
  )
}

/** tabIndex={-1}. 탭 순서는 칸에서 칸으로 가야 한다. */
function StepButton({
  direction,
  disabled,
  onNudge,
}: {
  readonly direction: 1 | -1
  readonly disabled: boolean | undefined
  readonly onNudge: (direction: 1 | -1) => void
}) {
  const Icon = direction === 1 ? ChevronUp : ChevronDown
  return (
    <button
      type="button"
      tabIndex={-1}
      aria-hidden
      disabled={disabled}
      onClick={() => onNudge(direction)}
      className="flex flex-1 items-center justify-center text-muted-foreground transition-colors hover:bg-accent hover:text-foreground disabled:opacity-30"
    >
      <Icon size={11} />
    </button>
  )
}

function clamp(value: number, min: number | undefined, max: number | undefined): number {
  if (min !== undefined && value < min) return min
  if (max !== undefined && value > max) return max
  return value
}

/** 눈금 자릿수로 맞춰 자른다(0.1씩 더하면 0.30000000000000004가 칸에 뜸) */
function round(value: number, step: number): number {
  const decimals = (String(step).split('.')[1] ?? '').length
  return Number(value.toFixed(decimals))
}
