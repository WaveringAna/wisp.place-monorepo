import type { DashboardReadRouter, DashboardReads, DashboardSessionStatus } from '../lib/dashboard-reads'
import type { Lsn } from '../lib/read-your-writes'

/** A session row the account check accepts without restoring the session. */
export const liveSessionStatus = (): DashboardSessionStatus => ({
	expiresAt: Math.floor(Date.now() / 1000) + 86_400,
	tokenExpiresAt: new Date(Date.now() + 3_600_000).toISOString(),
})

const unexpected = (name: string) => async (): Promise<never> => {
	throw new Error(`unexpected dashboard read: ${name}`)
}

/**
 * A read router for route tests: every request gets these reads, a live
 * session row unless the test says otherwise, and any other read fails. It
 * records the read-your-writes position each request carried.
 */
export const fakeDashboardReads = (
	reads: Partial<DashboardReads> = {},
): DashboardReadRouter & { minLsns: Array<Lsn | null> } => {
	const minLsns: Array<Lsn | null> = []
	const all: DashboardReads = {
		getSessionStatus: async () => liveSessionStatus(),
		getUserStatus: unexpected('getUserStatus'),
		getSupporterStatus: unexpected('getSupporterStatus'),
		getSitesWithDomainsForDid: unexpected('getSitesWithDomainsForDid'),
		getDomainsForDid: unexpected('getDomainsForDid'),
		getDomainsForSite: unexpected('getDomainsForSite'),
		getAccountAddresses: unexpected('getAccountAddresses'),
		listWebhookSecrets: unexpected('listWebhookSecrets'),
		getWebhookEventHistory: unexpected('getWebhookEventHistory'),
		listPrivateSites: unexpected('listPrivateSites'),
		...reads,
	}
	return {
		minLsns,
		forRequest(minLsn) {
			minLsns.push(minLsn)
			return all
		},
	}
}
