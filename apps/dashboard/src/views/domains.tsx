import type { Did } from '@atcute/lexicons'
import { useQuery } from '@tanstack/react-query'
import { type FormEvent, Fragment, type ReactNode, useEffect, useState } from 'react'
import { moveTargets } from '../accounts/move-targets'
import type { Account } from '../accounts/types'
import { type AccountClients, ok } from '../api/clients'
import { errorText, isXrpcError } from '../api/errors'
import { confirmAction } from '../confirm'
import { type AccountStatus, useAccountStatuses } from '../data/account'
import { type DomainGroup, groupDomains, useDomains } from '../data/domains'
import { keys, useAction } from '../data/query'
import { useSites } from '../data/sites'
import { plural } from '../format'
import { rowActions, useRovingList } from '../keys'
import {
	addressSuffix,
	type CustomDomain,
	type Domain,
	domainKey,
	suffixForLabel,
	type WispDomain,
} from '../model/domains'
import { useConfig, useScope, useServices } from '../services'
import { notify } from '../store'
import {
	AddLabel,
	Button,
	type Column,
	CopyButton,
	DetailRow,
	Dialog,
	Notice,
	openInNewTab,
	Row,
	RowActions,
	Section,
	Sheet,
	SkeletonRows,
	Status,
	Tag,
	TextField,
} from '../ui'
import { ActingAsField, useActingAs } from './acting-as'
import { Band, BandNote, BandState } from './band'
import { LoadFailures } from './load-failures'
import { MarqueSetup, useMarque } from './marque-setup'
import { type DomainMove, MoveDomainDialog } from './move-domain'

/** Regional hosting nodes, for providers that cannot point a CNAME at the apex. */
const HOSTING_NODES = [
	{ region: 'us east (virginia)', ipv4: '150.136.127.67', ipv6: '2603:c020:4025:5700:0:81b3:1abb:a401' },
	{ region: 'us west (california)', ipv4: '152.44.44.138', ipv6: '2604:ed40:1000:1711:ec1e:4bff:fef1:2e55' },
	{ region: 'europe (netherlands)', ipv4: '152.53.121.97', ipv6: '2a0a:4cc0:c0:44af:c886:d7ff:febd:2a06' },
	{ region: 'asia (singapore)', ipv4: '213.163.207.16', ipv6: '2a04:3543:1000:2310:ec1e:4bff:fef1:608b' },
] as const

const openDomain = (domain: string) => openInNewTab(`https://${domain}`)

/** What wisp said when asked to check a custom domain's DNS. */
interface Verdict {
	verified: boolean
	error?: string
	warning?: string
}

// Both sheets share their columns' widths, so the tab reads as one table in two parts.
const SERVES: Column = { name: 'serves', width: '20%', className: 'max-sm:hidden' }
const ACTIONS: Column = { name: 'actions', label: '', width: '20rem' }

/** `?dns=<domain key>`, left by the sign-in that let wisp edit marque dns, reopens that domain's dialog. */
const dnsParam = (): string | null => new URLSearchParams(window.location.search).get('dns')

const WISP_COLUMNS: readonly Column[] = [{ name: 'subdomain' }, SERVES, { name: 'status', width: '10.5rem' }, ACTIONS]

const CUSTOM_COLUMNS: readonly Column[] = [{ name: 'domain' }, SERVES, { name: 'dns', width: '10.5rem' }, ACTIONS]

/** The site a domain points at, or a quiet "not mapped". */
const Serves = ({ site }: { site: string | null }) => (
	<td className="truncate max-sm:hidden">{site ?? <span className="absent">not mapped</span>}</td>
)

/** "8 claimed" for an account without a limit, "2/3 free" for one with. */
const claimMeta = (count: number, status: AccountStatus | undefined) =>
	status?.wispSubdomains == null ? `${count} claimed` : `${count}/${status.wispSubdomains} free`

