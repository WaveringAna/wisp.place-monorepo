import { useQuery, useQueryClient } from '@tanstack/react-query'
import type { MarqueEntry, MarqueStatus } from '@wispplace/atproto-utils/marque-dns'
import { useEffect, useRef, useState } from 'react'
import { errorText } from '../api/errors'
import { confirmAction } from '../confirm'
import { keys, useAction } from '../data/query'
import { marquePorts, marqueStatusFor, setUpMarque } from '../engines/marque'
import { plural } from '../format'
import { type CustomDomain, domainKey } from '../model/domains'
import { useServices } from '../services'
import { Button, Notice } from '../ui'

/** After the records are written: when to ask wisp whether it can see them yet. */
const MARQUE_CHECKS_MS = [2000, 6000, 15_000] as const

export type ManagedByMarque = MarqueStatus & { managed: true; canWrite: boolean }

/**
 * Whether marque.at serves this domain's dns, and whether its account lets wisp add records there.
 * Asked only for a domain still waiting on its records.
 */
export function useMarque(domain: CustomDomain | undefined) {
	const { clients, sessions, nameservers } = useServices()
	const asking = domain !== undefined && !domain.verified && nameservers !== undefined
	const status = useQuery({
		queryKey: keys.marque(domain?.did ?? '', domain?.domain ?? ''),
		queryFn: async () => {
			if (!domain || !nameservers) return { managed: false as const }
			const [marque, addOns] = await Promise.all([
				marqueStatusFor(marquePorts(clients(domain.did), nameservers), domain),
				sessions.addOns(domain.did),
			])
			return marque.managed ? { ...marque, canWrite: addOns.includes('marque') } : marque
		},
		enabled: asking,
		staleTime: 0,
	})
	return {
		managed: asking && status.data?.managed ? status.data : null,
		// Showing the copy-it-yourself steps first and swapping them out a moment later reads as a glitch.
		checking: asking && status.isPending,
	}
}

const ZoneEntry = ({ entry }: { entry: MarqueEntry }) => (
	<div className="grid grid-cols-[minmax(4rem,auto)_auto_1fr] gap-x-3 border-b border-dashed border-rule py-1.5 last:border-0">
		<span className="text-ink-soft">{entry.name}</span>
		<span className="text-ink-soft">{entry.recordType}</span>
		<code className="break-all">{entry.value}</code>
	</div>
)

interface MarqueSetupProps {
	domain: CustomDomain
	status: ManagedByMarque
	onVerify: (domain: CustomDomain) => void
}

/**
 * A domain marque.at serves gets its records written straight into its zone: as soon as the dialog
 * opens once wisp is allowed to, and only after asking when something already sits at those names.
 */
export function MarqueSetup({ domain, status, onVerify }: MarqueSetupProps) {
	const client = useQueryClient()
	const { clients, sessions, nameservers } = useServices()
	const statusKey = keys.marque(domain.did, domain.domain)
	const setUp = useAction(
		async (replace: boolean) => {
			if (!nameservers) throw new Error('this dashboard cannot look up nameservers')
			const result = await setUpMarque(marquePorts(clients(domain.did), nameservers), domain, replace)
			if (result.state === 'unmanaged') throw new Error('this domain is not on marque.at')
			if (result.state === 'conflict') throw new Error('records are in the way')
		},
		{
			invalidates: () => [statusKey],
			success: `added ${domain.domain} to your marque dns ✦`,
			failure: 'could not set up marque dns',
		},
	)
	// Checks stop once the domain verifies, since the dialog then drops this panel. The latest domain
	// and callback are read through a ref: every check refetches the domain list, and restarting the
	// timers on that would check forever.
	const latest = useRef({ domain, onVerify })
	latest.current = { domain, onVerify }
	const [written, setWritten] = useState(false)
	useEffect(() => {
		if (!written) return
		const check = () => latest.current.onVerify(latest.current.domain)
		const timers = MARQUE_CHECKS_MS.map((delay) => setTimeout(check, delay))
		return () => timers.forEach(clearTimeout)
	}, [written])

	const apply = (replace: boolean) =>
		setUp.mutate(replace, {
			onSuccess: () => setWritten(true),
			// A conflict that appeared since the dialog opened is shown from a fresh status.
			onError: () => client.invalidateQueries({ queryKey: statusKey }),
		})

	const ready = status.canWrite && status.state === 'ready'
	const applied = useRef(false)
	useEffect(() => {
		if (!ready || applied.current) return
		applied.current = true
		apply(false)
	})

	const askReplace = async () => {
		const confirmed = await confirmAction({
			title: `replace ${plural(status.conflicts.length, 'record')}?`,
			body: `They stop answering for ${domain.domain}. Everything else in ${status.apex}'s dns stays as it is.`,
			action: 'replace',
		})
		if (confirmed) apply(true)
	}

	// Comes back to this dialog once the account has said yes.
	const allow = () =>
		sessions
			.signIn(domain.did, { returnTo: `/editor?dns=${encodeURIComponent(domainKey(domain))}#domains`, addOn: 'marque' })
			.then(() => client.invalidateQueries({ queryKey: statusKey }))

	return (
		<section>
			<h3 className="font-bold">{status.apex} is on marque.at</h3>
			{!status.canWrite && (
				<>
					<p className="hint mb-2">wisp can add both records to its dns for you, no copying needed.</p>
					<Button variant="primary" onClick={allow}>
						let wisp edit its dns
					</Button>
				</>
			)}
			{ready &&
				(setUp.isError ? (
					<>
						<Notice tone="bad">{errorText(setUp.error)}</Notice>
						<Button variant="primary" onClick={() => apply(false)}>
							try again
						</Button>
					</>
				) : (
					<p className="hint">adding the records…</p>
				))}
			{status.canWrite && status.state === 'done' && <p className="hint text-ok">✓ both records are in its dns</p>}
			{status.canWrite && status.state === 'conflict' && (
				<>
					<p className="hint mb-1">these records are already at those names, so wisp left the dns alone:</p>
					{status.conflicts.map((entry) => (
						<ZoneEntry key={`${entry.name} ${entry.recordType} ${entry.value}`} entry={entry} />
					))}
					<Button variant="danger" className="mt-2" busy={setUp.isPending} onClick={askReplace}>
						replace them
					</Button>
				</>
			)}
		</section>
	)
}
