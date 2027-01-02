/**
 * The moderation API's wire types, shared by the server (src/moderation) and the
 * interface (src/ui). See apps/labeler/DESIGN.md.
 */

import type { ReportKind } from '@wispplace/database'
import type { Reason } from '../reasons'

export type Verdict = 'fine' | 'empty' | 'mass-created' | 'spam'
export const VERDICTS: readonly Verdict[] = ['fine', 'empty', 'mass-created', 'spam']

/** Labels a moderator can apply from the interface. A `!takedown` also says why. */
export type ModerationAction = '!takedown' | '!hide'
export const MODERATION_ACTIONS: readonly ModerationAction[] = ['!takedown', '!hide']

/**
 * pending: seen, not yet triaged. clear: the model saw nothing. flagged: the model
 * flagged it. reviewed: a moderator gave the site or its account a verdict.
 */
export type SubjectState = 'pending' | 'clear' | 'flagged' | 'reviewed'

export type Triage = {
	flag: boolean
	category: string
	reason: string
	confidence: number
	/** The files the verdict rests on: `/` for the front page, else manifest paths. */
	files?: string[]
	model: string
	at: string
}

/**
 * A label in force. With `private` it is no label but a reason from moderation_reasons, which only
 * a signed-in moderator is ever sent.
 */
export type ActiveLabel = { uri: string; val: string; cts: string; private?: true }

export type VerdictRecord = {
	value: Verdict
	note: string
	by: string
	at: string
	/** A verdict on the account covers every site of it. */
	scope: 'site' | 'account'
}

export type SiteSummary = {
	/** The site's record: at://<did>/place.wisp.fs/<rkey>. */
	uri: string
	did: string
	rkey: string
	handle: string
	/** Where it is served: a verified custom domain, a wisp subdomain, or sites.wisp.place/<handle>/<rkey>/. */
	url: string
	domains: string[]
	title: string
	/** The first few hundred characters of visible text. */
	excerpt: string
	/** Hosts the page links to. */
	outbound: string[]
	files: number
	firstSeen: string
	/** When this version of the site was published. */
	updated: string
	deleted: boolean
	state: SubjectState
	verdict: VerdictRecord | null
	triage: Triage | null
	/** Active labels on the site or on its account. */
	labels: ActiveLabel[]
	/**
	 * Said to sexualise a child. There is no address, title or text then, so nothing can open,
	 * preview or quote it. Only a signed-in moderator is told.
	 */
	sealed?: true
}

export type QueueView = 'flagged' | 'pending' | 'recent' | 'reviewed'

export type QueueResponse = {
	items: SiteSummary[]
	cursor: string | null
	counts: Record<QueueView, number>
}

export type ModerationEvent = {
	id: number
	/** A site URI or an account DID. */
	subject: string
	kind: 'seen' | 'triaged' | 'verdict' | 'label'
	/** A moderator DID, `model:<name>` or `system`. */
	actor: string
	/**
	 * triaged: Triage. verdict: { verdict: Verdict | null, note }.
	 * label: { val, neg, note, seq, reason }; a private takedown has only val and neg.
	 * seen: { recordCid, updated }.
	 */
	data: Record<string, unknown>
	at: string
	/** The subject's handle and, for a site, its title, when known. */
	handle: string | null
	title: string | null
}

export type AccountView = {
	did: string
	handle: string
	verdict: VerdictRecord | null
	labels: ActiveLabel[]
	sites: SiteSummary[]
	events: ModerationEvent[]
}

export type Me = { did: string; handle: string }

export type VerdictRequest = { uri: string; verdict: Verdict | null; note?: string }
/** `reason` is required to take something down, and ignored otherwise. */
export type LabelRequest = { uri: string; val: ModerationAction; neg: boolean; reason?: Reason; note?: string }
export type ApiError = { error: string }

/** How a report ended. */
export const OUTCOMES = ['removed', 'left-up', 'not-found', 'duplicate'] as const
export type Outcome = (typeof OUTCOMES)[number]

export type Report = {
	number: string
	kind: ReportKind
	/** As the reporter typed them. */
	links: string[]
	note: string
	contact: string
	/** Intimate pictures only, as the other three below. */
	picture: string
	standing: '' | 'me' | 'for'
	evidence: string
	signature: string
	createdAt: string
	deadlineAt: string | null
	/** What the links name: site URIs, or account DIDs where no site could be told. */
	subjects: string[]
	sites: SiteSummary[]
	/** Those of `subjects` that are on hold. */
	held: string[]
	mail: { state: 'waiting' | 'sending' | 'sent' | 'unsure'; attempts: number; at: string | null }
	/** What NCMEC's CyberTipline answered. */
	cybertipId: string
	closed: { outcome: Outcome; note: string; by: string; at: string } | null
}

export type ReportState = 'open' | 'closed'
export type ReportsResponse = { items: Report[]; cursor: string | null; open: number }

/** Another site with the very same files as a reported one. */
export type FileCopy = {
	uri: string
	/** Null when the queue has not seen the site yet. */
	site: SiteSummary | null
	files: { path: string; same: string }[]
}
/** `compared`: how many pictures and other media the reported sites have. */
export type CopiesResponse = { compared: number; copies: FileCopy[]; truncated: boolean }

/** `outcome: null` opens the report again. */
export type CloseReportRequest = { number: string; outcome: Outcome | null; note?: string }
export type HoldReportRequest = { number: string; subject: string }
export type CybertipRequest = { number: string; id: string }
