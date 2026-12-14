import type { Did } from '@atcute/lexicons'
import {
	disablePreview,
	enablePreview,
	isClaimLabel,
	isRepoName,
	type PreviewRepo,
	type PreviewSetupRefusal,
} from '@wispplace/preview-setup'
import { type FormEvent, Fragment, useId, useState } from 'react'
import type { Account } from '../accounts/types'
import { confirmAction } from '../confirm'
import { useAccountStatuses } from '../data/account'
import { groupByAccount } from '../data/groups'
import { type AccountPreviews, usePreviewPorts, usePreviews } from '../data/previews'
import { keys, useAction } from '../data/query'
import { plural } from '../format'
import { type RowProps, useRovingList } from '../keys'
import { previewWorkflow } from '../recipes'
import { useConfig, useScope, useServices } from '../services'
import {
	Button,
	CHEVRON,
	CodeBlock,
	type Column,
	CopyButton,
	DetailRow,
	Dialog,
	Empty,
	ExternalLink,
	Notice,
	Row,
	Section,
	SelectField,
	Sheet,
	SkeletonRows,
	Status,
	Tag,
	TextField,
} from '../ui'
import { GroupHead } from './group-head'
import { LoadFailures } from './load-failures'

const WORKFLOW_PATH = '.tangled/workflows/preview.yml'

const BLOCKED: Record<NonNullable<PreviewRepo['blocked']>, string> = {
	'no-spindle':
		"this repo has no spindle, so nothing builds its pull requests. pick one in the repo's settings on tangled, then come back.",
	'no-repo-did':
		'tangled has not given this repo its own did yet. the preview bot needs it to match pull requests to the repo, so previews stay off until it has one.',
}

const REFUSALS: Record<PreviewSetupRefusal, string> = {
	'unknown-repo': 'that repo is not in this account any more',
	...BLOCKED,
	'hook-slot-taken':
		'an older wispctl stored a collaborator preview for a same-named repo here: run wispctl preview disable --repo <name>, then turn that one on again with --owner',
	'claim-not-owned': 'that subdomain is not this account’s',
	'needs-ci-permission': 'wisp needs the tangled ci permission first',
	'bad-app-password':
		'that is not a working app password for this account (the account password is refused on purpose)',
	'secret-failed': 'the spindle would not take the secret, try again',
}

/** What a preview url looks like, with a made-up commit: `<commit>` would render as arrows in the mono font. */
const exampleUrl = (claim: string, previewHost: string) => `pr-1a2b3c4-${claim}.${previewHost}`

const COLUMNS: readonly Column[] = [
	CHEVRON,
	{ name: 'repo' },
	{ name: 'spindle', width: '14rem', className: 'max-sm:hidden' },
	{ name: 'previews', width: '15rem' },
	{ name: 'deploy secret', label: 'deploy secret', width: '8.5rem', className: 'max-sm:hidden' },
]

interface RepoRow {
	did: Did
	key: string
	repo: PreviewRepo
	owned: AccountPreviews
}