export function DomainsView() {
	const { clients } = useServices()
	const { accounts, shown, several } = useScope()
	// Every account's domains, whichever are listed: a domain still waiting for dns says so above
	// the sheets whoever is in view.
	const domains = useDomains(accounts)
	const groups = groupDomains(shown, domains)
	const [dnsFor, setDnsFor] = useState<string | null>(dnsParam)
	useEffect(() => {
		const url = new URL(window.location.href)
		if (!url.searchParams.has('dns')) return
		url.searchParams.delete('dns')
		window.history.replaceState(null, '', url)
	}, [])
	const [moving, setMoving] = useState<DomainMove | null>(null)
	const [verdicts, setVerdicts] = useState<Record<string, Verdict>>({})
	const custom = domains.rows.flatMap((row) => row.custom)

	const verify = useAction(
		(domain: CustomDomain) =>
			ok(clients(domain.did).wisp.post('place.wisp.v2.domain.verify', { input: { domain: domain.domain } })),
		{ invalidates: (domain) => [keys.domains(domain.did)], failure: 'could not check dns' },
	)

	const runVerify = (domain: CustomDomain) =>
		verify.mutate(domain, {
			onSuccess: (result) => {
				setVerdicts((previous) => ({ ...previous, [domainKey(domain)]: result }))
				if (result.verified) notify.ok(`${domain.domain} verified ✓`)
			},
		})

	const viewing = custom.find((domain) => domainKey(domain) === dnsFor)
	const waiting = custom.filter((domain) => !domain.verified)
	const movable = (domain: Domain) => moveTargets(accounts, domain.did).length > 0
	const candidates = {
		wisp: groups.flatMap((group): Domain[] => group.wisp).filter(movable),
		custom: groups.flatMap((group): Domain[] => group.custom).filter(movable),
	}
	/** Opens the move on `start`, or on the first domain of its kind that can go anywhere. */
	const move = (kind: Domain['kind'], start?: Domain) => {
		const among = candidates[kind]
		const first = start && among.includes(start) ? start : among[0]
		if (first) setMoving({ candidates: among, start: first })
	}
	const lists = (kind: Domain['kind']): ListProps => ({
		groups,
		pending: domains.isPending,
		// Offered by who is signed in, not by who is in view, so the heading does not change with the account.
		move:
			accounts.filter((account) => account.status === 'ready').length > 1
				? { possible: candidates[kind].length > 0, start: (domain) => move(kind, domain) }
				: null,
	})

	return (
		<>
			{waiting.map((domain) => (
				<div key={domainKey(domain)} className="callout" role="status">
					<span>
						<strong>{domain.domain}</strong> is waiting for dns
					</span>
					<span className="ml-auto flex gap-1">
						<Button onClick={() => setDnsFor(domainKey(domain))}>records</Button>
						<Button
							busy={
								verify.isPending && verify.variables !== undefined && domainKey(verify.variables) === domainKey(domain)
							}
							onClick={() => runVerify(domain)}
						>
							check
						</Button>
					</span>
				</div>
			))}
			{!several && <LoadFailures what="domains" failed={domains.failed} />}
			<WispDomains {...lists('wisp')} />
			<CustomDomains {...lists('custom')} verdicts={verdicts} onVerify={runVerify} onShowDns={setDnsFor} />
			<DnsDialog
				domain={viewing}
				verifying={verify.isPending}
				verdict={viewing && verdicts[domainKey(viewing)]}
				onVerify={runVerify}
				onClose={() => setDnsFor(null)}
			/>
			<MoveDomainDialog move={moving} onClose={() => setMoving(null)} />
		</>
	)
}

interface ListProps {
	/** One per account in view. With one account signed in there is one, and no band over it. */
	groups: readonly DomainGroup[]
	pending: boolean
	/** Null with one account signed in: there is nowhere for a domain to go. */
	move: {
		/** False while nothing listed here can go anywhere. */
		possible: boolean
		/** On a row's domain, or on the first one when none is given. */
		start: (domain?: Domain) => void
	} | null
}

