import type { FormEvent } from 'react'
import { forget, type RememberedAccount, readRemembered } from '../accounts/remembered'
import { setScope } from '../accounts/scope'
import type { Account } from '../accounts/types'
import { useAccountStatuses } from '../data/account'
import { useDomains } from '../data/domains'
import { useAction } from '../data/query'
import { useSites } from '../data/sites'
import { rowActions, useRovingList } from '../keys'
import { isPreviewSite } from '../model/sites'
import { useScope, useServices } from '../services'
import { createStore, useStore } from '../store'
import {
	AddLabel,
	Button,
	type Column,
	ExternalLink,
	Row,
	RowActions,
	Section,
	Sheet,
	Status,
	Tag,
	TextField,
} from '../ui'
import { LoadFailures } from './load-failures'

const COLUMNS: readonly Column[] = [
	{ name: 'account' },
	// The first column to go as the pane narrows: the handle beside it must not be cut.
	{ name: 'pds', width: '20%', className: 'max-lg:hidden' },
	{ name: 'sites', width: '5rem', align: 'right', className: 'max-sm:hidden' },
	{ name: 'domains', width: '6.5rem', align: 'right', className: 'max-sm:hidden' },
	// Room for "signed out"; what it gives up goes to the account's handle.
	{ name: 'status', width: '9rem' },
	{ name: 'actions', label: '', width: '11rem' },
]

/** A row of the accounts sheet: signed in here, or remembered from an earlier sign-in. */
type Listed = { key: string; handle: string; did: Account['did']; pds: string | undefined } & (
	| { state: 'ready' | 'expired'; account: Account }
	| { state: 'remembered'; account?: undefined }
)

/** Bumped when a remembered account is forgotten, since localStorage does not announce its own writes. */
const forgotten = createStore(0)

