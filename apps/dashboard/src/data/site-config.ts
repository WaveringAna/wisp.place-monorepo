import { useQuery } from '@tanstack/react-query'
import type { Account } from '../accounts/types'
import { type AccountClients, ok } from '../api/clients'
import { isXrpcError } from '../api/errors'
import { DEFAULT_SETTINGS, type SiteSettings } from '../model/site-config'
import { useServices } from '../services'
import { keys } from './query'

const SETTINGS = 'place.wisp.settings'

/** A site's settings record, kept in its owner's repo under the site's own key. */
async function fetchSiteSettings({ did, pds }: AccountClients, rkey: string): Promise<SiteSettings> {
	try {
		const record = await ok(
			pds.get('com.atproto.repo.getRecord', { params: { repo: did, collection: SETTINGS, rkey } }),
		)
		return record.value as SiteSettings
	} catch (error) {
		if (isXrpcError(error, 'RecordNotFound')) return DEFAULT_SETTINGS
		throw error
	}
}

export function useSiteSettings(account: Account, rkey: string) {
	const { clients } = useServices()
	return useQuery({
		queryKey: keys.siteSettings(account.did, rkey),
		queryFn: () => fetchSiteSettings(clients(account.did), rkey),
	})
}

export interface SiteConfigChange {
	rkey: string
	/** Domains to point at the site, and domains to release from it. */
	map: string[]
	unmap: string[]
	settings: SiteSettings
	/** The claim to pin the site to, null to follow the default, undefined when the address did not change. */
	address: string | null | undefined
}

/**
 * Saves what the configure dialog changed. Domains first, then the address, then the settings
 * record, so a failure part-way leaves the settings as they were.
 */
export async function saveSiteConfig({ did, pds, wisp }: AccountClients, change: SiteConfigChange): Promise<void> {
	const { rkey, map, unmap, settings, address } = change
	await Promise.all([
		...unmap.map((domain) => ok(wisp.post('place.wisp.v2.domain.removeSite', { input: { domain } }))),
		...map.map((domain) => ok(wisp.post('place.wisp.v2.domain.addSite', { input: { domain, siteRkey: rkey } }))),
	])
	if (address !== undefined) {
		await ok(
			wisp.post('place.wisp.v2.site.setAddress', {
				input: { siteRkey: rkey, ...(address === null ? {} : { domain: address }) },
			}),
		)
	}
	await ok(
		pds.post('com.atproto.repo.putRecord', {
			input: { repo: did, collection: SETTINGS, rkey, record: { $type: SETTINGS, ...settings } },
		}),
	)
}
