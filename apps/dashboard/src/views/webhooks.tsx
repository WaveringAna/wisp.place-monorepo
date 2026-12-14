import type { Did } from '@atcute/lexicons'
import type { WebhookCreateInput } from '@wispplace/atproto-utils/webhook-policy'
import { type FormEvent, Fragment, type ReactNode, useId, useState } from 'react'
import { confirmAction } from '../confirm'
import { useAccountStatuses } from '../data/account'
import { groupByAccount } from '../data/groups'
import { keys, useAction } from '../data/query'
import { useDeliveries, useSecrets, useWebhooks } from '../data/webhooks'
import { deleteWebhook, putWebhook } from '../engines/webhooks'
import { plural, timeAgo } from '../format'
import { type RowProps, rowActions, useRovingList } from '../keys'
import {
	ALL_WEBHOOK_EVENTS,
	buildScope,
	canUseLocalLoopbackWebhookHttp,
	type Delivery,
	deliveryFailed,
	eventsFilter,
	type OtherScope,
	type ScopeDraft,
	scopePath,
	WEBHOOK_APPS,
	type Webhook,
	type WebhookEvent,
} from '../model/webhooks'
import { useScope, useServices } from '../services'
import {
	Button,
	CHEVRON,
	type Column,
	DetailRow,
	Dialog,
	Empty,
	Notice,
	Row,
	Section,
	Segmented,
	SelectField,
	Sheet,
	SkeletonRows,
	Stat,
	Status,
	Tag,
	TextField,
	Toggle,
} from '../ui'
import { ActingAsField, useActingAs } from './acting-as'
import { Deliveries } from './deliveries'
import { GroupHead } from './group-head'
import { LoadFailures } from './load-failures'
import { Secrets } from './secrets'

const COLUMNS: readonly Column[] = [
	CHEVRON,
	{ name: 'endpoint' },
	{ name: 'collections', width: '13rem', className: 'max-sm:hidden' },
	{ name: 'options', width: '12rem', className: 'max-sm:hidden' },
	{ name: 'status', width: '7.5rem' },
	{ name: 'last delivery', width: '10rem', align: 'right', className: 'max-sm:hidden' },
]

const allowLoopbackDev = () => canUseLocalLoopbackWebhookHttp(window.location.href)

/** The newest delivery a webhook made, from the recent list of its own account. */
const lastDelivery = (webhook: Webhook, deliveries: readonly Delivery[]) =>
	deliveries
		.filter((delivery) => delivery.did === webhook.did && delivery.rkey === webhook.rkey)
		.reduce<Delivery | undefined>(
			(newest, delivery) => (!newest || delivery.deliveredAt > newest.deliveredAt ? delivery : newest),
			undefined,
		)

