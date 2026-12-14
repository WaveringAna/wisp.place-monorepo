import type { Did } from '@atcute/lexicons'
import { type FormEvent, Fragment, useId, useState } from 'react'
import { ok } from '../api/clients'
import { confirmAction } from '../confirm'
import { useAccountStatuses } from '../data/account'
import { groupByAccount } from '../data/groups'
import { keys, useAction } from '../data/query'
import { useSecrets } from '../data/webhooks'
import { plural, timeAgo } from '../format'
import { type RowProps, rowActions, useRovingList } from '../keys'
import type { Secret, Webhook } from '../model/webhooks'
import { useAccountOf, useScope, useServices } from '../services'
import {
	AddLabel,
	Button,
	CHEVRON,
	type Column,
	CopyButton,
	DetailRow,
	Notice,
	Row,
	Section,
	Sheet,
	SkeletonRows,
	TextField,
} from '../ui'
import { ActingAsField, useActingAs } from './acting-as'
import { GroupHead } from './group-head'
import { LoadFailures } from './load-failures'

const COLUMNS: readonly Column[] = [
	CHEVRON,
	{ name: 'name' },
	{ name: 'signs', width: '10rem', className: 'max-sm:hidden' },
	{ name: 'created', width: '7rem', align: 'right', className: 'max-sm:hidden' },
	{ name: 'rotated', width: '7rem', align: 'right' },
]

/** A token shown once, with whose it is. */
interface Revealed {
	did: Did
	name: string
	token: string
}

export function Secrets({ webhooks }: { webhooks: readonly Webhook[] }) {
	const { clients } = useServices()
	const { accounts, shown, several } = useScope()
	const accountOf = useAccountOf()
	const statuses = useAccountStatuses(accounts)
	const secrets = useSecrets(accounts)
	const acting = useActingAs()
	const [expanded, setExpanded] = useState<string | null>(null)
	const [revealed, setRevealed] = useState<Revealed | null>(null)
	const groups = groupByAccount(shown, secrets, secrets.rows)
	const list = groups.flatMap((group) => group.rows)
	const span = COLUMNS.length

	const create = useAction(
		({ did, name }: { did: Did; name: string }) =>
			ok(clients(did).wisp.post('place.wisp.v2.secret.create', { input: { name } })),
		{
			invalidates: ({ did }) => [keys.secrets(did)],
			success: (_, { name }) => `created ${name}`,
			failure: 'could not create secret',
		},
	)
	const rotate = useAction(
		(secret: Secret) =>
			ok(clients(secret.did).wisp.post('place.wisp.v2.secret.rotate', { input: { name: secret.name } })),
		{
			invalidates: (secret) => [keys.secrets(secret.did)],
			success: (_, secret) => `rotated ${secret.name}`,
			failure: 'could not rotate secret',
		},
	)
	const remove = useAction(
		(secret: Secret) =>
			ok(clients(secret.did).wisp.post('place.wisp.v2.secret.delete', { input: { name: secret.name }, as: null })),
		{
			invalidates: (secret) => [keys.secrets(secret.did)],
			success: (_, secret) => `deleted ${secret.name}`,
			failure: 'could not delete secret',
		},
	)

	const askRotate = async (secret: Secret) => {
		const confirmed = await confirmAction({
			title: `rotate ${secret.name}?`,
			body: 'The old token stops verifying deliveries as soon as the new one is issued.',
			action: 'rotate',
		})
		if (confirmed)
			rotate.mutate(secret, { onSuccess: ({ token }) => setRevealed({ did: secret.did, name: secret.name, token }) })
	}

	const askRemove = async (secret: Secret) => {
		const confirmed = await confirmAction({
			title: `delete ${secret.name}?`,
			body: 'Webhooks signed with it start sending unsigned deliveries.',
			action: 'delete',
		})
		if (confirmed) remove.mutate(secret)
	}

	const submit = (event: FormEvent<HTMLFormElement>) => {
		event.preventDefault()
		const form = event.currentTarget
		const name = String(new FormData(form).get('name') ?? '').trim()
		const did = acting.actor?.did
		if (!did) return
		create.mutate(
			{ did, name },
			{
				onSuccess: ({ token }) => {
					setRevealed({ did, name, token })
					form.reset()
				},
			},
		)
	}

	const rowProps = useRovingList(list.length, rowActions(list, { r: askRotate, d: askRemove }))

	const row = (secret: Secret) => (
		<SecretRow
			key={secret.key}
			secret={secret}
			usedBy={webhooks
				.filter((webhook) => webhook.did === secret.did && webhook.secretId === secret.name)
				.map((webhook) => webhook.url)}
			expanded={expanded === secret.key}
			onToggle={() => setExpanded((current) => (current === secret.key ? null : secret.key))}
			rowProps={rowProps(list.indexOf(secret))}
			rotating={rotate.isPending && rotate.variables?.key === secret.key}
			deleting={remove.isPending && remove.variables?.key === secret.key}
			onRotate={() => askRotate(secret)}
			onDelete={() => askRemove(secret)}
		/>
	)

	return (
		<Section title="signing secrets" meta="deliveries carry an hmac signature your endpoint can check">
			{revealed && (
				<Notice>
					token for <strong className="text-ink">{revealed.name}</strong>
					{several && ` on @${accountOf(revealed.did)?.handle ?? revealed.did}`}, copy it now, it will not be shown
					again: <code className="break-all text-ink">{revealed.token}</code> <CopyButton text={revealed.token} />
				</Notice>
			)}
			{secrets.isPending && <SkeletonRows count={1} />}
			{!several && <LoadFailures what="signing secrets" failed={secrets.failed} />}
			{!secrets.isPending && (
				<Sheet
					columns={COLUMNS}
					form={
						<form onSubmit={submit} className="contents">
							<ActingAsField acting={acting} className="w-52 shrink-0" />
							<TextField
								label={<AddLabel>new secret</AddLabel>}
								className="field"
								name="name"
								required
								maxLength={64}
								pattern="[A-Za-z0-9._\-]+"
								title="1–64 letters, digits, dots, underscores or hyphens"
								placeholder="my-server"
								autoComplete="off"
								spellCheck={false}
							/>
							<Button variant="primary" type="submit" busy={create.isPending} disabled={!acting.actor}>
								create
							</Button>
						</form>
					}
				>
					{groups.map((group) => (
						<Fragment key={group.account.did}>
							{several && (
								<GroupHead
									group={group}
									span={span}
									supporter={statuses.get(group.account.did)?.supporter}
									meta={plural(group.rows.length, 'secret')}
									what="signing secrets"
									none="no secrets yet"
									holds={group.rows.length}
								/>
							)}
							{group.rows.map(row)}
						</Fragment>
					))}
				</Sheet>
			)}
		</Section>
	)
}

