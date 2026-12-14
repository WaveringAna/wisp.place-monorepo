import { json, XRPCError, type XRPCRouter } from '@atcute/xrpc-server'
import {
	PlaceWispV2TransferAccept,
	PlaceWispV2TransferCancel,
	PlaceWispV2TransferList,
	PlaceWispV2TransferOffer,
} from '@wispplace/lexicons/atcute'
import { normalizeDomain } from '../lib/domain-utils'
import {
	type AcceptedTransfer,
	TransferError,
	type TransferOffer,
	type TransferSubject,
	type Transfers,
} from '../lib/transfers'
import { type LexiconDid, lexiconDid } from './xrpc-formats'

const DOMAIN_SUBJECT = 'place.wisp.v2.transfer.defs#domainSubject'
const PRIVATE_SITE_SUBJECT = 'place.wisp.v2.transfer.defs#privateSiteSubject'

type SubjectInput =
	| { $type: typeof DOMAIN_SUBJECT; domain: string }
	| { $type: typeof PRIVATE_SITE_SUBJECT; siteId: string }

export interface TransferXrpcOptions {
	router: Pick<XRPCRouter, 'addQuery' | 'addProcedure'>
	requireDid: (request: Request) => LexiconDid
	transfers: Transfers
	/** Wait for the recipient's site cache to hold a site an arriving domain maps to. */
	waitForSiteCache: (did: string, rkey: string) => Promise<boolean>
	/** Tell hosting what moved, once the move has committed. */
	publishAccepted: (accepted: AcceptedTransfer) => Promise<void>
}

const invalidRequest = (message: string): never => {
	throw new XRPCError({ status: 400, error: 'InvalidRequest', message })
}

const TRANSFER_ERRORS = {
	not_found: { status: 404, error: 'NotFound' },
	invalid_recipient: { status: 400, error: 'InvalidRequest' },
	domain_limit_reached: { status: 400, error: 'DomainLimitReached' },
	site_not_ready: { status: 503, error: 'SiteNotReady' },
	ownership_not_proven: { status: 400, error: 'OwnershipNotProven' },
} as const

const toXrpcError = (err: unknown): never => {
	if (err instanceof TransferError) throw new XRPCError({ ...TRANSFER_ERRORS[err.code], message: err.message })
	throw err
}

const subjectFromInput = (input: SubjectInput): TransferSubject => {
	if (input.$type === PRIVATE_SITE_SUBJECT) return { kind: 'privateSite', siteId: input.siteId }
	const domain = normalizeDomain(input.domain)
	if (domain.length === 0) invalidRequest('domain is required')
	return { kind: 'domain', domain }
}

const subjectView = (subject: TransferSubject): SubjectInput =>
	subject.kind === 'domain'
		? { $type: DOMAIN_SUBJECT, domain: subject.domain }
		: { $type: PRIVATE_SITE_SUBJECT, siteId: subject.siteId }

const offerView = (offer: TransferOffer) => ({
	subject: subjectView(offer.subject),
	sender: lexiconDid(offer.sender),
	recipient: lexiconDid(offer.recipient),
	createdAt: offer.createdAt.toISOString(),
	expiresAt: offer.expiresAt.toISOString(),
})

/** Domains and private sites changing hands; see lib/transfers.ts for the semantics. */
export const registerTransferMethods = ({
	router,
	requireDid,
	transfers,
	waitForSiteCache,
	publishAccepted,
}: TransferXrpcOptions): void => {
	router.addProcedure(PlaceWispV2TransferOffer, {
		async handler({ input, request }) {
			const did = requireDid(request)
			const subject = subjectFromInput(input.subject)
			const offer = await transfers.offer(did, subject, input.recipient).catch(toXrpcError)
			return json(offerView(offer))
		},
	})

	router.addProcedure(PlaceWispV2TransferAccept, {
		async handler({ input, request }) {
			const did = requireDid(request)
			const subject = subjectFromInput(input.subject)
			const siteRkey = input.siteRkey ?? null
			if (siteRkey !== null) {
				if (subject.kind !== 'domain') invalidRequest('siteRkey applies to domains only')
				// A site deployed moments ago reaches the site cache through the firehose,
				// and the domain's mapping references that cache.
				if (!(await waitForSiteCache(did, siteRkey))) {
					throw new XRPCError({
						status: 503,
						error: 'SiteNotReady',
						message: 'the site is still being processed; try again in a moment',
					})
				}
			}
			const accepted = await transfers.accept(did, subject, siteRkey).catch(toXrpcError)
			await publishAccepted(accepted)
			return json({
				subject: subjectView(subject),
				sender: lexiconDid(accepted.sender),
				siteRkey: accepted.kind === 'privateSite' ? undefined : (accepted.siteRkey ?? undefined),
			})
		},
	})

	router.addProcedure(PlaceWispV2TransferCancel, {
		async handler({ input, request }) {
			const did = requireDid(request)
			const subject = subjectFromInput(input.subject)
			await transfers.cancel(did, subject).catch(toXrpcError)
			return json({ subject: subjectView(subject), cancelled: true })
		},
	})

	router.addQuery(PlaceWispV2TransferList, {
		async handler({ request }) {
			const { incoming, outgoing } = await transfers.list(requireDid(request))
			return json({ incoming: incoming.map(offerView), outgoing: outgoing.map(offerView) })
		},
	})
}
