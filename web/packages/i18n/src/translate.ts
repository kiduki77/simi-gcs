/**
 * Pure catalog lookup. It knows no store or React, so API code can format error text without import cycles.
 * No i18n library: key lookup and `{name}` substitution are all we need.
 */
import { en } from './messages_en'
import { ko, type MessageKey } from './messages_ko'

export type Language = 'ko' | 'en'

const CATALOGS: Record<Language, Record<MessageKey, string>> = { ko, en }

export type MessageParams = Record<string, string | number>
export type Translate = (key: MessageKey, params?: MessageParams) => string

/** Whether a runtime-built key (an error code, for example) exists before looking it up. */
export function hasMessage(key: string): key is MessageKey {
  return key in ko
}

/** Fills `{name}` slots. A slot without a value stays as written, so a missing fact is visible instead of silently dropped. */
export function formatMessage(text: string, params: MessageParams): string {
  return text.replace(/\{(\w+)\}/g, (whole, name: string) => (name in params ? String(params[name]) : whole))
}

export function translate(language: Language, key: MessageKey, params?: MessageParams): string {
  const text = CATALOGS[language][key]
  return params === undefined ? text : formatMessage(text, params)
}

export function localeOf(language: Language): string {
  return language === 'ko' ? 'ko-KR' : 'en-US'
}
