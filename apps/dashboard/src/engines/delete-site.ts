import { removeSite } from '@wispplace/site-records'
import { type AccountClients, ok } from '../api/clients'
import { isXrpcError } from '../api/errors'
import { siteRepoFor } from '../api/site-repo'
import type { Site } from '../model/sites'

/**
 * Deletes a site for good. A private site lives with wisp, which deletes it. A public site is
 * records in the account's own repository: wisp first lets go of the domains and the address it
 * kept for it, then the records are deleted from the PDS, which is what stops it being served.
 */
export async function deleteSite(clients: AccountClients, site: Site): Promise<void> {
	if (site.kind === 'private') {
		await ok(clients.wisp.post('place.wisp.v2.privateSite.delete', { input: { siteId: site.siteId } }))
		return
	}
	await ok(clients.wisp.post('place.wisp.v2.site.delete', { input: { siteRkey: site.rkey } })).catch((error) => {
		// wisp has not listed it yet (just deployed) or has already dropped it: nothing of its to let go of.
		if (!isXrpcError(error, 'NotFound')) throw error
	})
	await removeSite({ repo: siteRepoFor(clients), siteName: site.rkey })
}