/** The one button for moving a domain to another account. `t` on a row opens the same thing on that row. */
const MoveAction = ({ move }: Pick<ListProps, 'move'>) =>
	move && (
		<Button variant="ghost" shortcut="t" disabled={!move.possible} onClick={() => move.start()}>
			move to account…
		</Button>
	)

interface GroupHeadProps {
	group: DomainGroup
	span: number
	supporter: boolean | undefined
	meta: string
	/** Said under the band of an account that holds none. */
	none: string
	holds: number
}

/** An account's band, and under it why there are no rows when there are none. */
const GroupHead = ({ group, span, supporter, meta, none, holds }: GroupHeadProps) => (
	<>
		<Band account={group.account} span={span} supporter={supporter} meta={group.state === 'ready' && meta} />
		<BandState span={span} what="domains" state={group.state} error={group.error && errorText(group.error)} />
		{group.state === 'ready' && holds === 0 && (
			<BandNote span={span}>
				<span className="absent">{none}</span>
			</BandNote>
		)}
	</>
)

function WispDomains({ groups, pending, move }: ListProps) {
	const { clients } = useServices()
	const { accounts, several } = useScope()
	const { sitesHost } = useConfig()
	const statuses = useAccountStatuses(accounts)
	const sites = useSites(accounts)
	const acting = useActingAs()
	const wisp = groups.flatMap((group) => group.wisp)
	const span = WISP_COLUMNS.length

	const release = useAction(
		(domain: WispDomain) =>
			ok(clients(domain.did).wisp.post('place.wisp.v2.domain.delete', { input: { domain: domain.domain } })),
		{
			invalidates: (domain) => [keys.domains(domain.did), keys.sites(domain.did)],
			success: (_, domain) => `released ${domain.domain}`,
			failure: 'could not remove domain',
		},
	)

	const makeDefault = useAction(
		(domain: WispDomain) =>
			ok(clients(domain.did).wisp.post('place.wisp.v2.domain.setDefault', { input: { domain: domain.domain } })),
		{
			invalidates: (domain) => [keys.domains(domain.did), keys.sites(domain.did)],
			success: ({ domain }) => `${domain} is the default now`,
			failure: 'could not change the default',
		},
	)

	const chooseDefault = (domain: WispDomain) => {
		if (!domain.sitesDefault) makeDefault.mutate(domain)
	}

	const askRelease = async (domain: WispDomain) => {
		const readdressed = sites.rows.filter(
			(site) => site.kind === 'public' && site.did === domain.did && site.address?.domain === domain.domain,
		).length
		const confirmed = await confirmAction({
			title: `release ${domain.domain}?`,
			body: `${readdressed > 0 ? `${plural(readdressed, 'site')} under it ${readdressed === 1 ? 'changes' : 'change'} address. ` : ''}Someone else could claim it afterwards.`,
			action: 'release',
		})
		if (confirmed) release.mutate(domain)
	}

	const rowProps = useRovingList(
		wisp.length,
		rowActions(wisp, { o: (domain) => openDomain(domain.domain), m: chooseDefault, t: move?.start, d: askRelease }),
	)

	const actorHeld = groups.find((group) => group.account.did === acting.actor?.did)?.wisp.length ?? 0
	const actorLimit = (acting.actor && statuses.get(acting.actor.did)?.wispSubdomains) ?? null
	const fullAt = actorLimit !== null && actorHeld >= actorLimit ? actorLimit : null
	const only = several ? undefined : groups[0]

	return (
		<Section
			title="wisp.place subdomains"
			meta={
				!pending &&
				(only ? claimMeta(only.wisp.length, statuses.get(only.account.did)) : several && `${wisp.length} claimed`)
			}
			actions={<MoveAction move={move} />}
		>
			{pending && <SkeletonRows count={2} />}
			{!pending && (
				<Sheet
					columns={WISP_COLUMNS}
					stack
					form={
						// With several accounts the form keeps its shape and says so in its hint: it is the
						// same form for the next account over.
						fullAt !== null && !several ? (
							<p className="grow self-center text-ink-soft">all {fullAt} free subdomains claimed ✦</p>
						) : (
							<ClaimForm fullAt={fullAt} />
						)
					}
				>
					{groups.map((group) => (
						<Fragment key={group.account.did}>
							{several && (
								<GroupHead
									group={group}
									span={span}
									supporter={statuses.get(group.account.did)?.supporter}
									meta={claimMeta(group.wisp.length, statuses.get(group.account.did))}
									none="none claimed yet"
									holds={group.wisp.length}
								/>
							)}
							{group.wisp.map((domain) => (
								<Row
									key={domainKey(domain)}
									rowProps={rowProps(wisp.indexOf(domain))}
									onActivate={() => openDomain(domain.domain)}
								>
									<td className="name cell-main">
										<span className="block truncate">{domain.domain}</span>
										<span className="cell-note">
											<span className="truncate">
												+ <i>site</i>
												{addressSuffix(domain.domain, sitesHost)}
											</span>
											{domain.sitesDefault && <Tag tone="pink">default</Tag>}
										</span>
									</td>
									<Serves site={domain.rkey} />
									<td className="cell-side">
										{domain.rkey ? <Status tone="ok">serving</Status> : <Status tone="muted">not mapped</Status>}
									</td>
									<RowActions>
										{!domain.sitesDefault && (
											<Button
												variant="ghost"
												tabIndex={-1}
												busy={makeDefault.isPending && makeDefault.variables?.domain === domain.domain}
												onClick={() => chooseDefault(domain)}
											>
												make default
											</Button>
										)}
										<Button variant="ghost" tabIndex={-1} onClick={() => openDomain(domain.domain)}>
											open
										</Button>
										<Button
											variant="danger"
											tabIndex={-1}
											busy={release.isPending && release.variables?.domain === domain.domain}
											onClick={() => askRelease(domain)}
										>
											release
										</Button>
									</RowActions>
								</Row>
							))}
						</Fragment>
					))}
				</Sheet>
			)}
		</Section>
	)
}