export function PreviewsSection() {
	const { previews: config } = useConfig()
	const { accounts, shown, several } = useScope()
	const statuses = useAccountStatuses(accounts)
	const ready = accounts.filter((account) => account.status === 'ready')
	const previews = usePreviews(accounts)
	const [expanded, setExpanded] = useState<string | null>(null)
	const [connecting, setConnecting] = useState<Did | null>(null)
	const turnedOff = config.host === null
	const repos = previews.rows.flatMap((answer) =>
		answer.repos.map((repo): RepoRow => ({ did: answer.did, key: `${answer.did}:${repo.rkey}`, repo, owned: answer })),
	)
	const groups = groupByAccount(shown, previews, repos)
	const list = groups.flatMap((group) => group.rows)
	const enabled = list.filter((row) => row.repo.preview).length
	const rowProps = useRovingList(list.length)
	// Offered by who is signed in rather than by who is in view, so the heading stays put between accounts.
	const needsCi = ready.filter((account) => previews.rows.some((row) => row.did === account.did && !row.canSetSecrets))
	const span = COLUMNS.length

	const row = ({ key, repo, owned: answer }: RepoRow) => (
		<PreviewRow
			key={key}
			repo={repo}
			owned={answer}
			expanded={expanded === key}
			onToggle={() => setExpanded((current) => (current === key ? null : key))}
			onConnect={() => setConnecting(answer.did)}
			rowProps={rowProps(list.findIndex((entry) => entry.key === key))}
		/>
	)

	return (
		<Section
			title="pull-request previews"
			meta={!turnedOff && !previews.isPending && `${plural(enabled, 'repo')} on`}
			actions={
				!turnedOff &&
				needsCi.length > 0 && (
					<Button variant="primary" onClick={() => setConnecting(needsCi[0]?.did ?? null)}>
						connect tangled ci
					</Button>
				)
			}
		>
			{turnedOff && <Notice tone="warn">previews are turned off on this wisp.place deployment</Notice>}
			{!turnedOff && previews.isPending && <SkeletonRows count={3} />}
			{!turnedOff && !several && <LoadFailures what="tangled repos" failed={previews.failed} />}
			{!turnedOff && !several && previews.isSettled && previews.failed.length === 0 && list.length === 0 && (
				<Empty>no tangled repos on your account yet ✦</Empty>
			)}
			{!turnedOff && !several && list.length > 0 && <Sheet columns={COLUMNS}>{list.map(row)}</Sheet>}
			{!turnedOff && several && !previews.isPending && (
				<Sheet columns={COLUMNS}>
					{groups.map((group) => (
						<Fragment key={group.account.did}>
							<GroupHead
								group={group}
								span={span}
								supporter={statuses.get(group.account.did)?.supporter}
								meta={`${plural(group.rows.filter((entry) => entry.repo.preview).length, 'repo')} on`}
								what="tangled repos"
								none="no tangled repos yet"
								holds={group.rows.length}
							/>
							{group.rows.map(row)}
						</Fragment>
					))}
				</Sheet>
			)}
			<ConnectCiDialog did={connecting} choices={needsCi} onPick={setConnecting} onClose={() => setConnecting(null)} />
		</Section>
	)
}

interface PreviewRowProps {
	repo: PreviewRepo
	owned: AccountPreviews
	expanded: boolean
	onToggle: () => void
	onConnect: () => void
	rowProps: RowProps
}

const PreviewState = ({ repo, host }: { repo: PreviewRepo; host: string }) => {
	if (repo.preview)
		return (
			<span className="flex flex-col leading-snug">
				<Status tone="ok">on</Status>
				<span className="truncate text-xs text-ink-soft">
					pr-*-{repo.preview.claim}.{host}
				</span>
			</span>
		)
	if (repo.blocked === 'no-spindle') return <Status tone="muted">no spindle</Status>
	if (repo.blocked === 'no-repo-did') return <Status tone="muted">no repo did</Status>
	return <Status tone="muted">off</Status>
}

const SecretState = ({ repo }: { repo: PreviewRepo }) => {
	if (repo.secret === 'set') return <Status tone="ok">set</Status>
	if (repo.secret === 'missing' && repo.preview) return <Status tone="warn">missing</Status>
	return <>—</>
}

function PreviewRow({ repo, owned, expanded, onToggle, onConnect, rowProps }: PreviewRowProps) {
	const { previews } = useConfig()
	const detailId = useId()
	return (
		<>
			<Row rowProps={rowProps} onActivate={onToggle} expanded={expanded} controls={detailId}>
				<td className="chev" />
				<td className="name max-w-0">
					<span className="inline-flex max-w-full items-center gap-2">
						<span className="truncate">{repo.name}</span>
						{repo.fork && <Tag>fork</Tag>}
					</span>
				</td>
				<td className="truncate max-sm:hidden">{repo.spindle ?? '—'}</td>
				<td className="max-w-0">
					<PreviewState repo={repo} host={previews.host ?? ''} />
				</td>
				<td className="max-sm:hidden">
					<SecretState repo={repo} />
				</td>
			</Row>
			{expanded && (
				<DetailRow id={detailId} span={COLUMNS.length}>
					{repo.blocked ? (
						<Notice tone="warn">{BLOCKED[repo.blocked]}</Notice>
					) : (
						<PreviewSetup repo={repo} owned={owned} onConnect={onConnect} />
					)}
				</DetailRow>
			)}
		</>
	)
}