interface SecretRowProps {
	secret: Secret
	usedBy: string[]
	expanded: boolean
	onToggle: () => void
	rowProps: RowProps
	rotating: boolean
	deleting: boolean
	onRotate: () => void
	onDelete: () => void
}

function SecretRow({
	secret,
	usedBy,
	expanded,
	onToggle,
	rowProps,
	rotating,
	deleting,
	onRotate,
	onDelete,
}: SecretRowProps) {
	const detailId = useId()
	return (
		<>
			<Row rowProps={rowProps} onActivate={onToggle} expanded={expanded} controls={detailId}>
				<td className="chev" />
				<td className="name max-w-0 truncate">{secret.name}</td>
				<td className="max-sm:hidden">{usedBy.length ? plural(usedBy.length, 'webhook') : '—'}</td>
				<td className="num whitespace-nowrap text-xs max-sm:hidden">{timeAgo(secret.createdAt)}</td>
				<td className="num whitespace-nowrap text-xs">{secret.lastRotatedAt ? timeAgo(secret.lastRotatedAt) : '—'}</td>
			</Row>
			{expanded && (
				<DetailRow id={detailId} span={COLUMNS.length}>
					<dl className="detail-grid">
						<div>
							<dt>signs</dt>
							<dd>
								{usedBy.length === 0 && <span className="text-ink-soft">no webhooks yet</span>}
								{usedBy.map((url) => (
									<span key={url} className="block break-all">
										{url}
									</span>
								))}
							</dd>
						</div>
						<div>
							<dt>created</dt>
							<dd>{new Date(secret.createdAt).toLocaleString()}</dd>
						</div>
					</dl>
					<div className="mt-4 flex gap-2">
						<Button busy={rotating} onClick={onRotate} shortcut="r">
							rotate
						</Button>
						<Button variant="danger" busy={deleting} onClick={onDelete} shortcut="d">
							delete
						</Button>
					</div>
				</DetailRow>
			)}
		</>
	)
}