interface CustomDomainsProps extends ListProps {
	verdicts: Record<string, Verdict>
	onVerify: (domain: CustomDomain) => void
	onShowDns: (key: string) => void
}

function CustomDomains({ groups, pending, move, verdicts, onVerify, onShowDns }: CustomDomainsProps) {
	const { clients } = useServices()
	const { accounts, several } = useScope()
	const statuses = useAccountStatuses(accounts)
	const custom = groups.flatMap((group) => group.custom)
	const columns = CUSTOM_COLUMNS

	const remove = useAction(
		(domain: CustomDomain) =>
			ok(clients(domain.did).wisp.post('place.wisp.v2.domain.delete', { input: { domain: domain.domain } })),
		{
			invalidates: (domain) => [keys.domains(domain.did), keys.sites(domain.did)],
			success: (_, domain) => `removed ${domain.domain}`,
			failure: 'could not remove domain',
		},
	)

	const askRemove = async (domain: CustomDomain) => {
		const confirmed = await confirmAction({
			title: `remove ${domain.domain}?`,
			body: 'It stops serving your site. Your DNS records are left alone.',
			action: 'remove',
		})
		if (confirmed) remove.mutate(domain)
	}

	const rowProps = useRovingList(
		custom.length,
		rowActions(custom, {
			o: (domain) => openDomain(domain.domain),
			v: (domain) => !domain.verified && onVerify(domain),
			t: move?.start,
			d: askRemove,
		}),
	)

	return (
		<Section
			title="custom domains"
			meta={!pending && plural(custom.length, 'domain')}
			actions={<MoveAction move={move} />}
		>
			{pending && <SkeletonRows count={2} />}
			{!pending && (
				<Sheet columns={columns} stack form={<AddDomainForm onAdded={onShowDns} />}>
					{groups.map((group) => (
						<Fragment key={group.account.did}>
							{several && (
								<GroupHead
									group={group}
									span={columns.length}
									supporter={statuses.get(group.account.did)?.supporter}
									meta={plural(group.custom.length, 'domain')}
									none="none added yet"
									holds={group.custom.length}
								/>
							)}
							{group.custom.map((domain) => {
								const verdict = verdicts[domainKey(domain)]
								return (
									<Fragment key={domainKey(domain)}>
										<Row rowProps={rowProps(custom.indexOf(domain))} onActivate={() => onShowDns(domainKey(domain))}>
											<td className="name cell-main truncate">{domain.domain}</td>
											<Serves site={domain.rkey} />
											<td className="cell-side">
												{domain.verified ? (
													<Status tone="ok">verified</Status>
												) : (
													<Status tone="warn">waiting for dns</Status>
												)}
											</td>
											<RowActions>
												{!domain.verified && (
													<Button variant="ghost" tabIndex={-1} onClick={() => onVerify(domain)}>
														check
													</Button>
												)}
												<Button variant="ghost" tabIndex={-1} onClick={() => onShowDns(domainKey(domain))}>
													dns
												</Button>
												<Button variant="ghost" tabIndex={-1} onClick={() => openDomain(domain.domain)}>
													open
												</Button>
												<Button
													variant="danger"
													tabIndex={-1}
													busy={
														remove.isPending &&
														remove.variables !== undefined &&
														domainKey(remove.variables) === domainKey(domain)
													}
													onClick={() => askRemove(domain)}
												>
													remove
												</Button>
											</RowActions>
										</Row>
										{verdict && (
											<DetailRow id={`verdict-${domain.id}`} span={columns.length}>
												<VerdictNotice result={verdict} />
											</DetailRow>
										)}
									</Fragment>
								)
							})}
						</Fragment>
					))}
				</Sheet>
			)}
			<p className="hint mt-3">
				no domain yet? get one at{' '}
				<a
					href="https://marque.at"
					target="_blank"
					rel="noopener"
					className="text-rose underline-offset-2 hover:underline"
				>
					marque.at ↗
				</a>
			</p>
		</Section>
	)
}

