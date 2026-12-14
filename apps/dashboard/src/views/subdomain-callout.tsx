import { useState } from 'react'
import type { Account } from '../accounts/types'
import { useAccountStatuses } from '../data/account'
import { useDomains } from '../data/domains'
import { addressSuffix, defaultClaim, suffixForLabel } from '../model/domains'
import { useConfig, useScope } from '../services'
import { Button, TextField } from '../ui'
import { ClaimHint, useSubdomainClaim } from './domains'

/** A dismissal kept in localStorage, so a callout shows until it is closed once. */
function useDismissal(key: string) {
	const [dismissed, setDismissed] = useState(() => {
		try {
			return localStorage.getItem(key) !== null
		} catch {
			// Without storage there is no way to remember the dismissal; better never than every visit.
			return true
		}
	})
	const dismiss = () => {
		setDismissed(true)
		try {
			localStorage.setItem(key, new Date().toISOString())
		} catch {}
	}
	return [dismissed, dismiss] as const
}

/**
 * Above the site list: tells a subdomain holder once where their sites live, and offers an account
 * without a subdomain one until the person says not now. It looks at every signed-in account, not
 * the one in view, so it stays put while the scope changes.
 */
export function SubdomainCallout({ onDomains }: { onDomains: () => void }) {
	const { sitesHost } = useConfig()
	const { accounts } = useScope()
	const ready = accounts.filter((account) => account.status === 'ready')
	const domains = useDomains(ready)
	const [announced, closeAnnouncement] = useDismissal('wisp:subdomain-sites-announced')
	const [nudged, closeNudge] = useDismissal('wisp:subdomain-sites-nudged')
	// An account that has not answered is not known to lack a subdomain.
	if (!domains.isSettled || domains.failed.length > 0) return null

	const claims = ready.map((account) =>
		defaultClaim(domains.rows.find((row) => row.account.did === account.did)?.wisp ?? []),
	)
	const without = ready.find((_, index) => claims[index] === undefined)
	if (without) {
		return nudged ? null : (
			<ClaimNudge key={without.did} account={without} named={ready.length > 1} onClose={closeNudge} />
		)
	}
	const [claim] = claims
	if (announced || !claim) return null
	return (
		<div className="callout callout-quiet" role="status">
			<span>
				your sites now live at{' '}
				<strong>
					<i>site</i>
					{/* Each account's sites follow its own subdomain. */}
					{ready.length > 1 ? suffixForLabel('subdomain', sitesHost) : addressSuffix(claim.domain, sitesHost)}
				</strong>
			</span>
			<span className="ml-auto flex gap-1">
				<Button onClick={onDomains}>change</Button>
				<Button variant="ghost" onClick={closeAnnouncement}>
					got it
				</Button>
			</span>
		</div>
	)
}

interface ClaimNudgeProps {
	account: Account
	/** Say whose subdomain, because more than one account is signed in. */
	named: boolean
	onClose: () => void
}

function ClaimNudge({ account, named, onClose }: ClaimNudgeProps) {
	const { baseHost } = useConfig()
	const claim = useSubdomainClaim(account)
	const free = useAccountStatuses([account]).get(account.did)?.wispSubdomains
	return (
		<form onSubmit={claim.submit} aria-label="claim a subdomain" className="callout callout-quiet callout-form">
			<TextField
				label={`claim a subdomain${named ? ` for @${account.handle}` : ''}`}
				className="min-w-0 flex-[1_1_18rem]"
				suffix={`.${baseHost}`}
				value={claim.handle}
				onChange={(event) => claim.setHandle(event.target.value)}
				placeholder="mysite"
				autoCapitalize="none"
				autoComplete="off"
				spellCheck={false}
				hint={<ClaimHint claim={claim} note={typeof free === 'number' && `1 of your ${free} free`} />}
			/>
			<Button variant="primary" type="submit" disabled={!claim.available} busy={claim.claiming} className="mb-5">
				claim
			</Button>
			<Button variant="ghost" className="mb-5" onClick={onClose}>
				not now
			</Button>
		</form>
	)
}
