import type { Did } from '@atcute/lexicons'
import { useQuery } from '@tanstack/react-query'
import type { PlaceWispV2PrivateSiteListShares } from '@wispplace/lexicons/atcute'
import type { Sessions } from '../accounts/types'
import { type AccountClients, ok } from '../api/clients'
import { useServices } from '../services'
import { keys } from './query'

export type Share = PlaceWispV2PrivateSiteListShares.Share

export function useShares(did: Did, siteId: string) {
	const { clients } = useServices()
	return useQuery({
		queryKey: keys.shares(did, siteId),
		queryFn: async () =>
			(await ok(clients(did).wisp.get('place.wisp.v2.privateSite.listShares', { params: { siteId } }))).shares,
	})
}

export interface NewShare {
	siteId: string
	label: string
	/** A handle the link is only for; blank lets anyone holding it in. */
	account: string
}

/** Makes a share link. Its url carries the credential and is given out this once. */
export async function createShare(
	{ wisp }: AccountClients,
	sessions: Pick<Sessions, 'resolveHandle'>,
	{ siteId, label, account }: NewShare,
): Promise<string> {
	const handle = account.trim().replace(/^@/, '')
	const audienceDid = handle ? await sessions.resolveHandle(handle) : undefined
	if (audienceDid === null) throw new Error(`no account found for @${handle}`)
	const created = await ok(
		wisp.post('place.wisp.v2.privateSite.createShare', {
			input: {
				siteId,
				...(label.trim() ? { label: label.trim() } : {}),
				...(audienceDid ? { audienceDid } : {}),
			},
		}),
	)
	return created.url
}

export const revokeShare = ({ wisp }: AccountClients, siteId: string, shareId: string) =>
	ok(wisp.post('place.wisp.v2.privateSite.revokeShare', { input: { siteId, shareId } }))
