import type { Me } from '@simi/auth'
import { useTranslate } from '@simi/i18n'
import { Dialog, DialogContent, DialogHeader, DialogTitle } from '@simi/ui'
import { useSearchParams } from 'react-router'
import { UsersPanel } from './UsersPanel'

/** The search value that opens the users (docs/ia.md 2절, `?settings=security#users`). */
export const USERS_SETTINGS = 'security'

/**
 * Opens the users over the current screen while `?settings=security`. The settings window (G3-04) takes this place
 * and shows the same panel in its security section.
 */
export function UsersDialog({ me }: { me: Me }) {
  const t = useTranslate()
  const [params, setParams] = useSearchParams()
  const open = me.role === 'admin' && params.get('settings') === USERS_SETTINGS
  const close = () =>
    setParams(
      (current) => {
        const next = new URLSearchParams(current)
        next.delete('settings')
        return next
      },
      { replace: true },
    )
  return (
    <Dialog open={open} onOpenChange={(next) => !next && close()}>
      {open && (
        <DialogContent size="lg" className="max-h-[760px] overflow-y-auto">
          <DialogHeader>
            <DialogTitle>{t('users.title')}</DialogTitle>
          </DialogHeader>
          <UsersPanel me={me} />
        </DialogContent>
      )}
    </Dialog>
  )
}
