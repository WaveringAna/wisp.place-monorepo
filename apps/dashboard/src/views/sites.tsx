import type { Did } from '@atcute/lexicons'
import { useQueryClient } from '@tanstack/react-query'
import { Fragment, type KeyboardEvent, useId, useState } from 'react'
import { moveLabel, moveTargets } from '../accounts/move-targets'
import { ok } from '../api/clients'
import { errorText } from '../api/errors'
import { confirmAction } from '../confirm'
import { useAccountStatuses } from '../data/account'
import { groupByAccount } from '../data/groups'
import { keys, useAction } from '../data/query'
import { expectSiteChange, usePdsSync, useSites } from '../data/sites'
import { deleteSite } from '../engines/delete-site'
import { expiresIn, formatBytes, plural, timeAgo } from '../format'
import { type RowProps, rowActions, useRovingList } from '../keys'
import {
	defaultSiteAddress,
	isPreviewSite,
	type PrivateSite,
	type PublicSite,
	type Site,
	type SiteDomain,
	siteAddress,
	siteStatus,
} from '../model/sites'
import { useAccountOf, useConfig, useScope, useServices } from '../services'
import { notify } from '../store'
import {
	Button,
	CHEVRON,
	type Column,
	DetailRow,
	Empty,
	ExternalLink,
	Input,
	Notice,
	openInNewTab,
	Row,
	Section,
	Sheet,
	SkeletonRows,
	Status,
	Tag,
	Toggle,
} from '../ui'
import { Band, BandNote, BandState } from './band'
import { LoadFailures } from './load-failures'
import { MoveSiteDialog } from './move-site'
import { PrivateShares } from './private-shares'
import { SiteConfigDialog } from './site-config'

const COLUMNS: readonly Column[] = [
	CHEVRON,
	{ name: 'name' },
	// Room for `my-site--label.sites.wisp.place`; the name takes what the others leave.
	{ name: 'address', width: '34%' },
	// Room for the longest of each: "needs attention", "1 custom · 2 wisp", "oct 2025".
	{ name: 'status', width: '11rem' },
	{ name: 'domains', width: '11rem', className: 'max-sm:hidden' },
	{ name: 'updated', width: '6rem', align: 'right', className: 'max-sm:hidden' },
]

/** Past this many sites, across every account signed in, a filter earns its place. */
const FILTER_FROM = 9

/** "1 custom · 2 wisp", or a dash when the site only answers at its default address. */
const domainSummary = (domains: readonly SiteDomain[]): string => {
	const custom = domains.filter((domain) => domain.kind === 'custom').length
	const wisp = domains.length - custom
	const parts = [custom && `${custom} custom`, wisp && `${wisp} wisp`].filter(Boolean)
	return parts.length ? parts.join(' · ') : '—'
}

/** Whether the site list is long enough to have its filter, which is when `/` means something. */
export const useSitesFilter = (): boolean => useSites(useScope().accounts).rows.length >= FILTER_FROM

/** From the filter, enter or ↓ goes to the list and esc clears it on the way. */
const onFilterKey = (event: KeyboardEvent<HTMLInputElement>, clear: () => void) => {
	if (!['Enter', 'ArrowDown', 'Escape'].includes(event.key)) return
	event.preventDefault()
	if (event.key === 'Escape') clear()
	const panel = event.currentTarget.closest('[role="tabpanel"]')
	const row = panel?.querySelector<HTMLElement>('[data-row][tabindex="0"]')
	if (row) row.focus()
	else event.currentTarget.blur()
}

