import type { Did } from '@atcute/lexicons'
import { useQueryClient } from '@tanstack/react-query'
import { isValidSiteName } from '@wispplace/site-records'
import { useEffect, useRef, useState } from 'react'
import { moveTargets } from '../accounts/move-targets'
import { setScope } from '../accounts/scope'
import type { Account } from '../accounts/types'
import { useAccountStatuses } from '../data/account'
import { useDomains } from '../data/domains'
import { keys, markChanged } from '../data/query'
import { expectSiteChange, useSites } from '../data/sites'
import { type MoveLine, type MovePlan, MoveStopped, moveLines, moveSite } from '../engines/move-site'
import { defaultClaim, siteAddressUnder } from '../model/domains'
import { defaultSiteAddress, type Site } from '../model/sites'
import { useAccountOf, useConfig, useScope, useServices } from '../services'
import { notify } from '../store'
import { Button, cx, Dialog, Input, Notice, Toggle } from '../ui'
import { DnsRecord } from './domains'

type Phase = 'form' | 'running' | 'done' | 'stopped'

interface Draft {
	/** The site this draft is for; a different site starts a fresh one. */
	key: string
	to: Did | null
	name: string
	replace: boolean
	/** Mapped domains that go with the site. */
	domains: ReadonlySet<string>
	phase: Phase
	log: MoveLine[]
	stopped: MoveStopped | null
	/** Domains that were meant to go with the site and did not. */
	leftBehind: readonly string[]
}

const draftFor = (site: Site): Draft => ({
	key: site.key,
	to: null,
	name: site.kind === 'public' ? site.rkey : site.name,
	replace: false,
	// A wisp subdomain can follow its site at once; a custom one has to prove itself to the new owner first.
	domains: new Set(
		site.kind === 'public'
			? site.domains.filter((domain) => domain.kind === 'wisp').map((domain) => domain.domain)
			: [],
	),
	phase: 'form',
	log: [],
	stopped: null,
	leftBehind: [],
})

const GLYPH: Record<MoveLine['state'], readonly [tone: string, glyph: string]> = {
	todo: ['dim', '·'],
	doing: ['prompt', '◐'],
	done: ['good', '✓'],
	failed: ['fail', '✗'],
	skipped: ['dim', '–'],
}

/** The move as a terminal would show it: the command, then each step as it happens. */
function MoveLog({
	command,
	lines,
	children,
}: {
	command: string
	lines: readonly MoveLine[]
	children?: React.ReactNode
}) {
	return (
		<div role="log" aria-live="polite" className="terminal p-4 text-[0.8rem] leading-relaxed">
			<div>
				<span className="prompt">$</span> {command}
			</div>
			{lines.map((line) => {
				const [tone, glyph] = GLYPH[line.state]
				return (
					<div key={line.id} className={cx('pl-4', line.state === 'todo' && 'dim')}>
						<span className={cx(tone, line.state === 'doing' && 'spin')}>{glyph}</span> {line.text}
						{line.note && <span className="dim"> · {line.note}</span>}
					</div>
				)
			})}
			{children}
		</div>
	)
}

