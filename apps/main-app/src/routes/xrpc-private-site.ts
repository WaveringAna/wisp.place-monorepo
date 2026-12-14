import { json, XRPCError, type XRPCRouter } from '@atcute/xrpc-server'
import {
	PlaceWispV2PrivateSiteCreate,
	PlaceWispV2PrivateSiteCreateShare,
	PlaceWispV2PrivateSiteDelete,
	PlaceWispV2PrivateSiteList,
	PlaceWispV2PrivateSiteListShares,
	PlaceWispV2PrivateSiteOpen,
	PlaceWispV2PrivateSiteRevokeShare,
} from '@wispplace/lexicons/atcute'
import { InvalidExpiryError, isExpired } from '@wispplace/private-sites'
import { privateShareUrl, privateSiteUrl, shortShareUrl } from '../lib/private-site-origin'
import { PrivateSiteUploadError, readPrivateSiteUpload } from '../lib/private-site-upload'
import type { listShares } from '../lib/private-sites-db'
import type * as privateSitesService from '../lib/private-sites-service'
import { lexiconDid, lexiconUri } from './xrpc-formats'

/** The private-site service the methods drive; its error class is how it reports a refusal. */
export type PrivateSiteMethodDeps = Pick<
	typeof privateSitesService,
	| 'createSiteShare'
	| 'deleteOwnedPrivateSite'
	| 'ingestPrivateSite'
	| 'listOwnedPrivateSites'
	| 'listSiteShares'
	| 'openOwnedPrivateSite'
	| 'PrivateSiteError'
	| 'requireOwnedSite'
	| 'revokeSiteShare'
> & {
	listShares: typeof listShares
}

export interface PrivateSiteXrpcOptions {
	router: Pick<XRPCRouter, 'addQuery' | 'addProcedure'>
	requireDid: (request: Request) => string
	deps: PrivateSiteMethodDeps
}

const shareStatus = (
	share: { revokedAt: Date | null; expiresAt: Date | null },
	now: Date,
): PlaceWispV2PrivateSiteListShares.Share['status'] => {
	if (share.revokedAt !== null) return 'revoked'
	if (isExpired(share.expiresAt, now)) return 'expired'
	return 'active'
}

const isoOrUndefined = (date: Date | null): string | undefined => (date ? date.toISOString() : undefined)

export const registerPrivateSiteMethods = ({ router, requireDid, deps }: PrivateSiteXrpcOptions): void => {
	const toXrpcError = (err: unknown): never => {
		if (err instanceof deps.PrivateSiteError) {
			if (err.code === 'notFound') {
				throw new XRPCError({ status: 404, error: 'NotFound', message: err.message })
			}
			if (err.code === 'tooLarge') {
				throw new XRPCError({ status: 413, error: 'PayloadTooLarge', message: err.message })
			}
			throw new XRPCError({ status: 400, error: 'InvalidRequest', message: err.message })
		}
		if (err instanceof InvalidExpiryError) {
			throw new XRPCError({ status: 400, error: 'InvalidRequest', message: err.message })
		}
		if (err instanceof PrivateSiteUploadError) {
			throw new XRPCError({
				status: err.status,
				error: err.status === 413 ? 'PayloadTooLarge' : 'InvalidRequest',
				message: err.message,
			})
		}
		throw err
	}

	// A multipart body: the router checks its content type and leaves the stream unread.
	router.addProcedure(PlaceWispV2PrivateSiteCreate, {
		async handler({ request }) {
			const did = requireDid(request)
			try {
				const { name, expiryMinutes, files } = await readPrivateSiteUpload(request)
				const site = await deps.ingestPrivateSite({ ownerDid: did, name, expiryMinutes, files })

				return json({
					siteId: site.siteId,
					name: site.name,
					fileCount: site.fileCount,
					totalBytes: site.totalBytes,
					expiresAt: isoOrUndefined(site.expiresAt),
					createdAt: site.createdAt.toISOString(),
					url: privateSiteUrl(site.siteId),
				})
			} catch (err) {
				return toXrpcError(err)
			}
		},
	})

	router.addQuery(PlaceWispV2PrivateSiteList, {
		async handler({ request }) {
			const did = requireDid(request)
			const now = new Date()
			const sites = await deps.listOwnedPrivateSites(did)

			const summaries = await Promise.all(
				sites.map(async (site) => {
					const shares = await deps.listShares(site.siteId)
					return {
						siteId: site.siteId,
						name: site.name,
						fileCount: site.fileCount,
						totalBytes: site.totalBytes,
						expiresAt: isoOrUndefined(site.expiresAt),
						createdAt: site.createdAt.toISOString(),
						shareCount: shares.filter((s) => shareStatus(s, now) === 'active').length,
						expired: isExpired(site.expiresAt, now),
						url: privateSiteUrl(site.siteId),
					}
				}),
			)

			return json({ sites: summaries })
		},
	})

	router.addProcedure(PlaceWispV2PrivateSiteDelete, {
		async handler({ input, request }) {
			const did = requireDid(request)
			try {
				await deps.deleteOwnedPrivateSite(input.siteId, did)
				return json({ siteId: input.siteId, deleted: true })
			} catch (err) {
				return toXrpcError(err)
			}
		},
	})

	router.addProcedure(PlaceWispV2PrivateSiteCreateShare, {
		async handler({ input, request }) {
			const did = requireDid(request)
			try {
				const { share, token } = await deps.createSiteShare({
					siteId: input.siteId,
					ownerDid: did,
					label: input.label ?? null,
					expiryMinutes: input.expiryMinutes,
					audienceDid: input.audienceDid ?? null,
				})
				return json({
					shareId: share.shareId,
					siteId: share.siteId,
					url: shortShareUrl(token),
					directUrl: lexiconUri(privateShareUrl(share.siteId, token)),
					expiresAt: isoOrUndefined(share.expiresAt),
					createdAt: share.createdAt.toISOString(),
				})
			} catch (err) {
				return toXrpcError(err)
			}
		},
	})

	router.addQuery(PlaceWispV2PrivateSiteListShares, {
		async handler({ params, request }) {
			const did = requireDid(request)
			try {
				await deps.requireOwnedSite(params.siteId, did)
				const now = new Date()
				const shares = await deps.listSiteShares(params.siteId, did)

				return json({
					shares: shares.map((share) => ({
						shareId: share.shareId,
						tokenPrefix: share.tokenPrefix,
						label: share.label ?? undefined,
						expiresAt: isoOrUndefined(share.expiresAt),
						revokedAt: isoOrUndefined(share.revokedAt),
						createdAt: share.createdAt.toISOString(),
						lastUsedAt: isoOrUndefined(share.lastUsedAt),
						status: shareStatus(share, now),
						audienceDid: share.audienceDid ? lexiconDid(share.audienceDid) : undefined,
					})),
				})
			} catch (err) {
				return toXrpcError(err)
			}
		},
	})

	router.addProcedure(PlaceWispV2PrivateSiteOpen, {
		async handler({ input, request }) {
			const did = requireDid(request)
			try {
				return json({ url: lexiconUri(await deps.openOwnedPrivateSite(input.siteId, did)) })
			} catch (err) {
				return toXrpcError(err)
			}
		},
	})

	router.addProcedure(PlaceWispV2PrivateSiteRevokeShare, {
		async handler({ input, request }) {
			const did = requireDid(request)
			try {
				await deps.revokeSiteShare(input.siteId, did, input.shareId)
				return json({ shareId: input.shareId, revoked: true })
			} catch (err) {
				return toXrpcError(err)
			}
		},
	})
}