function VerdictNotice({ result }: { result: Verdict | undefined }) {
	if (!result) return null
	if (!result.verified)
		return <Notice tone="bad">{result.error ?? 'records not found yet, dns can take a few minutes'}</Notice>
	return result.warning ? <Notice tone="warn">{result.warning}</Notice> : null
}

function useDebouncedValue<T>(value: T, delay: number): T {
	const [debounced, setDebounced] = useState(value)
	useEffect(() => {
		const timer = setTimeout(() => setDebounced(value), delay)
		return () => clearTimeout(timer)
	}, [value, delay])
	return debounced
}

type Availability = { available: true } | { available: false; reason: 'taken' | 'invalid' }

/** The acting account's DID inside an action; a form is only ever submitted as someone. */
const signedIn = (did: Did | undefined): Did => {
	if (!did) throw new Error('nobody is signed in')
	return did
}

/** Asks wisp whether a subdomain is free. A name wisp will not accept at all is its own answer, not a failure. */
const checkAvailability = async ({ wisp }: AccountClients, domain: string): Promise<Availability> => {
	try {
		const { status } = await ok(wisp.get('place.wisp.v2.domain.getStatus', { params: { domain } }))
		return status === 'unclaimed' ? { available: true } : { available: false, reason: 'taken' }
	} catch (error) {
		if (isXrpcError(error, 'InvalidDomain') || isXrpcError(error, 'InvalidRequest'))
			return { available: false, reason: 'invalid' }
		throw error
	}
}

