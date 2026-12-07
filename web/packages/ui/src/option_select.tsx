import { cn } from './utils'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from './select'

export interface SelectOption {
  readonly value: string
  readonly label: string
  readonly disabled?: boolean
}

/**
 * 값 하나를 고르는 목록. 네이티브 select는 펼친 목록을 OS가 그려 어두운 화면에 밝은 메뉴가 뜨므로
 * Radix Select(shared/ui/select.tsx)를 값+옵션 목록 형태로 감쌌다.
 */
export function OptionSelect({
  value,
  options,
  onChange,
  id,
  ariaLabel,
  placeholder,
  disabled = false,
  className,
  itemClassName,
}: {
  readonly value: string
  readonly options: readonly SelectOption[]
  readonly onChange: (next: string) => void
  readonly id?: string
  /** label htmlFor가 붙는 곳에서는 생략 */
  readonly ariaLabel?: string
  /** 아직 안 고른(value === '') 동안 트리거에 적을 문구. 빈 문자열을 옵션으로 넣지 않는다(Radix가 거부하고 미선택이 값이 됨). */
  readonly placeholder?: string
  readonly disabled?: boolean
  readonly className?: string
  /** 트리거가 작은 글씨면 목록 항목도 줄인다. */
  readonly itemClassName?: string
}) {
  return (
    <Select value={value} onValueChange={onChange} disabled={disabled}>
      <SelectTrigger
        id={id}
        aria-label={ariaLabel}
        // 펌웨어 값 이름은 길어서 좁은 칸에서 잘린다. 말없이 잘리지 않게 줄임표를 찍고 전체는 툴팁으로 준다.
        title={options.find((option) => option.value === value)?.label}
        className={cn('*:data-[slot=select-value]:block *:data-[slot=select-value]:min-w-0 *:data-[slot=select-value]:truncate', className)}
      >
        <SelectValue placeholder={placeholder} />
      </SelectTrigger>
      <SelectContent className="border-input">
        {options.map((option) => (
          <SelectItem
            key={option.value}
            value={option.value}
            disabled={option.disabled}
            className={itemClassName}
          >
            {option.label}
          </SelectItem>
        ))}
      </SelectContent>
    </Select>
  )
}
