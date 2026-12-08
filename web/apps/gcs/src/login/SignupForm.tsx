import { signUp, signupFieldErrors, type SignupField, type SignupRequest } from '@simi/auth'
import { useTranslate, type MessageKey } from '@simi/i18n'
import { Button, InlineNotice, Input } from '@simi/ui'
import { useMutation } from '@tanstack/react-query'
import { useState } from 'react'
import { ApiErrorNotice } from '../app/api_error'
import { CenterCard } from '../app/CenterCard'
import { Field, Form } from './form_parts'

const FIELDS: readonly { field: SignupField; label: MessageKey; type?: string; autoComplete: string; hint?: MessageKey }[] =
  [
    { field: 'username', label: 'login.username', autoComplete: 'username' },
    { field: 'password', label: 'login.password', type: 'password', autoComplete: 'new-password', hint: 'login.password_hint' },
    { field: 'name', label: 'signup.name', autoComplete: 'name' },
    { field: 'organization', label: 'signup.organization', autoComplete: 'organization', hint: 'signup.optional' },
    { field: 'contact', label: 'signup.contact', autoComplete: 'tel', hint: 'signup.contact_hint' },
  ]

const EMPTY: SignupRequest = { username: '', password: '', name: '', organization: '', contact: '' }

/** The login card's signup state (PLT-03). The server judges each field; the form shows its reasons in place. */
export function SignupForm({ onBack }: { onBack: () => void }) {
  const t = useTranslate()
  const [form, setForm] = useState<SignupRequest>(EMPTY)
  const submit = useMutation({ mutationFn: () => signUp(form) })
  const fieldErrors = signupFieldErrors(submit.error)

  if (submit.isSuccess) {
    return (
      <CenterCard title={t('signup.title')}>
        <div className="flex flex-col gap-4">
          <InlineNotice severity="success" title={t('signup.received')} detail={t('signup.received_body')} />
          <Button size="lg" onClick={onBack}>
            {t('signup.back')}
          </Button>
        </div>
      </CenterCard>
    )
  }

  return (
    <CenterCard title={t('signup.title')}>
      <Form onSubmit={() => submit.mutate()}>
        {FIELDS.map(({ field, label, type, autoComplete, hint }) => {
          const error = fieldErrors.find((e) => e.field === field)
          return (
            <Field
              key={field}
              label={t(label)}
              hint={hint === undefined ? undefined : t(hint)}
              error={error === undefined ? undefined : t(`signup.error.${error.code}`)}
            >
              {(id, describedBy) => (
                <Input
                  id={id}
                  type={type}
                  autoComplete={autoComplete}
                  aria-invalid={error !== undefined}
                  aria-describedby={describedBy}
                  value={form[field]}
                  onChange={(e) => setForm({ ...form, [field]: e.target.value })}
                />
              )}
            </Field>
          )
        })}
        {submit.isError && fieldErrors.length === 0 && (
          <ApiErrorNotice error={submit.error} onRetry={() => submit.mutate()} />
        )}
        <Button type="submit" size="lg" disabled={submit.isPending}>
          {submit.isPending ? t('login.submitting') : t('signup.submit')}
        </Button>
        <Button type="button" variant="ghost" onClick={onBack}>
          {t('signup.back')}
        </Button>
      </Form>
    </CenterCard>
  )
}