/** A subdomain name as it is typed, checked once typing pauses, and the action that claims it for `actor`. */
export function useSubdomainClaim(actor: Account | undefined) {
	const { clients } = useServices()
	const { baseHost } = useConfig()
	const [handle, setHandle] = useState('')
	const name = handle.trim().toLowerCase()
	const checked = useDebouncedValue(name, 300)
	// Taken here, not as `actor.did` inside the callbacks: with nobody signed in there is no actor, and
	// what a callback reads off its captures is read while rendering.
	const did = actor?.did
	const availability = useQuery({
		queryKey: keys.wispAvailability(checked),
		queryFn: () => checkAvailability(clients(signedIn(did)), `${checked}.${baseHost}`),
		enabled: checked !== '' && did !== undefined,
		staleTime: 10_000,
	})
	// Sites gain their subdomain address with a first claim, so the site list is refetched too.
	const claim = useAction(
		(label: string) =>
			ok(clients(signedIn(did)).wisp.post('place.wisp.v2.domain.claimSubdomain', { input: { handle: label } })),
		{
			invalidates: () => (actor ? [keys.domains(actor.did), keys.sites(actor.did)] : []),
			success: ({ domain }) => `claimed ${domain} ✦`,
			failure: 'could not claim',
		},
	)

	const settled = name === checked && availability.isSuccess && !availability.isFetching
	const available = settled && availability.data.available
	const invalid = settled && !availability.data.available && availability.data.reason === 'invalid'

	const submit = (event: FormEvent) => {
		event.preventDefault()
		if (available && actor) claim.mutate(name, { onSuccess: () => setHandle('') })
	}

	return { handle, setHandle, name, settled, available, invalid, claiming: claim.isPending, submit }
}

export type SubdomainClaim = ReturnType<typeof useSubdomainClaim>

/** checking…, available or taken; `note`, when there is one, follows "available" with what the claim gives. */
export const ClaimHint = ({ claim, note }: { claim: SubdomainClaim; note: ReactNode }) => (
	<span aria-live="polite">
		{claim.name && !claim.settled && 'checking…'}
		{claim.available && (
			<>
				<span className="text-ok">✓ available</span>
				{note && <> · {note}</>}
			</>
		)}
		{claim.settled && !claim.available && (
			<span className="text-bad">{claim.invalid ? '✗ not a valid name' : '✗ taken'}</span>
		)}
		{!claim.name && '\u00a0'}
	</span>
)

/** `fullAt` is the limit the acting account has reached, when it has: the form stays and says so. */
function ClaimForm({ fullAt }: { fullAt: number | null }) {
	const { baseHost, sitesHost } = useConfig()
	const acting = useActingAs()
	const claim = useSubdomainClaim(acting.actor)
	const full = fullAt !== null
	return (
		<form onSubmit={claim.submit} className="contents">
			<ActingAsField acting={acting} className="w-52 shrink-0" hint={'\u00a0'} />
			<TextField
				label={<AddLabel>claim a subdomain</AddLabel>}
				className="field"
				suffix={`.${baseHost}`}
				value={claim.handle}
				onChange={(event) => claim.setHandle(event.target.value)}
				placeholder="mysite"
				autoCapitalize="none"
				autoComplete="off"
				spellCheck={false}
				disabled={full}
				hint={
					full ? (
						`all ${fullAt} free subdomains claimed ✦`
					) : (
						<ClaimHint
							claim={claim}
							note={
								<>
									+ <i>site</i>
									{suffixForLabel(claim.name, sitesHost)}
								</>
							}
						/>
					)
				}
			/>
			<Button
				variant="primary"
				type="submit"
				disabled={full || !claim.available}
				busy={claim.claiming}
				className="mb-5"
			>
				claim
			</Button>
		</form>
	)
}

function AddDomainForm({ onAdded }: { onAdded: (key: string) => void }) {
	const { clients } = useServices()
	const acting = useActingAs()
	const { actor } = acting
	const did = actor?.did
	const add = useAction(
		(domain: string) => ok(clients(signedIn(did)).wisp.post('place.wisp.v2.domain.claim', { input: { domain } })),
		{
			invalidates: () => (actor ? [keys.domains(actor.did)] : []),
			success: ({ domain }) => `added ${domain}, now set up its dns`,
			failure: 'could not add domain',
		},
	)

	const submit = (event: FormEvent<HTMLFormElement>) => {
		event.preventDefault()
		const form = event.currentTarget
		const domain = String(new FormData(form).get('domain') ?? '').trim()
		if (!domain || !actor) return
		add.mutate(domain, {
			onSuccess: (added) => {
				form.reset()
				onAdded(domainKey({ did: actor.did, domain: added.domain }))
			},
		})
	}

	return (
		<form onSubmit={submit} className="contents">
			<ActingAsField acting={acting} className="w-52 shrink-0" />
			<TextField
				label={<AddLabel>add a domain you own</AddLabel>}
				className="field"
				name="domain"
				placeholder="example.com"
				autoCapitalize="none"
				spellCheck={false}
				required
			/>
			<Button variant="primary" type="submit" busy={add.isPending}>
				add
			</Button>
		</form>
	)
}

