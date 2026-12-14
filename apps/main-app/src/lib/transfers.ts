import type { SQL } from 'bun'
import { FREE_WISP_SUBDOMAIN_LIMIT } from './account-limits'
import type { VerificationResult } from './dns-verify'
import { isForeignKeyViolation } from './sql-errors'

/**
 * Handing a domain or private site to another account. wisp holds these itself
 * rather than in atproto records, so it also brokers the move: the sender offers,
 * the recipient accepts, and the subject changes owner in one transaction.
 *
 * An offer is a row in `transfers`, one per subject. Expired rows are ignored by
 * every read and removed lazily. Ownership is always re-checked on the primary,
 * under row locks, at the moment it matters: an offer whose sender has since
 * released, deleted or moved the subject can never be accepted.
 */

/** How long an offer stays acceptable. */
export const TRANSFER_OFFER_TTL_DAYS = 7

export type TransferSubject = { kind: 'domain'; domain: string } | { kind: 'privateSite'; siteId: string }

export interface TransferOffer {
	subject: TransferSubject
	sender: string
	recipient: string
	createdAt: Date
	expiresAt: Date
}

export type TransferErrorCode =
	| 'not_found'
	| 'invalid_recipient'
	| 'domain_limit_reached'
	| 'site_not_ready'
	| 'ownership_not_proven'

export class TransferError extends Error {
	constructor(
		readonly code: TransferErrorCode,
		message: string,
	) {
		super(message)
		this.name = 'TransferError'
	}
}

/** What changed hands, so the caller can tell hosting once the move has committed. */
export type AcceptedTransfer =
	| { kind: 'wispDomain'; domain: string; sender: string; recipient: string; siteRkey: string | null }
	| { kind: 'customDomain'; domain: string; id: string; sender: string; recipient: string; siteRkey: string | null }
	| { kind: 'privateSite'; siteId: string; sender: string; recipient: string }

export type VerifyCustomDomain = (domain: string, did: string, id: string) => Promise<VerificationResult>

export interface TransferDeps {
	sql: SQL
	verifyCustomDomain: VerifyCustomDomain
}

type Kind = TransferSubject['kind']

interface TransferRow {
	kind: Kind
	subject: string
	sender_did: string
	recipient_did: string
	created_at: Date | string
	expires_at: Date | string
}

const keyOf = (subject: TransferSubject): { kind: Kind; key: string } =>
	subject.kind === 'domain' ? { kind: 'domain', key: subject.domain } : { kind: 'privateSite', key: subject.siteId }

const subjectOf = (kind: Kind, key: string): TransferSubject =>
	kind === 'domain' ? { kind, domain: key } : { kind, siteId: key }

const toDate = (value: Date | string): Date => (value instanceof Date ? value : new Date(value))

const offerOf = (row: TransferRow): TransferOffer => ({
	subject: subjectOf(row.kind, row.subject),
	sender: row.sender_did,
	recipient: row.recipient_did,
	createdAt: toDate(row.created_at),
	expiresAt: toDate(row.expires_at),
})

const notFound = (what = 'no such offer'): never => {
	throw new TransferError('not_found', what)
}