/** Preview setup refused for a reason the person can act on. */
class PreviewRefusedError extends Error {
	override name = 'PreviewRefusedError'
}

interface PreviewSetupProps {
	repo: PreviewRepo
	owned: AccountPreviews
	onConnect: () => void
}

function PreviewSetup({ repo, owned, onConnect }: PreviewSetupProps) {
	const { previews } = useConfig()
	const portsFor = usePreviewPorts()
	const { account } = owned
	const [claim, setClaim] = useState(repo.preview?.claim ?? owned.claims[0] ?? '')
	const [password, setPassword] = useState('')
	const [branch, setBranch] = useState('main')
	const [build, setBuild] = useState('')
	const [path, setPath] = useState('./dist')
	const needsPassword = !repo.preview && repo.secret !== 'set'
	const unchanged = repo.preview !== null && claim === repo.preview.claim && password === ''

	const enable = useAction(
		async (input: { claim: string; appPassword?: string }) => {
			if (!isRepoName(repo.name) || !isClaimLabel(input.claim)) throw new PreviewRefusedError(REFUSALS['unknown-repo'])
			const result = await enablePreview(portsFor(account), { repo: repo.name, ...input })
			if (!result.ok) throw new PreviewRefusedError(REFUSALS[result.reason])
		},
		{
			invalidates: () => [keys.previews(account.did), keys.webhooks(account.did)],
			success: `previews on for ${repo.name}`,
			failure: 'could not turn previews on',
		},
	)
	const disable = useAction(() => disablePreview(portsFor(account), repo.name), {
		invalidates: () => [keys.previews(account.did), keys.webhooks(account.did)],
		success: `previews off for ${repo.name}`,
		failure: 'could not turn previews off',
	})

	const submit = (event: FormEvent) => {
		event.preventDefault()
		enable.mutate({ claim, ...(password ? { appPassword: password } : {}) }, { onSuccess: () => setPassword('') })
	}

	const askDisable = async () => {
		const confirmed = await confirmAction({
			title: `turn previews off for ${repo.name}?`,
			body: `pull requests stop getting previews, and their preview step fails until you remove ${WORKFLOW_PATH}. the deploy secret and earlier previews stay where they are.`,
			action: 'turn off',
		})
		if (confirmed) disable.mutate(undefined)
	}

	if (owned.claims.length === 0) {
		return (
			<Notice tone="warn">previews live under one of your wisp subdomains: claim one on the domains tab first</Notice>
		)
	}

	const workflow = previewWorkflow({ branch, build, path })

	return (
		<div className="space-y-6">
			<form onSubmit={submit} className="space-y-3">
				<p className="field-label">1 · {repo.preview ? 'previews are on' : 'turn previews on'}</p>
				<div className="grid gap-3 sm:grid-cols-2">
					<SelectField
						label="preview urls under"
						value={claim}
						onChange={(event) => setClaim(event.target.value)}
						hint={`like ${exampleUrl(claim, previews.host ?? '')}`}
					>
						{owned.claims.map((label) => (
							<option key={label} value={label}>
								{label}
							</option>
						))}
					</SelectField>
					{owned.canSetSecrets ? (
						<TextField
							label="app password for the workflow"
							type="password"
							autoComplete="off"
							value={password}
							onChange={(event) => setPassword(event.target.value)}
							required={needsPassword}
							placeholder={repo.secret === 'set' ? 'leave empty to keep the current one' : 'xxxx-xxxx-xxxx-xxxx'}
							hint="make one in your account's app-password settings. it goes straight to the spindle as WISP_APP_PASSWORD; wisp keeps no copy."
						/>
					) : (
						<div>
							<p className="field-label">deploy secret</p>
							<p className="hint mb-2">
								wisp needs one more permission to store it for you. or add WISP_APP_PASSWORD to the repo&apos;s spindle
								secrets on tangled yourself and turn previews on here.
							</p>
							<Button onClick={onConnect}>connect tangled ci</Button>
						</div>
					)}
				</div>
				<div className="flex flex-wrap items-center gap-2">
					<Button type="submit" variant="primary" busy={enable.isPending} disabled={unchanged}>
						{repo.preview ? 'save' : 'turn previews on'}
					</Button>
					{repo.preview && (
						<Button variant="danger" busy={disable.isPending} onClick={askDisable}>
							turn off
						</Button>
					)}
					{enable.isError && (
						<span className="text-xs text-bad">
							{enable.error instanceof PreviewRefusedError ? enable.error.message : 'something went wrong, try again'}
						</span>
					)}
				</div>
			</form>

			<div className="space-y-3">
				<p className="field-label">2 · add the workflow</p>
				<div className="grid gap-3 sm:grid-cols-3">
					<TextField label="pull requests into" value={branch} onChange={(event) => setBranch(event.target.value)} />
					<TextField
						label="build command"
						value={build}
						onChange={(event) => setBuild(event.target.value)}
						placeholder="none, the site is already static"
					/>
					<TextField label="site directory" value={path} onChange={(event) => setPath(event.target.value)} />
				</div>
				<div className="flex flex-wrap items-center gap-3">
					<code className="text-xs">{WORKFLOW_PATH}</code>
					<CopyButton text={workflow} label="copy workflow" />
					<ExternalLink href={`https://tangled.org/${account.handle}/${repo.name}`} className="text-xs">
						open {repo.name} on tangled
					</ExternalLink>
				</div>
				<CodeBlock code={workflow} />
				<p className="hint">
					add anything the build needs under dependencies. pull requests from forks build without the secret, so they
					skip the deploy.
				</p>
			</div>
		</div>
	)
}