export function WebhooksView() {
	const { clients } = useServices()
	const { accounts, shown, several } = useScope()
	const statuses = useAccountStatuses(accounts)
	// Every account's, whichever are listed, so the strip above the sheet stays put from one account to the next.
	const webhooks = useWebhooks(accounts)
	const secrets = useSecrets(accounts)
	const deliveries = useDeliveries(accounts)
	const [creating, setCreating] = useState(false)
	const [expanded, setExpanded] = useState<string | null>(null)
	const inView = <T extends { did: Did }>(rows: readonly T[]) =>
		rows.filter((row) => shown.some((account) => account.did === row.did))
	const groups = groupByAccount(shown, webhooks, webhooks.rows)
	const list = groups.flatMap((group) => group.rows)
	const delivered = inView(deliveries.rows)
	const failed = delivered.filter(deliveryFailed)
	const span = COLUMNS.length

	const remove = useAction((webhook: Webhook) => deleteWebhook(clients(webhook.did), webhook.rkey), {
		invalidates: (webhook) => [keys.webhooks(webhook.did)],
		success: 'webhook deleted',
		failure: 'could not delete webhook',
	})

	const askRemove = async (webhook: Webhook) => {
		const confirmed = await confirmAction({
			title: 'delete this webhook?',
			body: `${webhook.url} stops receiving events.`,
			action: 'delete',
		})
		if (confirmed) remove.mutate(webhook)
	}

	const rowProps = useRovingList(list.length, rowActions(list, { d: askRemove }))

	const row = (webhook: Webhook) => (
		<WebhookRow
			key={webhook.key}
			webhook={webhook}
			last={lastDelivery(webhook, delivered)}
			expanded={expanded === webhook.key}
			onToggle={() => setExpanded((current) => (current === webhook.key ? null : webhook.key))}
			rowProps={rowProps(list.indexOf(webhook))}
			deleting={remove.isPending && remove.variables?.key === webhook.key}
			onDelete={() => askRemove(webhook)}
		/>
	)

	return (
		<>
			<Section
				title="webhooks"
				meta={!webhooks.isPending && plural(list.length, 'webhook')}
				actions={
					<Button variant="primary" onClick={() => setCreating(true)} hotkey="n">
						+ new
					</Button>
				}
			>
				{webhooks.rows.length > 0 && (
					<div className="strip">
						<Stat label="endpoints" value={list.length} note={`${list.filter((hook) => hook.enabled).length} on`} />
						<Stat label="recent deliveries" value={delivered.length} />
						<Stat
							label="failed"
							value={<span className={failed.length ? 'text-bad' : undefined}>{failed.length}</span>}
							note={failed[0]?.url}
						/>
						<Stat label="signing secrets" value={secrets.isPending ? '…' : inView(secrets.rows).length} />
					</div>
				)}
				{webhooks.isPending && <SkeletonRows count={2} />}
				{!several && <LoadFailures what="webhooks" failed={webhooks.failed} />}
				{!several && webhooks.isSettled && webhooks.failed.length === 0 && list.length === 0 && (
					<Empty>no webhooks yet ✦</Empty>
				)}
				{!several && list.length > 0 && <Sheet columns={COLUMNS}>{list.map(row)}</Sheet>}
				{several && !webhooks.isPending && (
					<Sheet columns={COLUMNS}>
						{groups.map((group) => (
							<Fragment key={group.account.did}>
								<GroupHead
									group={group}
									span={span}
									supporter={statuses.get(group.account.did)?.supporter}
									meta={plural(group.rows.length, 'webhook')}
									what="webhooks"
									none="no webhooks yet"
									holds={group.rows.length}
								/>
								{group.rows.map(row)}
							</Fragment>
						))}
					</Sheet>
				)}
			</Section>
			<Secrets webhooks={webhooks.rows} />
			<Deliveries />
			<CreateWebhookDialog open={creating} onClose={() => setCreating(false)} />
		</>
	)
}

interface WebhookRowProps {
	webhook: Webhook
	/** Its newest delivery, from the recent list. */
	last: Delivery | undefined
	expanded: boolean
	onToggle: () => void
	rowProps: RowProps
	deleting: boolean
	onDelete: () => void
}

