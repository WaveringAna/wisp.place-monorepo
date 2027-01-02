import { LABELER_SCHEMA_STATEMENTS } from '@wispplace/database'
import type postgres from 'postgres'
import type { SignedLabel } from './labels'
import type { PrivateReason } from './reasons'

/** A label with its place in the labeler's log. Sequence numbers only grow; gaps are allowed. */
export type StoredLabel = SignedLabel & { seq: number }

export interface LabelStore {
	/** Append one signed label to the log, with a moderator note that is never published. */
	append(label: SignedLabel, note: string): Promise<StoredLabel>
	/** Log entries after `cursor`, oldest first: the backfill for subscribeLabels. */
	after(cursor: number, limit: number): Promise<StoredLabel[]>
	latestSeq(): Promise<number>
	/**
	 * Append the labels of one takedown, in order and in one transaction. With `because`, the labels
	 * tell nothing and carry no note.
	 */
	takeDown(labels: readonly SignedLabel[], note: string, because: Because | null): Promise<StoredLabel[]>
	/** Append the negations that end a subject's takedown, and end its private reasons with it. */
	restore(labels: readonly SignedLabel[], subject: string, note: string): Promise<Restored>
	/**
	 * The newest label per (uri, cid, val) whose uri matches a pattern, negations included,
	 * with seq after `cursor`, oldest first. A pattern ending in `*` matches by prefix.
	 */
	current(patterns: readonly string[], cursor: number, limit: number): Promise<StoredLabel[]>
	/**
	 * Put the label's subject on hold, in one transaction with appending the label. The label is
	 * left out when the subject already has a takedown that does not run out.
	 */
	hold(takedown: SignedLabel, note: string, because?: Because | null): Promise<PlacedHold>
	/** End a hold; false when there was none. */
	release(subject: string): Promise<boolean>
	isHeld(subject: string): Promise<boolean>
	/** Every hold in force, oldest first. */
	holds(): Promise<Hold[]>
}

/** A reason only moderators may know, and who gave it. */
export type Because = { reason: PrivateReason; note: string; moderator: string }

/** `private`: a private reason ended too, so the note went there and not to the labels. */
export type Restored = { labels: StoredLabel[]; private: boolean }

/** Private: only a signed-in moderator or the admin token may learn that a subject is on hold. */
export type Hold = { subject: string; note: string; createdAt: string }

export type PlacedHold = {
	label: StoredLabel | null
	/** Purges of the subject before the hold. What they threw away is gone. */
	purges: number
}

type LabelRow = {
	seq: string | number
	src: string
	uri: string
	cid: string | null
	val: string
	neg: boolean
	cts: string
	exp: string | null
	sig: Uint8Array
}

function fromRow(row: LabelRow): StoredLabel {
	return {
		seq: Number(row.seq),
		ver: 1,
		src: row.src,
		uri: row.uri,
		...(row.cid ? { cid: row.cid } : {}),
		val: row.val,
		...(row.neg ? { neg: true as const } : {}),
		cts: row.cts,
		...(row.exp ? { exp: row.exp } : {}),
		sig: new Uint8Array(row.sig),
	}
}

/** Split uriPatterns into exact URIs and LIKE prefixes, escaping LIKE's own wildcards. */
export function splitPatterns(patterns: readonly string[]): { exact: string[]; prefixes: string[] } {
	const exact: string[] = []
	const prefixes: string[] = []
	for (const pattern of patterns) {
		if (pattern.endsWith('*')) prefixes.push(`${pattern.slice(0, -1).replace(/[\\%_]/g, '\\$&')}%`)
		else exact.push(pattern)
	}
	return { exact, prefixes }
}

export async function migrateLabelStore(sql: postgres.Sql): Promise<void> {
	for (const statement of LABELER_SCHEMA_STATEMENTS) await sql.unsafe(statement)
}