interface ConnectCiDialogProps {
	/** The account to connect; null while the dialog is closed. */
	did: Did | null
	/** Every signed-in account that has not connected it yet. */
	choices: readonly Account[]
	onPick: (did: Did) => void
	onClose: () => void
}

function ConnectCiDialog({ did, choices, onPick, onClose }: ConnectCiDialogProps) {
	const { sessions } = useServices()
	const [leaving, setLeaving] = useState(false)
	const connect = () => {
		if (!did) return
		setLeaving(true)
		// Leaves the page for the account's server; on the way back the sign-in holds the add-on.
		void sessions.signIn(did, { returnTo: '/editor#cli', addOn: 'ci' }).catch(() => setLeaving(false))
	}
	return (
		<Dialog
			open={did !== null}
			onClose={onClose}
			title="connect tangled ci"
			footer={
				<>
					<Button variant="primary" data-autofocus busy={leaving} onClick={connect}>
						sign in again
					</Button>
					<Button variant="ghost" onClick={onClose}>
						not now
					</Button>
				</>
			}
		>
			<div className="space-y-3 text-sm">
				{choices.length > 1 && (
					<SelectField
						label="as"
						className="w-52"
						value={did ?? ''}
						onChange={(event) => onPick(event.target.value as Did)}
					>
						{choices.map((account) => (
							<option key={account.did} value={account.did}>
								@{account.handle}
							</option>
						))}
					</SelectField>
				)}
				<p>
					previews deploy from your spindle with an app password, kept there as the secret{' '}
					<code>WISP_APP_PASSWORD</code>. so wisp can put it there for you, it needs one more permission:
				</p>
				<ul className="list-disc space-y-1 pl-5">
					<li>
						<strong>add secrets to your repos on tangled spindles</strong> (<code>sh.tangled.repo.addSecret</code>)
					</li>
					<li>
						<strong>see which secrets a repo has</strong>, names only (<code>sh.tangled.repo.listSecrets</code>), so
						this page can tell you it is set
					</li>
				</ul>
				<p>
					you&apos;ll sign in again and your PDS will show the new request. the app password goes from this page
					straight to the spindle; wisp keeps no copy. secret values can&apos;t be read back by anyone, wisp included.
				</p>
			</div>
		</Dialog>
	)
}
