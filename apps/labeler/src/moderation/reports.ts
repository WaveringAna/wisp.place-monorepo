import type { ReportKind } from '@wispplace/database'
import { createLogger } from '@wispplace/observability'
import type postgres from 'postgres'
import { findNamedSite } from './links'
import type { ModerationStore } from './store'
import type { CopiesResponse, Outcome, Report, ReportState, SiteSummary } from './types'

type ReportRow = {
	number: string
	kind: ReportKind
	links: string
	note: string
	contact: string
	picture: string
	standing: Report['standing']
	evidence: string
	signature: string
	created_at: Date
	deadline_at: Date | null
	subjects: string[] | null
	mail_state: Report['mail']['state']
	mail_attempts: number
	mail_at: Date | null
	cybertip_id: string
	outcome: Outcome | null
	outcome_note: string
	closed_by: string | null
	closed_at: Date | null
	held: string[]
}

const logger = createLogger('moderation-reports')

/** What a mail may tell, and no more. */
export type MailableReport = {
	number: string
	kind: ReportKind
	links: string[]
	deadlineAt: string | null
	attempts: number
}

const PAGE_MAX = 50
/** How long after a report is closed its reporter's name and contact are kept. Said on privacy.html too. */
const REPORTER_KEPT = '1 year'
const MAX_COPIES = 1000
/** Parts of a page that are the same on many sites that have nothing to do with each other. */
const PAGE_PARTS = /\.(?:html?|css|m?js|json|map|txt|md|xml|svg|ico|woff2?|ttf|otf|eot|wasm|webmanifest)$/i
/** A mail that was being handed over this long ago never got its answer noted. */
const STALE_SENDING = '10 minutes'

const linesOf = (text: string) =>
	text
		.split('\n')
		.map((line) => line.trim())
		.filter(Boolean)

const siteUriOf = (row: { did: string; rkey: string }) => `at://${row.did}/place.wisp.fs/${row.rkey}`

/**
 * The reports people sent through main-app. Everything here is private: only the moderator routes
 * read it, and only {@link MailableReport} leaves for the inbox.
 */
