import { REPORT_KINDS, type ReportKind } from '@wispplace/database'
import type { SQL } from 'bun'

/** What the form sends, checked. Empty strings are questions left blank or not asked. */
export interface Report {
	/** Made by the page: the same form sent twice is one report. */
	requestId: string
	kind: ReportKind
	links: string
	note: string
	contact: string
	picture: string
	standing: '' | 'me' | 'for'
	noConsent: boolean
	evidence: string
	signature: string
}

/** The form's own field names, so the page can show a refusal beside the question. */
export type ReportField =
	| 'url'
	| 'kind'
	| 'which'
	| 'who'
	| 'noconsent'
	| 'why'
	| 'reach'
	| 'sign'
	| 'note'
	| 'mail'
	| 'id'

export class ReportRefusal extends Error {
	constructor(
		readonly field: ReportField,
		message: string,
	) {
		super(message)
	}
}

/** Characters per answer. report.html has the same numbers as `maxlength`. */
export const REPORT_LIMITS = {
	url: 4000,
	which: 1000,
	why: 4000,
	reach: 320,
	sign: 200,
	note: 4000,
	mail: 320,
} as const
export const MAX_REPORT_LINKS = 20
/** Every answer at its limit in four-byte characters, with room for the JSON around them. */
export const MAX_REPORT_BODY_BYTES = 64 * 1024

/** 47 USC 223a(a)(3): a valid request is acted on within 48 hours. */
const REMOVAL_HOURS = 48
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i
const EMAIL = /^[^\s@]+@[^\s@]+\.[^\s@]+$/
// Everything unprintable but tab and newline: postgres refuses NUL, and none of it is an answer.
// biome-ignore lint/suspicious/noControlCharactersInRegex: these are the characters to drop
const UNPRINTABLE = /[\u0000-\u0008\u000b-\u001f\u007f-\u009f]/g

/** Checks what came from the form, or throws a {@link ReportRefusal} naming the field to fix. */
export function parseReport(input: unknown): Report {
	const form = (typeof input === 'object' && input !== null ? input : {}) as Record<string, unknown>

	const text = (field: keyof typeof REPORT_LIMITS, missing?: string): string => {
		const raw = form[field]
		const value = typeof raw === 'string' ? raw.replace(/\r\n?/g, '\n').replace(UNPRINTABLE, '').trim() : ''
		if (!value && missing) throw new ReportRefusal(field, missing)
		if (value.length > REPORT_LIMITS[field])
			throw new ReportRefusal(field, `That’s too long for us to keep. ${REPORT_LIMITS[field]} characters fit here.`)
		return value
	}

	if (typeof form.id !== 'string' || !UUID.test(form.id))
		throw new ReportRefusal('id', 'Something is wrong with this page. Please load it again.')
	const links = text('url', 'Please tell us where it is.')
	const lines = links.split('\n').filter((line) => line.trim())
	if (lines.length > MAX_REPORT_LINKS)
		throw new ReportRefusal('url', `${MAX_REPORT_LINKS} links fit in one report. Please send the rest in another one.`)
	if (!lines.some((line) => /\.|did:/.test(line)))
		throw new ReportRefusal('url', 'We need a link to find it, like https://example.wisp.place/page.')
	const kind = REPORT_KINDS.find((known) => known === form.kind)
	if (!kind) throw new ReportRefusal('kind', 'Please pick what’s wrong with it.')

	const blank = { picture: '', standing: '', noConsent: false, evidence: '', signature: '' } as const
	if (kind !== 'intimate') {
		const contact = text('mail')
		if (contact && !EMAIL.test(contact)) throw new ReportRefusal('mail', 'That doesn’t look like an email address.')
		return { requestId: form.id, kind, links, note: text('note'), contact, ...blank }
	}
	const picture = text('which', 'Please tell us which picture it is.')
	if (form.who !== 'me' && form.who !== 'for') throw new ReportRefusal('who', 'Please tell us who’s in it.')
	if (form.noconsent !== true) throw new ReportRefusal('noconsent', 'We need you to tick this to act on it.')
	return {
		requestId: form.id,
		kind,
		links,
		note: '',
		picture,
		standing: form.who,
		noConsent: true,
		evidence: text('why'),
		contact: text('reach', 'Please leave a way to reach you.'),
		signature: text('sign', 'Please type your name to sign this.'),
	}
}

// No vowels, so a number never spells anything, and nothing that reads as another character.
const NUMBER_ALPHABET = '23456789BCDFGHJKMNPQRSTVWXYZ'

/** `R-7K3M-9QWT`: short enough to read out, and it tells nothing about how many there are. */
export function createReportNumber(): string {
	const pick = () => NUMBER_ALPHABET[crypto.getRandomValues(new Uint32Array(1))[0]! % NUMBER_ALPHABET.length]
	const four = () => Array.from({ length: 4 }, pick).join('')
	return `R-${four()}-${four()}`
}

export interface ReportCaps {
	perHour: number
	perDay: number
}

/** Over all instances together, because the count is the table's. */
export const DEFAULT_REPORT_CAPS: ReportCaps = { perHour: 100, perDay: 500 }

/** Saves a report and answers with its number, or null when there have been too many lately. */
export type SaveReport = (report: Report) => Promise<string | null>

export function createReportStore(sql: SQL, caps: ReportCaps = DEFAULT_REPORT_CAPS): SaveReport {
	return async (report) => {
		const deadlineHours = report.kind === 'intimate' ? REMOVAL_HOURS : null
		// Twice, in case the first number was taken.
		for (let attempt = 0; attempt < 2; attempt++) {
			const [saved] = await sql<{ number: string }[]>`
				INSERT INTO moderation_reports (
					number, request_id, kind, links, note, contact,
					picture, standing, no_consent, evidence, signature, deadline_at
				)
				SELECT ${createReportNumber()}, ${report.requestId}::uuid, ${report.kind}, ${report.links}, ${report.note},
					${report.contact}, ${report.picture}, ${report.standing}, ${report.noConsent}, ${report.evidence},
					${report.signature}, now() + ${deadlineHours}::int * interval '1 hour'
				WHERE (SELECT count(*) FROM moderation_reports WHERE created_at > now() - interval '1 hour') < ${caps.perHour}::int
					AND (SELECT count(*) FROM moderation_reports WHERE created_at > now() - interval '1 day') < ${caps.perDay}::int
				ON CONFLICT DO NOTHING
				RETURNING number
			`
			if (saved) return saved.number
			const [earlier] = await sql<{ number: string }[]>`
				SELECT number FROM moderation_reports WHERE request_id = ${report.requestId}::uuid
			`
			if (earlier) return earlier.number
		}
		return null
	}
}