const hostOf = (origin: string | undefined) => origin?.replace(/^https?:\/\//, '').replace(/\/+$/, '') || '—'

const useListed = (accounts: readonly Account[]): { listed: Listed[]; remembered: RememberedAccount[] } => {
	useStore(forgotten)
	const remembered = readRemembered().filter((known) => !accounts.some((account) => account.did === known.did))
	return {
		remembered,
		listed: [
			...accounts.map(
				(account): Listed => ({
					key: account.did,
					did: account.did,
					handle: account.handle,
					pds: account.pds,
					state: account.status,
					account,
				}),
			),
			...remembered.map(
				(known): Listed => ({
					key: known.did,
					did: known.did,
					handle: known.handle,
					pds: known.pds,
					state: 'remembered',
				}),
			),
		],
	}
}

/** Every account this browser is signed in to, with the way to add another on the sheet's last line. */
export function AccountsView() {
	const { sessions } = useServices()
	const { accounts, scope, several } = useScope()
	const statuses = useAccountStatuses(accounts)
	const sites = useSites(accounts)
	const domains = useDomains(accounts)
	const { listed } = useListed(accounts)

	const signIn = useAction((handle: string) => sessions.signIn(handle, { returnTo: '/editor#accounts' }), {
		failure: 'could not sign in',
	})
	const signOut = useAction((account: Account) => sessions.signOut(account.did), {
		success: (_, account) => `signed out @${account.handle}`,
		failure: 'could not sign out',
	})

	const showOnly = (row: Listed) => {
		if (row.state === 'ready' && several) setScope(scope === row.did ? 'all' : row.did)
	}
	const signInAgain = (row: Listed) => row.state !== 'ready' && signIn.mutate(row.handle)
	const remove = (row: Listed) => {
		if (row.account) return signOut.mutate(row.account)
		forget(row.did)
		forgotten.update((count) => count + 1)
	}

	const rowProps = useRovingList(listed.length, rowActions(listed, { s: signInAgain, d: remove }))
	// A dash until the account has answered, and for one whose sites could not be loaded.
	const siteCount = (row: Listed) =>
		row.state === 'ready' &&
		!sites.waiting.includes(row.account) &&
		!sites.failed.some((failed) => failed.account.did === row.did)
			? sites.rows.filter((site) => site.did === row.did && !isPreviewSite(site)).length
			: '—'
	const domainCount = (did: string) => {
		const own = domains.rows.find((row) => row.account.did === did)
		return own ? own.wisp.length + own.custom.length : null
	}

	return (
		<Section
			title="accounts"
			meta={[
				`${accounts.filter((account) => account.status === 'ready').length} signed in`,
				...(listed.length > accounts.filter((account) => account.status === 'ready').length
					? [`${listed.length - accounts.filter((account) => account.status === 'ready').length} signed out`]
					: []),
			].join(' · ')}
		>
			<LoadFailures what="sites" failed={sites.failed} />
			<Sheet
				columns={COLUMNS}
				stack
				form={<AddAccountForm busy={signIn.isPending} onSubmit={(handle) => signIn.mutate(handle)} />}
			>
				{listed.map((row, index) => (
					<Row key={row.key} rowProps={rowProps(index)} onActivate={() => showOnly(row)}>
						<td className="name cell-main">
							<span className="flex flex-wrap items-center gap-x-2">
								<ExternalLink href={`https://bsky.app/profile/${row.did}`} className="truncate text-ink">
									@{row.handle}
								</ExternalLink>
								{statuses.get(row.did)?.supporter && <Tag tone="butter">supporter ♡</Tag>}
								{scope === row.did && <Tag tone="pink">showing only</Tag>}
							</span>
						</td>
						<td className="truncate max-lg:hidden">{hostOf(row.pds)}</td>
						<td className="num max-sm:hidden">{siteCount(row)}</td>
						<td className="num max-sm:hidden">{row.state === 'ready' ? (domainCount(row.did) ?? '—') : '—'}</td>
						<td className="cell-side">
							{row.state === 'ready' && <Status tone="ok">signed in</Status>}
							{row.state === 'expired' && <Status tone="warn">signed out</Status>}
							{row.state === 'remembered' && <Status tone="muted">signed out</Status>}
						</td>
						<RowActions>
							{row.state !== 'ready' && (
								<Button
									variant="ghost"
									tabIndex={-1}
									busy={signIn.isPending && signIn.variables === row.handle}
									onClick={() => signInAgain(row)}
								>
									sign in
								</Button>
							)}
							<Button
								variant="danger"
								tabIndex={-1}
								busy={signOut.isPending && signOut.variables?.did === row.did}
								onClick={() => remove(row)}
							>
								{row.account ? 'sign out' : 'forget'}
							</Button>
						</RowActions>
					</Row>
				))}
			</Sheet>
		</Section>
	)
}

function AddAccountForm({ busy, onSubmit }: { busy: boolean; onSubmit: (handle: string) => void }) {
	const submit = (event: FormEvent<HTMLFormElement>) => {
		event.preventDefault()
		const handle = String(new FormData(event.currentTarget).get('handle') ?? '')
			.trim()
			.replace(/^@/, '')
		if (handle) onSubmit(handle)
	}
	return (
		<form onSubmit={submit} className="contents">
			<TextField
				label={<AddLabel>add an account</AddLabel>}
				className="field"
				name="handle"
				placeholder="you.bsky.social"
				autoCapitalize="none"
				autoComplete="username"
				spellCheck={false}
				required
			/>
			<Button variant="primary" type="submit" busy={busy}>
				sign in
			</Button>
		</form>
	)
}

/**
 * Above every list: an account whose sign-in ended. Its rows are gone from the lists (wisp will not
 * answer for it), so the pane says what happened instead of quietly showing fewer sites.
 */
export function ExpiredAccounts({ onAccounts }: { onAccounts: () => void }) {
	const { sessions } = useServices()
	const { accounts } = useScope()
	const signIn = useAction(
		(account: Account) => sessions.signIn(account.handle, { returnTo: `/editor${window.location.hash}` }),
		{ failure: 'could not sign in' },
	)
	return (
		<>
			{accounts
				.filter((account) => account.status === 'expired')
				.map((account) => (
					<div key={account.did} className="callout" role="status">
						<span>
							<strong>@{account.handle}</strong> was signed out
						</span>
						<span className="ml-auto flex gap-1">
							<Button
								busy={signIn.isPending && signIn.variables?.did === account.did}
								onClick={() => signIn.mutate(account)}
							>
								sign in again
							</Button>
							<Button variant="ghost" onClick={onAccounts}>
								accounts
							</Button>
						</span>
					</div>
				))}
		</>
	)
}