export function createTransfers({ sql, verifyCustomDomain }: TransferDeps) {
	/** Whether `did` holds the subject now; under a transaction, with the row share-locked. */
	const holds = async (tx: SQL, did: string, subject: TransferSubject): Promise<boolean> => {
		if (subject.kind === 'privateSite') {
			const rows = await tx`
				SELECT 1 FROM private_sites
				WHERE site_id = ${subject.siteId} AND owner_did = ${did} AND state = 'ready'
				  AND (expires_at IS NULL OR expires_at > NOW())
				FOR SHARE
			`
			return rows.length > 0
		}
		const wisp = await tx`SELECT 1 FROM domains WHERE domain = ${subject.domain} AND did = ${did} FOR SHARE`
		if (wisp.length > 0) return true
		const custom = await tx`SELECT 1 FROM custom_domains WHERE domain = ${subject.domain} AND did = ${did} FOR SHARE`
		return custom.length > 0
	}

	/** Offer the subject to `recipient`, replacing any earlier offer for it. */
	const offer = async (sender: string, subject: TransferSubject, recipient: string): Promise<TransferOffer> => {
		if (recipient === sender) throw new TransferError('invalid_recipient', 'you cannot offer something to yourself')
		const { kind, key } = keyOf(subject)
		return await sql.begin(async (tx) => {
			if (!(await holds(tx, sender, subject))) notFound(`${kind === 'domain' ? 'domain' : 'private site'} not found`)
			const [row] = await tx<TransferRow[]>`
				INSERT INTO transfers (kind, subject, sender_did, recipient_did, created_at, expires_at)
				VALUES (${kind}, ${key}, ${sender}, ${recipient}, NOW(), NOW() + ${`${TRANSFER_OFFER_TTL_DAYS} days`}::interval)
				ON CONFLICT (kind, subject) DO UPDATE SET
					sender_did = EXCLUDED.sender_did,
					recipient_did = EXCLUDED.recipient_did,
					created_at = EXCLUDED.created_at,
					expires_at = EXCLUDED.expires_at
				RETURNING *
			`
			return offerOf(row!)
		})
	}

	/** Withdraw (sender) or decline (recipient) an offer. */
	const cancel = async (did: string, subject: TransferSubject): Promise<void> => {
		const { kind, key } = keyOf(subject)
		const rows = await sql<Array<{ live: boolean }>>`
			DELETE FROM transfers
			WHERE kind = ${kind} AND subject = ${key} AND (sender_did = ${did} OR recipient_did = ${did})
			RETURNING expires_at > NOW() AS live
		`
		if (!rows[0]?.live) notFound()
	}

	/** Live offers made to and by `did` whose sender still holds the subject. */
	const list = async (did: string): Promise<{ incoming: TransferOffer[]; outgoing: TransferOffer[] }> => {
		await sql`
			DELETE FROM transfers
			WHERE (sender_did = ${did} OR recipient_did = ${did}) AND expires_at <= NOW()
		`
		const rows = await sql<TransferRow[]>`
			SELECT t.* FROM transfers t
			WHERE (t.sender_did = ${did} OR t.recipient_did = ${did})
			  AND t.expires_at > NOW()
			  AND CASE t.kind
				WHEN 'domain' THEN
					EXISTS (SELECT 1 FROM domains d WHERE d.domain = t.subject AND d.did = t.sender_did)
					OR EXISTS (SELECT 1 FROM custom_domains c WHERE c.domain = t.subject AND c.did = t.sender_did)
				ELSE EXISTS (
					SELECT 1 FROM private_sites p
					WHERE p.site_id = t.subject AND p.owner_did = t.sender_did AND p.state = 'ready'
					  AND (p.expires_at IS NULL OR p.expires_at > NOW())
				)
			  END
			ORDER BY t.created_at DESC
		`
		const offers = rows.map(offerOf)
		return {
			incoming: offers.filter((entry) => entry.recipient === did),
			outgoing: offers.filter((entry) => entry.sender === did),
		}
	}

	// Lock order, everywhere a subject and its offer are both touched: the subject's
	// row first, then the offer. Releasing a domain or deleting a private site deletes
	// the subject row and then its offer, and offer() share-locks the subject before
	// writing the offer, so an accept taking them the other way round would deadlock.

	/** The live offer of `subject` to `recipient`, locked for the rest of the transaction. */
	const lockOffer = async (tx: SQL, recipient: string, kind: Kind, key: string): Promise<TransferRow> => {
		const [row] = await tx<TransferRow[]>`
			SELECT * FROM transfers
			WHERE kind = ${kind} AND subject = ${key} AND recipient_did = ${recipient} AND expires_at > NOW()
			FOR UPDATE
		`
		return row ?? notFound()
	}

	const dropOffer = (tx: SQL, kind: Kind, key: string) =>
		tx`DELETE FROM transfers WHERE kind = ${kind} AND subject = ${key}`

	/** A foreign key on (did, rkey) refuses a site the recipient's site cache has not seen. */
	const mapping = async <T>(write: () => Promise<T>): Promise<T> => {
		try {
			return await write()
		} catch (err) {
			if (isForeignKeyViolation(err)) {
				throw new TransferError('site_not_ready', 'the site is still being processed; try again in a moment')
			}
			throw err
		}
	}

	const acceptWispDomain = (recipient: string, domain: string, siteRkey: string | null) =>
		sql.begin(async (tx): Promise<AcceptedTransfer> => {
			// The same per-account lock claimDomain takes, so a claim racing this accept
			// cannot both see a free slot.
			await tx`SELECT pg_advisory_xact_lock(hashtextextended(${`wisp-domain-claim:${recipient}`}, 0))`
			const [held] = await tx<Array<{ did: string }>>`SELECT did FROM domains WHERE domain = ${domain} FOR UPDATE`
			const offered = await lockOffer(tx, recipient, 'domain', domain)
			const sender = offered.sender_did
			if (held?.did !== sender) notFound('the sender no longer holds this domain')

			const supporter = await tx`SELECT 1 FROM supporter WHERE did = ${recipient} LIMIT 1`
			if (supporter.length === 0) {
				const [count] = await tx`SELECT COUNT(*) AS count FROM domains WHERE did = ${recipient}`
				if (Number(count?.count ?? 0) >= FREE_WISP_SUBDOMAIN_LIMIT) {
					throw new TransferError(
						'domain_limit_reached',
						`free tier users can claim up to ${FREE_WISP_SUBDOMAIN_LIMIT} wisp subdomains`,
					)
				}
			}

			// site_addresses follows domains(domain, did) ON UPDATE CASCADE: drop the
			// sender's pins first, or they would arrive as pins of the recipient.
			await tx`DELETE FROM site_addresses WHERE domain = ${domain} AND did = ${sender}`
			// The claim arrives as the recipient's newest and not as their default, so
			// none of the recipient's sites move. The sender's unpinned sites follow
			// its remaining default, else its oldest remaining claim.
			await mapping(
				() => tx`
					UPDATE domains
					SET did = ${recipient}, rkey = ${siteRkey}, sites_default = false, created_at = EXTRACT(EPOCH FROM NOW())
					WHERE domain = ${domain}
				`,
			)
			await dropOffer(tx, 'domain', domain)
			return { kind: 'wispDomain', domain, sender, recipient, siteRkey }
		})

	const acceptCustomDomain = async (recipient: string, domain: string, siteRkey: string | null) => {
		// Peek without locks: the DNS check is a network round trip that must not hold any.
		const [peek] = await sql<Array<{ sender_did: string; id: string }>>`
			SELECT t.sender_did, c.id FROM transfers t
			JOIN custom_domains c ON c.domain = t.subject AND c.did = t.sender_did
			WHERE t.kind = 'domain' AND t.subject = ${domain} AND t.recipient_did = ${recipient} AND t.expires_at > NOW()
		`
		if (!peek) notFound()
		const { id } = peek!
		const proof = await verifyCustomDomain(domain, recipient, id)
		if (!proof.verified) {
			throw new TransferError(
				'ownership_not_proven',
				`add a TXT record at _wisp.${domain} with the value ${recipient}; it can sit beside the current record until the move is done`,
			)
		}

		return await sql.begin(async (tx): Promise<AcceptedTransfer> => {
			const [held] = await tx<Array<{ did: string; id: string }>>`
				SELECT did, id FROM custom_domains WHERE domain = ${domain} FOR UPDATE
			`
			const offered = await lockOffer(tx, recipient, 'domain', domain)
			const sender = offered.sender_did
			// The id is the CNAME target and the hosting cache key: the row keeps it,
			// and it must still be the row the DNS check proved.
			if (held?.did !== sender || held.id !== id) notFound('the sender no longer holds this domain')
			await mapping(
				() => tx`
					UPDATE custom_domains
					SET did = ${recipient},
						rkey = ${siteRkey},
						verified = true,
						last_verified_at = EXTRACT(EPOCH FROM NOW()),
						verify_failures = 0,
						verify_failing_since = NULL,
						verify_lost = false,
						verify_next_at = NULL,
						verify_parked_at = NULL,
						verify_warning = ${proof.warning ?? null}
					WHERE id = ${id}
				`,
			)
			await dropOffer(tx, 'domain', domain)
			return { kind: 'customDomain', domain, id, sender, recipient, siteRkey }
		})
	}

	const acceptPrivateSite = (recipient: string, siteId: string) =>
		sql.begin(async (tx): Promise<AcceptedTransfer> => {
			const [held] = await tx<Array<{ owner_did: string; live: boolean }>>`
				SELECT owner_did, state = 'ready' AND (expires_at IS NULL OR expires_at > NOW()) AS live
				FROM private_sites WHERE site_id = ${siteId}
				FOR UPDATE
			`
			const offered = await lockOffer(tx, recipient, 'privateSite', siteId)
			const sender = offered.sender_did
			if (held?.owner_did !== sender || !held.live) notFound('the sender no longer holds this private site')
			await tx`UPDATE private_sites SET owner_did = ${recipient}, updated_at = NOW() WHERE site_id = ${siteId}`
			// Hosting already refuses owner grants that do not name the current owner;
			// removing the sender's outstanding ones keeps that true without relying on it.
			// Share links are the site's, not the owner's, and keep working.
			await tx`DELETE FROM private_site_handoffs WHERE site_id = ${siteId} AND owner_did = ${sender}`
			await tx`DELETE FROM private_site_sessions WHERE site_id = ${siteId} AND kind = 'owner' AND owner_did = ${sender}`
			await dropOffer(tx, 'privateSite', siteId)
			return { kind: 'privateSite', siteId, sender, recipient }
		})

	/**
	 * Accept the live offer of `subject` to `recipient`. `siteRkey` maps an arriving
	 * domain to one of the recipient's sites; it must already be in their site cache.
	 */
	const accept = async (
		recipient: string,
		subject: TransferSubject,
		siteRkey: string | null = null,
	): Promise<AcceptedTransfer> => {
		if (subject.kind === 'privateSite') return await acceptPrivateSite(recipient, subject.siteId)
		const [wisp] = await sql`SELECT 1 AS found FROM domains WHERE domain = ${subject.domain}`
		return wisp
			? await acceptWispDomain(recipient, subject.domain, siteRkey)
			: await acceptCustomDomain(recipient, subject.domain, siteRkey)
	}

	return { offer, accept, cancel, list }
}

export type Transfers = ReturnType<typeof createTransfers>
