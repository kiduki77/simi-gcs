/**
 * The screen language for components. The account owns the language; the app passes it in through the provider.
 * Before login (and with no provider) the screen is Korean.
 */
import { createContext, useCallback, useContext, type ReactNode } from 'react'
import type { MessageKey } from './messages_ko'
import { translate, type Language, type MessageParams, type Translate } from './translate'

const LanguageContext = createContext<Language>('ko')

export function LanguageProvider({ language, children }: { language: Language; children: ReactNode }) {
  return <LanguageContext.Provider value={language}>{children}</LanguageContext.Provider>
}

export function useLanguage(): Language {
  return useContext(LanguageContext)
}

/** `t(key, params)` bound to the current language. */
export function useTranslate(): Translate {
  const language = useLanguage()
  return useCallback((key: MessageKey, params?: MessageParams) => translate(language, key, params), [language])
}