/** The endpoint's host and path on one line, its query string under it. */
const Endpoint = ({ url }: { url: string }) => {
	const [path, query] = url.replace(/^https?:\/\//, '').split(/\?(.*)/s)
	return (
		<span className="flex min-w-0 flex-col leading-snug">
			<span className="truncate">{path}</span>
			{query && <span className="truncate text-xs font-normal text-ink-soft">?{query}</span>}
		</span>
	)
}

function WebhookRow({ webhook, last, expanded, onToggle, rowProps, deleting, onDelete }: WebhookRowProps) {
	const detailId = useId()
	return (
		<>
			<Row rowProps={rowProps} onActivate={onToggle} expanded={expanded} controls={detailId}>
				<td className="chev" />
				<td className="name max-w-0">
					<Endpoint url={webhook.url} />
				</td>
				<td className="truncate max-sm:hidden">{scopePath(webhook.scope)}</td>
				<td className="max-sm:hidden">
					<span className="flex gap-1">
						{webhook.backlinksOnly ? (
							<Tag tone="lilac">backlinks only</Tag>
						) : (
							webhook.backlinks && <Tag tone="lilac">+ backlinks</Tag>
						)}
						{webhook.secretId && <Tag tone="mint">signed</Tag>}
						{!webhook.backlinks && !webhook.backlinksOnly && !webhook.secretId && '—'}
					</span>
				</td>
				<td>{webhook.enabled ? <Status tone="ok">active</Status> : <Status tone="muted">disabled</Status>}</td>
				<td className="num whitespace-nowrap text-xs max-sm:hidden">
					{last ? (
						<span className="flex flex-col leading-snug">
							{timeAgo(last.deliveredAt)}
							<span className={deliveryFailed(last) ? 'text-bad' : 'opacity-80'}>
								{deliveryFailed(last) ? 'failed' : 'ok'} · {last.eventCollection}
							</span>
						</span>
					) : (
						'—'
					)}
				</td>
			</Row>
			{expanded && (
				<DetailRow id={detailId} span={COLUMNS.length}>
					<dl className="detail-grid">
						<div>
							<dt>endpoint</dt>
							<dd className="break-all">{webhook.url}</dd>
						</div>
						<div>
							<dt>scope</dt>
							<dd className="break-all">{webhook.scope}</dd>
						</div>
						<div>
							<dt>events</dt>
							<dd>{webhook.events.length ? webhook.events.join(' · ') : 'create · update · delete'}</dd>
						</div>
						<div>
							<dt>signed with</dt>
							<dd>{webhook.secretId ?? <span className="text-ink-soft">unsigned</span>}</dd>
						</div>
					</dl>
					<Button variant="danger" className="mt-4" busy={deleting} onClick={onDelete} shortcut="d">
						delete
					</Button>
				</DetailRow>
			)}
		</>
	)
}

function CreateWebhookDialog({ open, onClose }: { open: boolean; onClose: () => void }) {
	const { clients } = useServices()
	const acting = useActingAs()
	const { actor } = acting
	const formId = useId()
	const create = useAction(
		({ did, input }: { did: Did; input: WebhookCreateInput }) =>
			putWebhook(clients(did), input, { allowLoopbackDev: allowLoopbackDev() }),
		{
			invalidates: ({ did }) => [keys.webhooks(did)],
			success: 'webhook created ✦',
			failure: 'could not create webhook',
		},
	)

	return (
		<Dialog
			open={open}
			onClose={onClose}
			title="new webhook"
			footer={
				<>
					<Button variant="ghost" className="ml-auto" onClick={onClose}>
						cancel
					</Button>
					<Button variant="primary" type="submit" form={formId} busy={create.isPending} disabled={!actor}>
						create
					</Button>
				</>
			}
		>
			{actor && (
				<WebhookForm
					// A form for another account starts over: its did and its secrets are different.
					key={actor.did}
					id={formId}
					did={actor.did}
					handle={acting.several ? actor.handle : null}
					picker={<ActingAsField acting={acting} />}
					onSubmit={(input) => create.mutate({ did: actor.did, input }, { onSuccess: onClose })}
				/>
			)}
		</Dialog>
	)
}

const OTHER_SCOPES: { value: OtherScope; label: string }[] = [
	{ value: 'all', label: 'every record' },
	{ value: 'collection', label: 'one collection' },
	{ value: 'record', label: 'one record' },
]

interface WebhookFormProps {
	id: string
	did: Did
	/** Shown when several accounts are signed in, so "your own did" says whose. */
	handle: string | null
	picker: ReactNode
	onSubmit: (input: WebhookCreateInput) => void
}

function WebhookForm({ id, did, handle, picker, onSubmit }: WebhookFormProps) {
	const { accounts } = useScope()
	const secrets = useSecrets(accounts.filter((account) => account.did === did))
	const [scope, setScope] = useState<ScopeDraft>({
		did: '',
		app: null,
		path: '',
		other: 'all',
		collection: '',
		rkey: '',
	})
	const [otherRepo, setOtherRepo] = useState(false)
	const [events, setEvents] = useState<readonly WebhookEvent[]>(ALL_WEBHOOK_EVENTS)
	const [backlinks, setBacklinks] = useState(false)
	const [backlinksOnly, setBacklinksOnly] = useState(false)
	const [error, setError] = useState<string | null>(null)
	const patch = (change: Partial<ScopeDraft>) => setScope((previous) => ({ ...previous, ...change }))
	const scopeAturi = buildScope({ ...scope, did: otherRepo ? scope.did.trim() : did })

	const toggleEvent = (event: WebhookEvent, on: boolean) =>
		setEvents((previous) => ALL_WEBHOOK_EVENTS.filter((name) => (name === event ? on : previous.includes(name))))

	const submit = (event: FormEvent<HTMLFormElement>) => {
		event.preventDefault()
		const form = new FormData(event.currentTarget)
		const url = String(form.get('url') ?? '').trim()
		const secretId = String(form.get('secret') ?? '')
		if (!scopeAturi) return setError('pick what to watch')
		if (events.length === 0) return setError('pick at least one event')
		setError(null)
		const filter = eventsFilter(events)
		onSubmit({
			url,
			scopeAturi,
			backlinks: backlinks || backlinksOnly,
			...(backlinksOnly ? { backlinksOnly: true } : {}),
			...(filter ? { events: filter } : {}),
			...(secretId ? { secretId } : {}),
			enabled: true,
		})
	}

	return (
		<form id={id} onSubmit={submit} className="space-y-4">
			{picker}
			<TextField
				label="endpoint url"
				hint="https only; plain http works for a loopback endpoint during local development"
				name="url"
				type="url"
				required
				maxLength={2048}
				placeholder="https://example.com/webhook"
				spellCheck={false}
				data-autofocus
			/>

			<div>
				<span className="field-label">watch</span>
				<Segmented
					label="app to watch"
					options={WEBHOOK_APPS.map((app) => ({ value: app.id, label: app.label }))}
					value={scope.app}
					onChange={(app) => patch({ app, path: WEBHOOK_APPS.find((entry) => entry.id === app)?.path ?? '' })}
				/>
			</div>

			{scope.app && scope.app !== 'other' && (
				<TextField
					label="collection or glob"
					hint="* matches any collection name at that level"
					value={scope.path}
					onChange={(event) => patch({ path: event.target.value })}
					spellCheck={false}
				/>
			)}

			{scope.app === 'other' && (
				<div className="space-y-2">
					<Segmented label="scope" options={OTHER_SCOPES} value={scope.other} onChange={(other) => patch({ other })} />
					{scope.other !== 'all' && (
						<div className="flex gap-2">
							<TextField
								label="collection"
								className="flex-1"
								value={scope.collection}
								onChange={(event) => patch({ collection: event.target.value })}
								placeholder="app.bsky.feed.post"
								spellCheck={false}
							/>
							{scope.other === 'record' && (
								<TextField
									label="record key"
									className="flex-1"
									value={scope.rkey}
									onChange={(event) => patch({ rkey: event.target.value })}
									spellCheck={false}
								/>
							)}
						</div>
					)}
				</div>
			)}

			<Toggle
				className="flex"
				checked={otherRepo}
				onChange={(event) => setOtherRepo(event.target.checked)}
				label="watch someone else's repo"
				hint={handle ? `defaults to @${handle}'s did` : 'defaults to your own did'}
			/>
			{otherRepo && (
				<TextField
					label="did"
					className="ml-9"
					value={scope.did}
					onChange={(event) => patch({ did: event.target.value })}
					placeholder="did:plc:…"
				/>
			)}

			<p className="break-all text-xs">
				<span className="text-ink-soft">scope → </span>
				<span className="text-rose">{scopeAturi || '…'}</span>
			</p>

			<fieldset className="flex flex-wrap gap-x-5 gap-y-1">
				<legend className="field-label">events</legend>
				{ALL_WEBHOOK_EVENTS.map((name) => (
					<Toggle
						key={name}
						label={name}
						checked={events.includes(name)}
						onChange={(event) => toggleEvent(name, event.target.checked)}
					/>
				))}
			</fieldset>

			<div className="space-y-1">
				<Toggle
					className="flex"
					checked={backlinks || backlinksOnly}
					disabled={backlinksOnly}
					onChange={(event) => setBacklinks(event.target.checked)}
					label="backlinks"
					hint="also fire when other repos reference these records"
				/>
				<Toggle
					className="flex"
					checked={backlinksOnly}
					onChange={(event) => setBacklinksOnly(event.target.checked)}
					label="backlinks only"
					hint="only references from other repos, never changes to the records themselves"
				/>
			</div>

			<SelectField
				label="signing secret"
				hint={
					secrets.isSettled && secrets.rows.length === 0
						? 'create one under signing secrets to sign deliveries'
						: undefined
				}
				name="secret"
				defaultValue=""
			>
				<option value="">none</option>
				{secrets.rows.map((secret) => (
					<option key={secret.key} value={secret.name}>
						{secret.name}
					</option>
				))}
			</SelectField>

			{error && <Notice tone="bad">{error}</Notice>}
		</form>
	)
}