export const DnsRecord = ({ name, value }: { name: string; value: string }) => (
	<div className="grid grid-cols-[minmax(4rem,auto)_1fr_auto] items-center gap-x-3 border-b border-dashed border-rule py-1.5 last:border-0">
		<span className="text-ink-soft">{name}</span>
		<code className="break-all">{value}</code>
		<CopyButton text={value} />
	</div>
)

interface DnsDialogProps {
	domain: CustomDomain | undefined
	verifying: boolean
	verdict: Verdict | undefined
	onVerify: (domain: CustomDomain) => void
	onClose: () => void
}

function DnsDialog({ domain, verifying, verdict, onVerify, onClose }: DnsDialogProps) {
	const marque = useMarque(domain)
	const records = domain && (
		<>
			<section>
				<h3 className="font-bold">1 · prove it is yours</h3>
				<p className="hint mb-1">add a TXT record</p>
				<DnsRecord name="name" value={domain.txt.name} />
				<DnsRecord name="value" value={domain.txt.value} />
			</section>
			<section>
				<h3 className="font-bold">2 · point it here</h3>
				<p className="hint mb-1">add a CNAME record, which keeps GeoDNS routing visitors to the nearest node</p>
				<DnsRecord name="name" value={domain.domain} />
				<DnsRecord name="value" value={domain.cnameTarget} />
				<p className="hint mt-1">providers that flatten CNAMEs into A records (like cloudflare) are fine</p>
			</section>
			<details>
				<summary className="cursor-pointer text-ink-soft hover:text-ink">or use A and AAAA records instead</summary>
				<Notice tone="warn">
					these skip GeoDNS: every visitor is served from the one region you pick. add both its A and AAAA.
				</Notice>
				{HOSTING_NODES.map((node) => (
					<Fragment key={node.region}>
						<DnsRecord name={`${node.region} · A`} value={node.ipv4} />
						<DnsRecord name={`${node.region} · AAAA`} value={node.ipv6} />
					</Fragment>
				))}
			</details>
		</>
	)

	return (
		<Dialog
			open={domain !== undefined}
			onClose={onClose}
			title={`dns for ${domain?.domain ?? ''}`}
			footer={
				domain && (
					<>
						<span className={domain.verified ? 'text-ok' : 'text-warn'}>
							{domain.verified ? '● verified' : '○ not verified yet'}
						</span>
						<Button variant="ghost" className="ml-auto" onClick={onClose}>
							close
						</Button>
						<Button variant="primary" busy={verifying} onClick={() => onVerify(domain)} data-autofocus>
							check dns
						</Button>
					</>
				)
			}
		>
			{domain && (
				<div className="space-y-5">
					{marque.checking ? (
						<p className="hint">checking where its dns lives…</p>
					) : marque.managed ? (
						<>
							<MarqueSetup key={domainKey(domain)} domain={domain} status={marque.managed} onVerify={onVerify} />
							<details>
								<summary className="cursor-pointer text-ink-soft hover:text-ink">or add the records yourself</summary>
								<div className="mt-3 space-y-5">{records}</div>
							</details>
						</>
					) : (
						records
					)}
					<VerdictNotice result={verdict} />
					<p className="hint">dns changes can take a few minutes to show up</p>
				</div>
			)}
		</Dialog>
	)
}