export function SitesView({ onDeploy }: { onDeploy: () => void }) {
	const { clients } = useServices()
	const { sitesHost } = useConfig()
	const { accounts, shown, several } = useScope()
	const accountOf = useAccountOf()
	const client = useQueryClient()
	// Every account's sites, whichever are listed: what the heading offers then depends on who is
	// signed in rather than on who is in view, and stays where it is from one account to the next.
	const sites = useSites(accounts)
	const sync = usePdsSync(accounts)
	const [expanded, setExpanded] = useState<string | null>(null)
	const [moving, setMoving] = useState<Site | null>(null)
	const [configuring, setConfiguring] = useState<PublicSite | null>(null)
	const [showPreviews, setShowPreviews] = useState(false)
	const [query, setQuery] = useState('')
	const handleOf = (did: Did) => accountOf(did)?.handle ?? did
	const addressOf = (site: PublicSite) => siteAddress(site, handleOf(site.did), sitesHost)

	const all = sites.rows.filter((site) => shown.some((account) => account.did === site.did))
	// Pull-request previews pile up one per round; they stay out of the way unless asked for.
	const previewCount = all.filter(isPreviewSite).length
	const needle = query.trim().toLowerCase()
	const matches = (site: Site) =>
		site.name.toLowerCase().includes(needle) ||
		(site.kind === 'public' && addressOf(site).toLowerCase().includes(needle))
	const visible = all.filter((site) => showPreviews || !isPreviewSite(site)).filter((site) => !needle || matches(site))
	// With several accounts signed in each one's sites sit together under its band, newest first within it.
	const groups = groupByAccount(shown, sites, visible)
	const list = several ? groups.flatMap((group) => group.rows) : visible

	const remove = useAction(
		async (site: Site) => {
			await deleteSite(clients(site.did), site)
			// Not awaited: the row goes at once and the list catches up behind it.
			void expectSiteChange(client, { kind: 'deleted', did: site.did, key: site.key, name: site.name })
		},
		{
			invalidates: (site) => [keys.domains(site.did)],
			success: (_, site) => `deleted ${site.name}`,
			failure: 'could not delete site',
		},
	)

	/** Private sites open through a short-lived owner handoff rather than a stored URL. */
	const openPrivate = async (site: PrivateSite) => {
		try {
			const { url } = await ok(
				clients(site.did).wisp.post('place.wisp.v2.privateSite.open', { input: { siteId: site.siteId } }),
			)
			openInNewTab(url)
		} catch (error) {
			notify.error(`could not open ${site.name}: ${errorText(error)}`)
		}
	}

	const open = (site: Site) => (site.kind === 'public' ? openInNewTab(`https://${addressOf(site)}`) : openPrivate(site))
	const moveLabelFor = (site: Site) => moveLabel(moveTargets(accounts, site.did))
	const move = (site: Site) => moveLabelFor(site) !== null && setMoving(site)

	const askRemove = async (site: Site) => {
		const confirmed = await confirmAction({
			title: `delete ${site.name}?`,
			body:
				site.kind === 'public'
					? `It is removed from ${several ? `@${handleOf(site.did)}'s` : 'your'} PDS.`
					: 'The private copy and every share link to it stop working right away.',
			action: 'delete',
		})
		if (confirmed) remove.mutate(site)
	}

	// Only a public site has anything to configure; a private one keeps its links in its row.
	const configure = (site: Site) => site.kind === 'public' && setConfiguring(site)
	const rowProps = useRovingList(list.length, rowActions(list, { o: open, c: configure, t: move, d: askRemove }))
	const statuses = useAccountStatuses(accounts)
	const span = COLUMNS.length

	const row = (site: Site) => (
		<SiteRow
			key={site.key}
			site={site}
			handle={handleOf(site.did)}
			address={site.kind === 'public' ? addressOf(site) : null}
			moveLabel={moveLabelFor(site)}
			expanded={expanded === site.key}
			onToggle={() => setExpanded((current) => (current === site.key ? null : site.key))}
			rowProps={rowProps(list.indexOf(site))}
			onOpen={() => open(site)}
			onConfigure={() => configure(site)}
			onMove={() => move(site)}
			onDelete={() => askRemove(site)}
			deleting={remove.isPending && remove.variables?.key === site.key}
		/>
	)

	return (
		<Section
			title="sites"
			meta={!sites.isPending && `${plural(list.length, 'site')}${sync.checking ? ' · checking your pds…' : ''}`}
			actions={
				<>
					{sites.rows.some(isPreviewSite) && (
						<Toggle
							label={plural(previewCount, 'preview')}
							checked={showPreviews}
							disabled={previewCount === 0}
							onChange={(event) => setShowPreviews(event.target.checked)}
						/>
					)}
					{sites.rows.length >= FILTER_FROM && (
						<Input
							type="search"
							aria-label="filter sites"
							placeholder="filter by name or address"
							data-hotkey="/"
							value={query}
							onChange={(event) => setQuery(event.target.value)}
							onKeyDown={(event) => onFilterKey(event, () => setQuery(''))}
							className="w-64 max-sm:order-last max-sm:w-full"
						/>
					)}
					<Button variant="primary" className="max-sm:hidden" onClick={onDeploy}>
						+ deploy
					</Button>
				</>
			}
		>
			{sites.isPending && <SkeletonRows />}
			{!several && <LoadFailures what="sites" failed={sites.failed} />}
			{!several && sites.isSettled && sites.failed.length === 0 && all.length === 0 && (
				<Empty>
					{sync.checking ? 'fetching your sites from your pds ✦' : 'nothing here yet, go put some stuff somewhere ✦'}
				</Empty>
			)}
			{!several && list.length > 0 && (
				<Sheet columns={COLUMNS} stack>
					{list.map(row)}
				</Sheet>
			)}
			{several && !sites.isPending && (
				<Sheet columns={COLUMNS} stack>
					{groups
						// A filter that leaves an account with nothing takes its band away too.
						.filter((group) => !needle || group.rows.length > 0)
						.map((group) => (
							<Fragment key={group.account.did}>
								<Band
									account={group.account}
									span={span}
									supporter={statuses.get(group.account.did)?.supporter}
									meta={group.state === 'ready' && plural(group.rows.length, 'site')}
								/>
								<BandState span={span} what="sites" state={group.state} error={group.error && errorText(group.error)} />
								{group.state === 'ready' && group.rows.length === 0 && (
									<BandNote span={span}>
										<span className="absent">no sites yet</span>
									</BandNote>
								)}
								{group.rows.map(row)}
							</Fragment>
						))}
				</Sheet>
			)}
			<MoveSiteDialog site={moving} onClose={() => setMoving(null)} />
			<SiteConfigDialog
				site={configuring}
				onClose={() => setConfiguring(null)}
				onDelete={(site) => {
					setConfiguring(null)
					void askRemove(site)
				}}
			/>
		</Section>
	)
}

