import {
  approveSignup,
  deleteUser,
  listUsers,
  rejectSignup,
  resetUserPassword,
  setUserRole,
  type AccountRole,
  type Me,
  type PendingSignup,
  type User,
} from '@simi/auth'
import { useTranslate } from '@simi/i18n'
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
  AlertDialogTrigger,
  Button,
  Chip,
  Dialog,
  DialogContent,
  DialogFooter,
  DialogHeader,
  DialogTitle,
  DialogTrigger,
  Input,
  Label,
  OptionSelect,
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@simi/ui'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useId, useState, type FormEvent } from 'react'
import { ApiErrorNotice } from '../../app/api_error'

const USERS_KEY = ['auth', 'users'] as const

/**
 * The security section's users (PLT-03, PLT-04, docs/ia.md 5절): signups waiting for approval, then every account.
 * The server refuses what would leave no admin; this panel shows that refusal rather than guessing it.
 */
export function UsersPanel({ me }: { me: Me }) {
  const t = useTranslate()
  const queryClient = useQueryClient()
  const directory = useQuery({ queryKey: USERS_KEY, queryFn: listUsers })
  const act = useMutation({
    mutationFn: (action: () => Promise<unknown>) => action(),
    onSettled: () => queryClient.invalidateQueries({ queryKey: USERS_KEY }),
  })

  if (directory.isPending) return <p className="text-note text-muted-foreground">{t('app.shell.checking')}</p>
  if (directory.isError) return <ApiErrorNotice error={directory.error} onRetry={() => void directory.refetch()} />

  const { users, signup_requests: requests } = directory.data
  return (
    <div className="flex flex-col gap-6">
      {act.isError && <ApiErrorNotice error={act.error} />}
      <section aria-labelledby="signup-requests" className="flex flex-col gap-2">
        <h3 id="signup-requests" className="text-sm font-bold">
          {t('users.requests_title', { n: requests.length })}
        </h3>
        {requests.length === 0 ? (
          <p className="text-note text-muted-foreground">{t('users.requests_empty')}</p>
        ) : (
          <ul className="flex flex-col gap-2">
            {requests.map((request) => (
              <RequestRow
                key={request.id}
                request={request}
                busy={act.isPending}
                onApprove={() => act.mutate(() => approveSignup(request.id))}
                onReject={() => act.mutate(() => rejectSignup(request.id))}
              />
            ))}
          </ul>
        )}
      </section>
      <section aria-labelledby="users-list" className="flex flex-col gap-2">
        <h3 id="users-list" className="text-sm font-bold">
          {t('users.list_title')}
        </h3>
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead>{t('login.username')}</TableHead>
              <TableHead>{t('signup.name')}</TableHead>
              <TableHead>{t('users.role')}</TableHead>
              <TableHead>
                <span className="sr-only">{t('users.actions')}</span>
              </TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {users.map((user) => (
              <UserRow
                key={user.id}
                user={user}
                self={user.id === me.id}
                busy={act.isPending}
                onRole={(role) => act.mutate(() => setUserRole(user.id, role))}
                onReset={(password) => act.mutateAsync(() => resetUserPassword(user.id, password))}
                onDelete={() => act.mutate(() => deleteUser(user.id))}
              />
            ))}
          </TableBody>
        </Table>
      </section>
    </div>
  )
}

function RequestRow({
  request,
  busy,
  onApprove,
  onReject,
}: {
  request: PendingSignup
  busy: boolean
  onApprove: () => void
  onReject: () => void
}) {
  const t = useTranslate()
  const who = [request.name, request.organization, request.contact].filter((part) => part !== '').join(' · ')
  return (
    <li className="flex items-center gap-3 rounded-lg border border-border px-3 py-2">
      <div className="flex min-w-0 flex-1 flex-col">
        <span className="text-sm font-bold">{request.username}</span>
        <span className="truncate text-note text-muted-foreground">{who}</span>
      </div>
      <Button size="sm" disabled={busy} onClick={onApprove}>
        {t('users.approve')}
      </Button>
      <Button size="sm" variant="outline" disabled={busy} onClick={onReject}>
        {t('users.reject')}
      </Button>
    </li>
  )
}