async function insertLabel(sql: postgres.ISql, label: SignedLabel, note: string): Promise<StoredLabel> {
	const [row] = await sql<LabelRow[]>`
		INSERT INTO labeler_labels (src, uri, cid, val, neg, cts, exp, sig, note)
		VALUES (${label.src}, ${label.uri}, ${label.cid ?? null}, ${label.val}, ${label.neg === true},
			${label.cts}, ${label.exp ?? null}, ${label.sig}, ${note})
		RETURNING seq, src, uri, cid, val, neg, cts, exp, sig
	`
	if (!row) throw new Error('label insert returned no row')
	return fromRow(row)
}

/** Purges of a site or of an account's sites. The list is main-app's, and may not exist yet. */
async function countPurges(sql: postgres.ISql, subject: string): Promise<number> {
	const [table] = await sql<{ found: boolean }[]>`SELECT to_regclass('takedown_purges') IS NOT NULL AS found`
	if (!table?.found) return 0
	const [row] = await sql<{ purges: number }[]>`
		SELECT count(*)::int AS purges FROM takedown_purges
		WHERE ${subject} IN (did, 'at://' || did || '/place.wisp.fs/' || rkey)
	`
	return row?.purges ?? 0
}

async function insertReason(sql: postgres.ISql, subject: string, because: Because): Promise<void> {
	await sql`
		INSERT INTO moderation_reasons (subject, reason, note, moderator)
		VALUES (${subject}, ${because.reason}, ${because.note}, ${because.moderator})
		ON CONFLICT (subject, reason) WHERE lifted_at IS NULL DO NOTHING
	`
}

async function insertLabels(sql: postgres.ISql, labels: readonly SignedLabel[], note: string): Promise<StoredLabel[]> {
	const stored: StoredLabel[] = []
	for (const label of labels) stored.push(await insertLabel(sql, label, note))
	return stored
}

export function createPostgresLabelStore(sql: postgres.Sql, src: string): LabelStore {
	return {
		append: (label, note) => insertLabel(sql, label, note),

		async after(cursor, limit) {
			const rows = await sql<LabelRow[]>`
				SELECT seq, src, uri, cid, val, neg, cts, exp, sig FROM labeler_labels
				WHERE src = ${src} AND seq > ${cursor} ORDER BY seq LIMIT ${limit}
			`
			return rows.map(fromRow)
		},

		async latestSeq() {
			const [row] = await sql<{ seq: string | null }[]>`SELECT max(seq) AS seq FROM labeler_labels`
			return Number(row?.seq ?? 0)
		},

		async current(patterns, cursor, limit) {
			const { exact, prefixes } = splitPatterns(patterns)
			const rows = await sql<LabelRow[]>`
				SELECT * FROM (
					SELECT DISTINCT ON (uri, coalesce(cid, ''), val) seq, src, uri, cid, val, neg, cts, exp, sig
					FROM labeler_labels
					WHERE src = ${src} AND (uri = ANY(${exact}) OR uri LIKE ANY(${prefixes}))
					ORDER BY uri, coalesce(cid, ''), val, seq DESC
				) latest
				WHERE seq > ${cursor} ORDER BY seq LIMIT ${limit}
			`
			return rows.map(fromRow)
		},

		takeDown(labels, note, because) {
			return sql.begin(async (tx) => {
				const subject = labels[0]?.uri
				if (because && subject) await insertReason(tx, subject, because)
				return await insertLabels(tx, labels, because ? '' : note)
			})
		},

		restore(labels, subject, note) {
			return sql.begin(async (tx) => {
				const ended = await tx`
					UPDATE moderation_reasons SET lifted_at = now(), lifted_note = ${note}
					WHERE subject = ${subject} AND lifted_at IS NULL RETURNING id
				`
				const wasPrivate = ended.length > 0
				return { labels: await insertLabels(tx, labels, wasPrivate ? '' : note), private: wasPrivate }
			})
		},

		hold(takedown, note, because = null) {
			return sql.begin(async (tx) => {
				if (because) await insertReason(tx, takedown.uri, because)
				await tx`
					INSERT INTO moderation_holds (subject, note) VALUES (${takedown.uri}, ${note})
					ON CONFLICT (subject) WHERE released_at IS NULL DO NOTHING
				`
				const [newest] = await tx<{ neg: boolean; exp: string | null }[]>`
					SELECT neg, exp FROM labeler_labels
					WHERE src = ${src} AND uri = ${takedown.uri} AND val = ${takedown.val}
					ORDER BY seq DESC LIMIT 1
				`
				const stands = newest !== undefined && !newest.neg && newest.exp === null
				return {
					label: stands ? null : await insertLabel(tx, takedown, ''),
					purges: await countPurges(tx, takedown.uri),
				}
			})
		},

		async release(subject) {
			const rows = await sql`
				UPDATE moderation_holds SET released_at = now()
				WHERE subject = ${subject} AND released_at IS NULL RETURNING id
			`
			return rows.length > 0
		},

		async isHeld(subject) {
			const rows = await sql`SELECT 1 FROM moderation_holds WHERE subject = ${subject} AND released_at IS NULL`
			return rows.length > 0
		},

		async holds() {
			const rows = await sql<{ subject: string; note: string; created_at: Date }[]>`
				SELECT subject, note, created_at FROM moderation_holds WHERE released_at IS NULL ORDER BY id
			`
			return rows.map((row) => ({ subject: row.subject, note: row.note, createdAt: row.created_at.toISOString() }))
		},
	}
}