interface SiteRowProps {
	site: Site
	handle: string
	/** What a visitor types; null for a private site. */
	address: string | null
	/** What the button that moves it says, or null with no other account to move it to. */
	moveLabel: string | null
	expanded: boolean
	onToggle: () => void
	rowProps: RowProps
	onOpen: () => void
	onConfigure: () => void
	onMove: () => void
	onDelete: () => void
	deleting: boolean
}

const SiteStatus = ({ site }: { site: Site }) => {
	const { tone, label } = siteStatus(site)
	return <Status tone={tone}>{label}</Status>
}

function SiteRow({
	site,
	handle,
	address,
	moveLabel,
	expanded,
	onToggle,
	rowProps,
	onOpen,
	onConfigure,
	onMove,
	onDelete,
	deleting,
}: SiteRowProps) {
	const detailId = useId()
	const isPublic = site.kind === 'public'

	return (
		<>
			<Row rowProps={rowProps} onActivate={onToggle} expanded={expanded} controls={detailId}>
				<td className="chev" />
				<td className="name cell-main truncate" title={site.name}>
					{site.name}
				</td>
				<td className="cell-sub truncate text-[0.8rem]" title={address ?? undefined}>
					{isPublic ? address : <span className="absent">private link · {expiresIn(site.expiresAt)}</span>}
				</td>
				<td className="cell-side">
					<SiteStatus site={site} />
				</td>
				<td className="whitespace-nowrap max-sm:hidden">{isPublic ? domainSummary(site.domains) : '—'}</td>
				<td className="num whitespace-nowrap text-xs max-sm:hidden">
					{timeAgo(isPublic ? site.updatedAt : site.createdAt)}
				</td>
			</Row>
			{expanded && (
				<DetailRow id={detailId} span={COLUMNS.length}>
					{isPublic ? (
						<>
							{site.needsAttention && !site.settling && (
								<Notice tone="warn">
									needs attention: the host could not fetch this site's files from its PDS, so missing files fail to
									load. redeploy to fix it.
								</Notice>
							)}
							<PublicSiteDetail site={site} handle={handle} />
						</>
					) : (
						<PrivateSiteDetail site={site} onOpen={onOpen} />
					)}
					<div className="mt-4 flex flex-wrap gap-2">
						<Button onClick={onOpen} shortcut="o">
							open
						</Button>
						{isPublic && (
							<Button onClick={onConfigure} shortcut="c">
								configure
							</Button>
						)}
						{moveLabel && (
							<Button onClick={onMove} shortcut="t">
								{moveLabel}
							</Button>
						)}
						<Button variant="danger" onClick={onDelete} busy={deleting} shortcut="d">
							delete
						</Button>
					</div>
				</DetailRow>
			)}
		</>
	)
}

function PublicSiteDetail({ site, handle }: { site: PublicSite; handle: string }) {
	const { sitesHost } = useConfig()
	const address = site.address?.text ?? defaultSiteAddress(sitesHost, handle, site.rkey)
	return (
		<dl className="detail-grid">
			<div>
				<dt>domains</dt>
				<dd className="flex flex-wrap gap-x-4 gap-y-1">
					{site.domains.length === 0 && <span className="text-ink-soft">none yet, configure to map one</span>}
					{site.domains.map((domain) => (
						<span key={domain.domain} className="inline-flex items-center gap-2">
							<ExternalLink href={`https://${domain.domain}`}>{domain.domain}</ExternalLink>
							<Tag tone={domain.kind === 'custom' ? 'mint' : undefined}>{domain.kind}</Tag>
						</span>
					))}
				</dd>
			</div>
			<div>
				<dt>address</dt>
				<dd>
					<ExternalLink href={`https://${address}`}>{address}</ExternalLink>
				</dd>
			</div>
			<div>
				<dt>updated</dt>
				<dd>
					{timeAgo(site.updatedAt)} <span className="text-ink-soft">· created {timeAgo(site.createdAt)}</span>
				</dd>
			</div>
		</dl>
	)
}

function PrivateSiteDetail({ site, onOpen }: { site: PrivateSite; onOpen: () => void }) {
	return (
		<dl className="detail-grid">
			<div>
				<dt>address</dt>
				<dd>
					<button type="button" onClick={onOpen} className="text-left text-rose hover:underline">
						{site.address} <span aria-hidden="true">↗</span>
					</button>
				</dd>
			</div>
			<div>
				<dt>contents</dt>
				<dd>
					{plural(site.fileCount, 'file')} · {formatBytes(site.totalBytes)}
				</dd>
			</div>
			<div>
				<dt>expiry</dt>
				<dd>{expiresIn(site.expiresAt)}</dd>
			</div>
			<div className="detail-wide">
				<PrivateShares did={site.did} siteId={site.siteId} />
			</div>
		</dl>
	)
}