function UserRow({
  user,
  self,
  busy,
  onRole,
  onReset,
  onDelete,
}: {
  user: User
  self: boolean
  busy: boolean
  onRole: (role: AccountRole) => void
  onReset: (password: string) => Promise<unknown>
  onDelete: () => void
}) {
  const t = useTranslate()
  const roles = [
    { value: 'admin', label: t('app.shell.role_admin') },
    { value: 'operator', label: t('app.shell.role_operator') },
  ]
  return (
    <TableRow>
      <TableCell>
        <div className="flex items-center gap-2">
          <span className="font-bold">{user.username}</span>
          {self && <Chip variant="soft" tone="neutral">{t('users.you')}</Chip>}
          {user.must_change && <Chip variant="soft" tone="caution">{t('users.must_change')}</Chip>}
        </div>
      </TableCell>
      <TableCell className="text-muted-foreground">
        {[user.name, user.organization].filter((part) => part !== '').join(' · ')}
      </TableCell>
      <TableCell>
        <OptionSelect
          ariaLabel={t('users.role_of', { username: user.username })}
          value={user.role}
          options={roles}
          disabled={busy}
          onChange={(next) => onRole(next as AccountRole)}
          className="w-28"
        />
      </TableCell>
      <TableCell>
        <div className="flex justify-end gap-2">
          {!self && <ResetPassword username={user.username} busy={busy} onReset={onReset} />}
          <AlertDialog>
            <AlertDialogTrigger asChild>
              <Button size="sm" variant="outline" disabled={busy}>
                {t('users.delete')}
              </Button>
            </AlertDialogTrigger>
            <AlertDialogContent>
              <AlertDialogHeader>
                <AlertDialogTitle>{t('users.delete_title', { username: user.username })}</AlertDialogTitle>
                <AlertDialogDescription>{t('users.delete_body')}</AlertDialogDescription>
              </AlertDialogHeader>
              <AlertDialogFooter>
                <AlertDialogCancel>{t('users.cancel')}</AlertDialogCancel>
                <AlertDialogAction onClick={onDelete}>{t('users.delete')}</AlertDialogAction>
              </AlertDialogFooter>
            </AlertDialogContent>
          </AlertDialog>
        </div>
      </TableCell>
    </TableRow>
  )
}

function ResetPassword({
  username,
  busy,
  onReset,
}: {
  username: string
  busy: boolean
  onReset: (password: string) => Promise<unknown>
}) {
  const t = useTranslate()
  const id = useId()
  const [open, setOpen] = useState(false)
  const [password, setPassword] = useState('')
  const submit = (event: FormEvent) => {
    event.preventDefault()
    onReset(password).then(
      () => {
        setPassword('')
        setOpen(false)
      },
      () => setOpen(false),
    )
  }
  return (
    <Dialog open={open} onOpenChange={setOpen}>
      <DialogTrigger asChild>
        <Button size="sm" variant="outline" disabled={busy}>
          {t('users.reset_password')}
        </Button>
      </DialogTrigger>
      <DialogContent>
        <form className="flex flex-col gap-4" onSubmit={submit}>
          <DialogHeader>
            <DialogTitle>{t('users.reset_title', { username })}</DialogTitle>
          </DialogHeader>
          <div className="flex flex-col gap-1.5">
            <Label htmlFor={id}>{t('users.temporary_password')}</Label>
            <Input
              id={id}
              type="text"
              autoComplete="off"
              spellCheck={false}
              required
              value={password}
              onChange={(e) => setPassword(e.target.value)}
            />
            <p className="text-caption text-muted-foreground">{t('users.reset_hint')}</p>
          </div>
          <DialogFooter>
            <Button type="submit" disabled={busy}>
              {t('users.reset_password')}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  )
}
