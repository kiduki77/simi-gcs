import { ApiError } from '@simi/auth'
import { LanguageProvider, translate } from '@simi/i18n'
import { fireEvent, render, screen } from '@testing-library/react'
import { describe, expect, it, vi } from 'vitest'
import { API_ERROR_CODES, ApiErrorNotice, errorText } from './api_error'

describe('api_error_codes_have_messages', () => {
  // The compile-time half is `messageKey` in api_error.tsx; this half checks the text reads in both languages.
  it('every known code has its own sentence in Korean and English', () => {
    for (const code of API_ERROR_CODES) {
      const text = errorText(new ApiError(400, code))
      expect(text.key, code).toBe(`error.${code}`)
      expect(translate('ko', text.key)).not.toBe(translate('en', text.key))
    }
  })

  it('fills the facts the server sent into the sentence', () => {
    const text = errorText(new ApiError(429, 'locked', { retry_after_s: 30 }))
    expect(translate('ko', text.key, text.params)).toContain('30초')
  })

  it('a code this build does not know falls back to its status class and keeps the raw code', () => {
    expect(errorText(new ApiError(409, 'mission_busy'))).toMatchObject({ key: 'error.request_failed', code: 'mission_busy', retryable: false })
    expect(errorText(new ApiError(503, 'video_down'))).toMatchObject({ key: 'error.internal_error', retryable: true })
  })
})

describe('ApiErrorNotice', () => {
  function show(error: ApiError, onRetry = vi.fn()) {
    render(
      <LanguageProvider language="ko">
        <ApiErrorNotice error={error} onRetry={onRetry} />
      </LanguageProvider>,
    )
    return onRetry
  }

  it('offers a retry when retrying can help', () => {
    const onRetry = show(new ApiError(0, 'gcs_unreachable'))
    expect(screen.getByRole('alert')).toHaveTextContent('GCS에 닿지 못했습니다')
    fireEvent.click(screen.getByRole('button', { name: '다시 시도' }))
    expect(onRetry).toHaveBeenCalledOnce()
  })

  it('offers no retry for a refusal that a retry would repeat', () => {
    show(new ApiError(401, 'invalid_credentials'))
    expect(screen.getByRole('alert')).toHaveTextContent('아이디나 비밀번호가 맞지 않습니다')
    expect(screen.queryByRole('button')).toBeNull()
  })
})