/** `t` on a site: which account it goes to, what goes with it, and then the move itself. */
export function MoveSiteDialog({ site, onClose }: { site: Site | null; onClose: () => void }) {
	const { clients } = useServices()
	const { baseHost, sitesHost } = useConfig()
	const { accounts } = useScope()
	const accountOf = useAccountOf()
	const client = useQueryClient()
	const statuses = useAccountStatuses(accounts)
	const abort = useRef<AbortController | null>(null)

	const [draft, setDraft] = useState<Draft | null>(null)
	const footer = useRef<HTMLSpanElement>(null)
	const phase = draft?.phase
	// The button that was focused (move, then stop) is gone once the move ends; the one that closes takes over.
	useEffect(() => {
		if (phase === 'done' || phase === 'stopped') footer.current?.querySelector<HTMLElement>('[data-autofocus]')?.focus()
	}, [phase])
	// The dialog stays mounted between moves; every opening starts a clean draft, also on the site it was last closed on.
	if (site && draft?.key !== site.key) setDraft(draftFor(site))
	const edit = (change: Partial<Draft>) => setDraft((current) => current && { ...current, ...change })
	const dismiss = () => {
		setDraft(null)
		onClose()
	}

	const from = site ? accountOf(site.did) : undefined
	const others = site ? moveTargets(accounts, site.did) : []
	const to: Account | undefined = others.find((account) => account.did === draft?.to) ?? others[0]
	const there = useSites(to ? [to] : [])
	const thereDomains = useDomains(to ? [to] : [])
	const hereDomains = useDomains(from ? [from] : [])

	if (!site || !draft || draft.key !== site.key || !from) {
		return (
			<Dialog open={false} onClose={onClose} title="">
				{null}
			</Dialog>
		)
	}

	const isPublic = site.kind === 'public'
	const name = draft.name.trim()
	const taken = isPublic && there.rows.some((other) => other.kind === 'public' && other.rkey === name)
	const nameProblem = !isPublic
		? null
		: !isValidSiteName(name)
			? 'not a valid site name'
			: taken && !draft.replace
				? `@${to?.handle} already has a site called ${name}`
				: null

	const held = thereDomains.rows[0]?.wisp.length ?? 0
	const limit = to ? statuses.get(to.did)?.wispSubdomains : undefined
	const room = typeof limit === 'number' ? Math.max(limit - held, 0) : Number.POSITIVE_INFINITY
	const mapped = isPublic ? site.domains : []
	const wispChosen = mapped.filter((domain) => domain.kind === 'wisp' && draft.domains.has(domain.domain)).length
	/** More subdomains are ticked than the other account has room for. They start ticked, so this can be so at once. */
	const overFull = wispChosen > room
	const claim = defaultClaim(thereDomains.rows[0]?.wisp ?? [])
	const addressThere =
		to &&
		((claim ? siteAddressUnder(name, claim.domain, { baseHost, sitesHost }) : null) ??
			defaultSiteAddress(sitesHost, to.handle, name))
	/** Where a custom domain's ownership record goes, as wisp names it. */
	const txtNameOf = (domain: string) =>
		hereDomains.rows[0]?.custom.find((custom) => custom.domain === domain)?.txt.name ?? `_wisp.${domain}`

	const plan: MovePlan | null = to
		? {
				site,
				from: clients(from.did),
				to: clients(to.did),
				fromHandle: from.handle,
				toHandle: to.handle,
				targetName: name,
				replace: draft.replace,
				domains: mapped.filter((domain) => draft.domains.has(domain.domain)).map((domain) => domain.domain),
			}
		: null
	const command = isPublic
		? `mv @${from.handle}/${site.rkey} @${to?.handle ?? '…'}/${name}`
		: `mv @${from.handle}/${site.name} @${to?.handle ?? '…'}`

	const run = async () => {
		if (!plan || !to) return
		const controller = new AbortController()
		abort.current = controller
		let lines = moveLines(plan)
		setDraft((current) => current && { ...current, phase: 'running', log: lines, stopped: null })
		const report = (id: string, change: Partial<MoveLine>) => {
			lines = lines.map((line) => (line.id === id ? { ...line, ...change } : line))
			edit({ log: lines })
		}
		// Not awaited: the lists catch up with wisp behind the dialog.
		const refetch = (list: 'sites' | 'domains') => {
			for (const did of [from.did, to.did]) {
				markChanged(keys[list](did))
				void client.invalidateQueries({ queryKey: keys[list](did) })
			}
		}
		try {
			const result = await moveSite(plan, report, controller.signal)
			edit({ phase: 'done', leftBehind: result.leftBehind.map((left) => left.domain) })
			refetch('domains')
			if (result.written) {
				// Both lists change at once, before wisp has heard of either change.
				void expectSiteChange(client, { kind: 'deleted', did: from.did, key: site.key, name: site.name })
				void expectSiteChange(client, { kind: 'written', did: to.did, ...result.written, at: Date.now(), as: 'moving' })
			} else {
				refetch('sites')
			}
			notify.ok(`moved ${site.name} to @${to.handle}`)
		} catch (error) {
			edit({ phase: 'stopped', stopped: error instanceof MoveStopped ? error : new MoveStopped('', false, error) })
			// A move stopped part-way may have written the copy or handed a domain over already.
			refetch('sites')
			refetch('domains')
		}
	}

	const toggleDomain = (domain: string, on: boolean) => {
		const next = new Set(draft.domains)
		if (on) next.add(domain)
		else next.delete(domain)
		edit({ domains: next })
	}

	const busy = draft.phase === 'running'
	const close = () => {
		if (!busy) dismiss()
	}

	return (
		<Dialog
			open
			onClose={close}
			title={`move ${site.name} to ${others.length === 1 && to ? `@${to.handle}` : 'another account'}`}
			footer={
				<span ref={footer} className="contents">
					{draft.phase === 'form' && (
						<>
							<Button variant="ghost" className="ml-auto" onClick={close}>
								cancel
							</Button>
							<Button variant="primary" disabled={!plan || nameProblem !== null || overFull} onClick={run}>
								move
							</Button>
						</>
					)}
					{busy && (
						<Button variant="ghost" className="ml-auto" onClick={() => abort.current?.abort()}>
							stop
						</Button>
					)}
					{draft.phase === 'stopped' && (
						<>
							<Button variant="ghost" className="ml-auto" onClick={close}>
								close
							</Button>
							<Button variant="primary" onClick={() => edit({ phase: 'form', log: [], stopped: null })} data-autofocus>
								back
							</Button>
						</>
					)}
					{draft.phase === 'done' && to && (
						<>
							<Button
								variant="ghost"
								className="ml-auto"
								onClick={() => {
									setScope(to.did)
									dismiss()
								}}
							>
								show @{to.handle}
							</Button>
							<Button variant="primary" onClick={dismiss} data-autofocus>
								done
							</Button>
						</>
					)}
				</span>
			}
		>
			{draft.phase === 'form' ? (
				<div className="space-y-4">
					<div className="upload-fields">
						<span className="upload-label">from</span>
						<span>@{from.handle}</span>

						<span className={cx('upload-label', others.length > 1 && 'upload-label-top')}>to</span>
						{others.length === 0 && <span className="text-ink-soft">no other account is signed in</span>}
						{others.length === 1 && to && <span>@{to.handle}</span>}
						{others.length > 1 && (
							<div className="flex flex-col gap-1 pt-2">
								{others.map((account) => (
									<Toggle
										key={account.did}
										type="radio"
										name="move-to"
										label={`@${account.handle}`}
										checked={account.did === to?.did}
										onChange={() => edit({ to: account.did, replace: false })}
									/>
								))}
							</div>
						)}

						{isPublic && (
							<>
								<label htmlFor="move-name" className="upload-label upload-label-top">
									name
								</label>
								<div className="min-w-0">
									<Input
										id="move-name"
										value={draft.name}
										onChange={(event) => edit({ name: event.target.value, replace: false })}
										autoCapitalize="none"
										autoComplete="off"
										spellCheck={false}
										aria-invalid={nameProblem !== null}
									/>
									<span className="hint mt-1 block" aria-live="polite">
										{nameProblem ? (
											<span className="text-bad">✗ {nameProblem}</span>
										) : (
											<span className="truncate">{addressThere}</span>
										)}
									</span>
									{taken && (
										<Toggle
											className="mt-1"
											label={`replace @${to?.handle}'s ${name}`}
											checked={draft.replace}
											onChange={(event) => edit({ replace: event.target.checked })}
										/>
									)}
								</div>
							</>
						)}

						{mapped.length > 0 && to && (
							<>
								<span className="upload-label upload-label-top">domains</span>
								<div className="flex flex-col gap-2 pt-2">
									{mapped.map((domain) => {
										const chosen = draft.domains.has(domain.domain)
										// One too many to tick, or one of too many ticked: either way the count says why.
										const full = domain.kind === 'wisp' && (chosen ? overFull : wispChosen >= room)
										return (
											<div key={domain.domain}>
												<Toggle
													label={domain.domain}
													checked={chosen}
													disabled={full && !chosen}
													onChange={(event) => toggleDomain(domain.domain, event.target.checked)}
													hint={full ? `@${to.handle} has ${held}/${limit} subdomains` : undefined}
												/>
												{chosen && domain.kind === 'custom' && (
													<div className="mt-1 pl-[4ch]">
														<p className="hint">add a second TXT record and keep the first</p>
														<DnsRecord name="name" value={txtNameOf(domain.domain)} />
														<DnsRecord name="value" value={to.did} />
													</div>
												)}
											</div>
										)
									})}
								</div>
							</>
						)}
					</div>
					{!isPublic && <p className="hint">its share links keep working.</p>}
				</div>
			) : (
				<>
					<MoveLog command={command} lines={draft.log}>
						{draft.phase === 'done' && (
							<div className="good">
								✓ done · {site.name} is with @{to?.handle} now
							</div>
						)}
					</MoveLog>
					{draft.phase === 'done' && draft.leftBehind.length > 0 && (
						<Notice tone="warn">
							{draft.leftBehind.join(', ')} stayed with @{from.handle}.
						</Notice>
					)}
					{draft.stopped && (
						<Notice tone="warn">
							{draft.stopped.copied
								? `${site.name} is in both accounts now. delete the one you do not want.`
								: `${site.name} is still with @${from.handle}.`}
						</Notice>
					)}
				</>
			)}
		</Dialog>
	)
}
