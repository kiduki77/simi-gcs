/**
 * API refusals on screen (PLT-40). The server sends a code and facts, never a sentence; this table turns the code into
 * catalog text. Only codes a retry can fix get a retry button.
 */
import { ApiError, UNREACHABLE } from '@simi/auth'
import { useTranslate, type MessageKey, type MessageParams } from '@simi/i18n'
import { InlineNotice } from '@simi/ui'

/** Every code the GCS server sends today, by the `DomainError` impl that sends it, plus the client's own. */
export const API_ERROR_CODES = [
  // simi-http HttpError, including the codes it names after a bare status
  'origin_mismatch',
  'audit_unavailable',
  'unauthorized',
  'forbidden',
  'bad_request',
  'not_found',
  'method_not_allowed',
  'conflict',
  'payload_too_large',
  'unsupported_media_type',
  'validation_error',
  'too_many_requests',
  'not_implemented',
  'bad_gateway',
  'service_unavailable',
  'gateway_timeout',
  'request_failed',
  'internal_error',
  // apps/simi-gcs HostNotAllowed
  'host_not_allowed',
  // accounts AuthError
  'invalid_credentials',
  'locked',
  'first_admin_exists',
  'install_token_invalid',
  'session_expired',
  'weak_password',
  'invalid_username',
  'username_taken',
  'storage_unavailable',
  'password_change_required',
  'invalid_signup',
  'last_admin',
  'cannot_reset_self',
  'user_not_found',
  'signup_request_not_found',
  'service_token_invalid',
  'service_token_not_found',
  'service_token_name_taken',
  'invalid_service_token_name',
  // apps/simi-gcs StudioLinkError
  'pairing_code_invalid',
  'peer_mismatch',
  'invalid_slot',
  // catalog CatalogError
  'part_not_found',
  'part_photo_not_found',
  'snapshot_too_large',
  'snapshot_version_unsupported',
  'snapshot_invalid',
  'part_kind_changed',
  'snapshot_import_busy',
  // fleet-models ModelsError
  'unknown_model',
  'unsupported_model_file',
  'model_format_mismatch',
  // ops-vehicle, ops-records
  'unknown_vehicle',
  // the request never reached the GCS
  UNREACHABLE,
] as const

export type ApiErrorCode = (typeof API_ERROR_CODES)[number]

const RETRYABLE: ReadonlySet<ApiErrorCode> = new Set<ApiErrorCode>([
  'audit_unavailable',
  'too_many_requests',
  'bad_gateway',
  'service_unavailable',
  'gateway_timeout',
  'internal_error',
  'storage_unavailable',
  'snapshot_import_busy',
  UNREACHABLE,
])

/** Fails to compile when a code has no `error.<code>` text in the catalog. */
function messageKey(code: ApiErrorCode): MessageKey {
  return `error.${code}`
}

function isKnown(code: string): code is ApiErrorCode {
  return (API_ERROR_CODES as readonly string[]).includes(code)
}

export interface ErrorText {
  readonly key: MessageKey
  readonly params: MessageParams
  /** The raw code, shown small so a report names the exact refusal. */
  readonly code: string
  readonly retryable: boolean
}

/** How to show any thrown value. A code this build does not know falls back to its status class. */
export function errorText(error: unknown): ErrorText {
  const apiError = error instanceof ApiError ? error : new ApiError(0, 'internal_error')
  const params: Record<string, string | number> = {}
  for (const [name, value] of Object.entries(apiError.params)) {
    if (typeof value === 'string' || typeof value === 'number') params[name] = value
  }
  const code: ApiErrorCode = isKnown(apiError.code)
    ? apiError.code
    : apiError.status >= 500
      ? 'internal_error'
      : 'request_failed'
  return { key: messageKey(code), params, code: apiError.code, retryable: RETRYABLE.has(code) }
}

/** An API refusal in the place it happened, with a retry button only when retrying can help. */
export function ApiErrorNotice({ error, onRetry, className }: { error: unknown; onRetry?: () => void; className?: string }) {
  const t = useTranslate()
  const text = errorText(error)
  return (
    <InlineNotice
      severity="critical"
      title={t(text.key, text.params)}
      detail={text.code}
      detailIsRaw
      action={text.retryable && onRetry !== undefined ? { label: t('error.retry'), onClick: onRetry } : undefined}
      className={className}
    />
  )
}