export function createReportStore(sql: postgres.Sql, moderation: ModerationStore) {
	// A child first, whatever the clocks say, then what the law gives a deadline, then by age.
	const urgency = sql`(r.kind <> 'child'), r.deadline_at ASC NULLS LAST, r.created_at, r.number`
	const columns = sql`
		r.number, r.kind, r.links, r.note, r.contact, r.picture, r.standing, r.evidence, r.signature, r.created_at,
		r.deadline_at, r.subjects, r.mail_state, r.mail_attempts, r.mail_at, r.cybertip_id, r.outcome, r.outcome_note,
		r.closed_by, r.closed_at,
		ARRAY(SELECT h.subject FROM moderation_holds h
			WHERE h.released_at IS NULL AND h.subject = ANY(r.subjects)) AS held`

	async function sitesByUri(uris: string[]): Promise<Map<string, SiteSummary>> {
		return new Map((await moderation.confide(await moderation.sites(uris))).map((site) => [site.uri, site]))
	}

	async function toReports(rows: readonly ReportRow[]): Promise<Report[]> {
		const sites = await sitesByUri([...new Set(rows.flatMap((row) => row.subjects ?? []))])
		return rows.map((row) => ({
			number: row.number,
			kind: row.kind,
			links: linesOf(row.links),
			note: row.note,
			contact: row.contact,
			picture: row.picture,
			standing: row.standing,
			evidence: row.evidence,
			signature: row.signature,
			createdAt: row.created_at.toISOString(),
			deadlineAt: row.deadline_at?.toISOString() ?? null,
			subjects: row.subjects ?? [],
			sites: (row.subjects ?? []).flatMap((subject) => sites.get(subject) ?? []),
			held: row.held,
			mail: { state: row.mail_state, attempts: row.mail_attempts, at: row.mail_at?.toISOString() ?? null },
			cybertipId: row.cybertip_id,
			closed:
				row.closed_at && row.outcome
					? { outcome: row.outcome, note: row.outcome_note, by: row.closed_by ?? '', at: row.closed_at.toISOString() }
					: null,
		}))
	}

	async function get(number: string): Promise<Report | null> {
		const rows = await sql<ReportRow[]>`SELECT ${columns} FROM moderation_reports r WHERE r.number = ${number}`
		return (await toReports(rows))[0] ?? null
	}

	async function nameSubjectsOf(row: { number: string; links: string }): Promise<void> {
		const subjects = new Set<string>()
		for (const link of linesOf(row.links)) {
			const named = await findNamedSite(sql, link)
			if (named) subjects.add(named.rkey ? siteUriOf({ did: named.did, rkey: named.rkey }) : named.did)
		}
		await sql`UPDATE moderation_reports SET subjects = ${[...subjects]} WHERE number = ${row.number}`
	}

	/** Whether the table of purged files, which is main-app's, is there yet. */
	async function hasPurges(): Promise<boolean> {
		const [row] = await sql<{ found: boolean }[]>`SELECT to_regclass('takedown_purged_files') IS NOT NULL AS found`
		return row?.found === true
	}

	return {
		get,

		async list(state: ReportState, cursor: string | null, limit: number) {
			const size = Math.min(Math.max(limit, 1), PAGE_MAX)
			const offset = cursor && /^\d{1,6}$/.test(cursor) ? Number(cursor) : 0
			const rows = await sql<ReportRow[]>`
				SELECT ${columns} FROM moderation_reports r
				WHERE ${state === 'open' ? sql`r.closed_at IS NULL` : sql`r.closed_at IS NOT NULL`}
				ORDER BY ${state === 'open' ? urgency : sql`r.closed_at DESC, r.number`}
				LIMIT ${size} OFFSET ${offset}`
			const [count] = await sql<{ open: number }[]>`
				SELECT count(*)::int AS open FROM moderation_reports WHERE closed_at IS NULL`
			return {
				items: await toReports(rows),
				cursor: rows.length === size ? String(offset + size) : null,
				open: count?.open ?? 0,
			}
		},

		/**
		 * Writes down which sites new reports name. It happens once, soon after a report comes in,
		 * because a domain can point elsewhere by the time somebody reads it.
		 */
		async nameSubjects(): Promise<void> {
			const rows = await sql<{ number: string; links: string }[]>`
				SELECT number, links FROM moderation_reports WHERE subjects IS NULL ORDER BY created_at LIMIT 100`
			for (const row of rows) {
				// One report that cannot be looked up must not hold up the others, or the mail.
				await nameSubjectsOf(row).catch((error: Error) =>
					logger.warn('Could not look up what a report names', { number: row.number, error: error.name }),
				)
			}
		},

		/**
		 * Other sites with a picture or other media file that is byte for byte one of the reported
		 * sites'. What a takedown already purged is compared by its CID, which outlives the file.
		 */
		async copies(report: Report): Promise<CopiesResponse> {
			const { subjects } = report
			const uri = sql`'at://' || did || '/place.wisp.fs/' || rkey`
			const reported = sql`(${uri} = ANY(${subjects}) OR did = ANY(${subjects}))`
			const purged = (await hasPurges())
				? sql`UNION SELECT f.path, f.cid FROM takedown_purged_files f JOIN takedown_purges p ON p.id = f.purge_id
						WHERE ${reported} AND f.path IS NOT NULL AND f.cid IS NOT NULL`
				: sql``
			const files = await sql<{ path: string; cid: string }[]>`
				SELECT f.path, f.cid FROM site_cache, jsonb_each_text(file_cids) AS f(path, cid) WHERE ${reported} ${purged}`
			const linked = new Set<string>()
			for (const link of report.links) linked.add((await findNamedSite(sql, link))?.path ?? '')
			const compared = new Map<string, string>()
			for (const file of files)
				if (linked.has(file.path) || !PAGE_PARTS.test(file.path)) compared.set(file.cid, file.path)
			if (compared.size === 0) return { compared: 0, copies: [], truncated: false }

			const found = await sql<{ did: string; rkey: string; path: string; cid: string }[]>`
				SELECT did, rkey, f.path, f.cid FROM site_cache CROSS JOIN jsonb_each_text(file_cids) AS f(path, cid)
				JOIN unnest(${[...compared.keys()]}::text[]) AS wanted(cid) ON wanted.cid = f.cid
				WHERE NOT ${reported}
				ORDER BY did, rkey, f.path LIMIT ${MAX_COPIES}`
			const byUri = new Map<string, { path: string; same: string }[]>()
			for (const row of found) {
				const copies = byUri.get(siteUriOf(row)) ?? []
				copies.push({ path: row.path, same: compared.get(row.cid) ?? '' })
				byUri.set(siteUriOf(row), copies)
			}
			const sites = await sitesByUri([...byUri.keys()])
			return {
				compared: compared.size,
				copies: [...byUri].map(([uri, files]) => ({ uri, site: sites.get(uri) ?? null, files })),
				truncated: found.length === MAX_COPIES,
			}
		},

		async close(number: string, outcome: Outcome, note: string, moderator: string): Promise<void> {
			await sql`
				UPDATE moderation_reports SET outcome = ${outcome}, outcome_note = ${note}, closed_by = ${moderator}, closed_at = now()
				WHERE number = ${number}`
		},
		async reopen(number: string): Promise<void> {
			await sql`
				UPDATE moderation_reports SET outcome = NULL, outcome_note = '', closed_by = NULL, closed_at = NULL
				WHERE number = ${number}`
		},
		async saveCybertip(number: string, id: string): Promise<void> {
			await sql`UPDATE moderation_reports SET cybertip_id = ${id} WHERE number = ${number}`
		},

		/** Forgets who sent a report that was closed long enough ago. The report itself stays. */
		async forgetReporters(): Promise<void> {
			await sql`
				UPDATE moderation_reports SET contact = '', signature = ''
				WHERE closed_at < now() - ${REPORTER_KEPT}::interval AND (contact <> '' OR signature <> '')`
		},

		/** Open reports whose mail is due, most urgent first, as far as `perHour` has room. */
		async dueMail(perHour: number): Promise<MailableReport[]> {
			await sql`
				UPDATE moderation_reports SET mail_state = 'unsure'
				WHERE mail_state = 'sending' AND mail_at < now() - ${STALE_SENDING}::interval`
			const rows = await sql<ReportRow[]>`
				SELECT ${columns} FROM moderation_reports r
				WHERE r.mail_state = 'waiting' AND r.mail_after <= now() AND r.closed_at IS NULL
				ORDER BY ${urgency}
				LIMIT greatest(0, ${perHour}::int - (SELECT count(*)::int FROM moderation_reports
					WHERE mail_state <> 'waiting' AND mail_at > now() - interval '1 hour'))`
			return rows.map((row) => ({
				number: row.number,
				kind: row.kind,
				links: linesOf(row.links),
				deadlineAt: row.deadline_at?.toISOString() ?? null,
				attempts: row.mail_attempts,
			}))
		},
		/** Takes the mail of a report for the one time it may be handed over; false when it was taken before. */
		async claimMail(number: string): Promise<boolean> {
			const rows = await sql`
				UPDATE moderation_reports SET mail_state = 'sending', mail_at = now()
				WHERE number = ${number} AND mail_state = 'waiting' RETURNING number`
			return rows.length > 0
		},
		async mailSettled(number: string, state: 'sent' | 'unsure'): Promise<void> {
			await sql`
				UPDATE moderation_reports SET mail_state = ${state}, mail_at = now(), mail_attempts = mail_attempts + 1
				WHERE number = ${number}`
		},
		/** The server did not take it, so it may be tried again. `state` is how this try left it. */
		async mailRefused(number: string, state: 'waiting' | 'sending', waitSeconds: number): Promise<void> {
			await sql`
				UPDATE moderation_reports SET mail_state = 'waiting', mail_at = NULL, mail_attempts = mail_attempts + 1,
					mail_after = now() + make_interval(secs => ${waitSeconds})
				WHERE number = ${number} AND mail_state = ${state}`
		},
	}
}

export type ReportStore = ReturnType<typeof createReportStore>
