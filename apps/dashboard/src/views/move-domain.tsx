import type { Did } from '@atcute/lexicons'
import { useId, useState } from 'react'
import { moveTargets } from '../accounts/move-targets'
import type { Account } from '../accounts/types'
import { ok } from '../api/clients'
import { errorText, isXrpcError } from '../api/errors'
import { useAccountStatuses } from '../data/account'
import { useDomains } from '../data/domains'
import { keys, useAction } from '../data/query'
import { useSites } from '../data/sites'
import { plural } from '../format'
import { type Domain, domainKey } from '../model/domains'
import { useAccountOf, useScope, useServices } from '../services'
import { Button, cx, Dialog, Notice, Toggle } from '../ui'
import { DnsRecord } from './domains'

/** A move being set up: the domains it could be about, and the one it starts on. */
export interface DomainMove {
	candidates: readonly Domain[]
	start: Domain
}

/**
 * Hands a domain to another account signed in here. wisp holds domains itself, so nothing is
 * copied: the sender offers, the recipient accepts, and the dashboard does both. A custom domain
 * also has to name its new owner in DNS, which is what the record shown is for.
 */
export function MoveDomainDialog({ move, onClose }: { move: DomainMove | null; onClose: () => void }) {
	const { clients } = useServices()
	const { accounts } = useScope()
	const accountOf = useAccountOf()
	const statuses = useAccountStatuses(accounts)
	const pickerId = useId()
	const [opened, setOpened] = useState<DomainMove | null>(null)
	const [chosen, setChosen] = useState<string | null>(null)
	const [picked, setPicked] = useState<Did | null>(null)
	const [refusal, setRefusal] = useState<string | null>(null)
	// The dialog stays mounted between moves; each one starts on the domain it was opened on.
	if (move && opened !== move) {
		setOpened(move)
		setChosen(domainKey(move.start))
		setPicked(null)
		setRefusal(null)
	}

	const domain = move ? (move.candidates.find((candidate) => domainKey(candidate) === chosen) ?? move.start) : null
	const from = domain ? accountOf(domain.did) : undefined
	const others = domain ? moveTargets(accounts, domain.did) : []
	const to: Account | undefined = others.find((account) => account.did === picked) ?? others[0]
	const theirs = useDomains(to ? [to] : [])
	const here = useSites(from ? [from] : [])
	// Sites that live under a subdomain lose that address when it goes.
	const readdressed = here.rows.filter(
		(site) => site.kind === 'public' && site.address?.domain === domain?.domain,
	).length

	const handOver = useAction(
		async ({ domain: subjectDomain, to: recipient }: { domain: Domain; to: Account }) => {
			const subject = { $type: 'place.wisp.v2.transfer.defs#domainSubject' as const, domain: subjectDomain.domain }
			await ok(
				clients(subjectDomain.did).wisp.post('place.wisp.v2.transfer.offer', {
					input: { subject, recipient: recipient.did },
				}),
			)
			try {
				await ok(clients(recipient.did).wisp.post('place.wisp.v2.transfer.accept', { input: { subject } }))
			} catch (error) {
				// The offer would otherwise sit there until it expires, with the domain looking half-given.
				await ok(clients(subjectDomain.did).wisp.post('place.wisp.v2.transfer.cancel', { input: { subject } })).catch(
					() => {},
				)
				throw error
			}
		},
		{
			invalidates: ({ domain: moved, to: recipient }) => [
				keys.domains(moved.did),
				keys.domains(recipient.did),
				keys.sites(moved.did),
				keys.sites(recipient.did),
			],
			success: (_, { domain: moved, to: recipient }) => `${moved.domain} is with @${recipient.handle} now`,
			failure: 'could not move the domain',
		},
	)

	const close = () => {
		if (!handOver.isPending) onClose()
	}

	const held = theirs.rows[0]?.wisp.length ?? 0
	const limit = to ? statuses.get(to.did)?.wispSubdomains : undefined
	const full = domain?.kind === 'wisp' && typeof limit === 'number' && held >= limit

	const run = () => {
		if (!domain || !to) return
		setRefusal(null)
		handOver.mutate(
			{ domain, to },
			{
				onSuccess: onClose,
				// wisp's own sentence names the record it looked for, which is the thing to fix.
				onError: (error) => setRefusal(isXrpcError(error, 'OwnershipNotProven') ? errorText(error) : null),
			},
		)
	}

	const owners = [...new Set(move?.candidates.map((candidate) => candidate.did))]
	const optionsOf = (did: Did) =>
		move?.candidates
			.filter((candidate) => candidate.did === did)
			.map((candidate) => (
				<option key={domainKey(candidate)} value={domainKey(candidate)}>
					{candidate.domain}
				</option>
			))

	return (
		<Dialog
			open={move !== null}
			onClose={close}
			title={`move ${domain?.domain ?? ''} to ${others.length === 1 && to ? `@${to.handle}` : 'another account'}`}
			footer={
				<>
					<Button variant="ghost" className="ml-auto" onClick={close}>
						cancel
					</Button>
					<Button variant="primary" disabled={!to || full} busy={handOver.isPending} onClick={run}>
						{domain?.kind === 'custom' ? 'check dns and move' : 'move'}
					</Button>
				</>
			}
		>
			{domain && from && (
				<div className="space-y-4">
					<div className="upload-fields">
						<label htmlFor={pickerId} className="upload-label">
							{domain.kind === 'wisp' ? 'subdomain' : 'domain'}
						</label>
						<select
							id={pickerId}
							className="input"
							value={domainKey(domain)}
							disabled={handOver.isPending}
							onChange={(event) => {
								setChosen(event.target.value)
								setRefusal(null)
							}}
						>
							{owners.length === 1
								? owners.map(optionsOf)
								: owners.map((did) => (
										<optgroup key={did} label={`@${accountOf(did)?.handle ?? did}`}>
											{optionsOf(did)}
										</optgroup>
									))}
						</select>
						<span className="upload-label">from</span>
						<span>@{from.handle}</span>
						<span className={cx('upload-label', others.length > 1 && 'upload-label-top')}>to</span>
						{others.length === 1 && to && <span>@{to.handle}</span>}
						{others.length > 1 && (
							<div className="flex flex-col gap-1 pt-2">
								{others.map((account) => (
									<Toggle
										key={account.did}
										type="radio"
										name="move-domain-to"
										label={`@${account.handle}`}
										checked={account.did === to?.did}
										onChange={() => setPicked(account.did)}
									/>
								))}
							</div>
						)}
					</div>
					{full && to && (
						<Notice tone="warn">
							@{to.handle} has {held}/{limit} subdomains
						</Notice>
					)}
					{domain.kind === 'custom' && to && (
						<section>
							<h3 className="font-bold">add a second TXT record</h3>
							<p className="hint mb-1">keep the one already there</p>
							<DnsRecord name="name" value={domain.txt.name} />
							<DnsRecord name="value" value={to.did} />
						</section>
					)}
					{refusal && <Notice tone="bad">{refusal}</Notice>}
					{(domain.rkey || readdressed > 0) && (
						<p className="hint">
							{domain.rkey && `it stops serving ${domain.rkey}. `}
							{readdressed > 0 &&
								`${plural(readdressed, 'site')} under it ${readdressed === 1 ? 'changes' : 'change'} address.`}
						</p>
					)}
				</div>
			)}
		</Dialog>
	)
}