/** The same contract in memory, for tests and local runs without postgres. */
export function createMemoryLabelStore(): LabelStore & { notes: Map<number, string>; reasons: Map<string, Because> } {
	const log: StoredLabel[] = []
	const notes = new Map<number, string>()
	const reasons = new Map<string, Because>()
	const held = new Map<string, Hold>()
	const matches = (uri: string, patterns: readonly string[]) =>
		patterns.some((p) => (p.endsWith('*') ? uri.startsWith(p.slice(0, -1)) : uri === p))
	const append = (label: SignedLabel, note: string): StoredLabel => {
		const stored = { ...label, seq: log.length + 1 }
		log.push(stored)
		notes.set(stored.seq, note)
		return stored
	}
	return {
		notes,
		reasons,
		append: async (label, note) => append(label, note),
		async takeDown(labels, note, because) {
			if (because && labels[0]) reasons.set(labels[0].uri, because)
			return labels.map((label) => append(label, because ? '' : note))
		},
		async restore(labels, subject, note) {
			const wasPrivate = reasons.delete(subject)
			return { labels: labels.map((label) => append(label, wasPrivate ? '' : note)), private: wasPrivate }
		},
		async after(cursor, limit) {
			return log.filter((l) => l.seq > cursor).slice(0, limit)
		},
		async latestSeq() {
			return log.length
		},
		async current(patterns, cursor, limit) {
			const latest = new Map<string, StoredLabel>()
			for (const label of log) {
				if (matches(label.uri, patterns)) latest.set(`${label.uri}\u0000${label.cid ?? ''}\u0000${label.val}`, label)
			}
			return [...latest.values()]
				.filter((l) => l.seq > cursor)
				.sort((a, b) => a.seq - b.seq)
				.slice(0, limit)
		},
		async hold(takedown, note, because = null) {
			const subject = takedown.uri
			if (because) reasons.set(subject, because)
			if (!held.has(subject)) held.set(subject, { subject, note, createdAt: new Date().toISOString() })
			const [newest] = log.filter((l) => l.uri === subject && l.val === takedown.val).reverse()
			const stands = newest !== undefined && !newest.neg && !newest.exp
			return { label: stands ? null : append(takedown, ''), purges: 0 }
		},
		release: async (subject) => held.delete(subject),
		isHeld: async (subject) => held.has(subject),
		holds: async () => [...held.values()],
	}
}
