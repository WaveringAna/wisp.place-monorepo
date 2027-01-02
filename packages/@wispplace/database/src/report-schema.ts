/**
 * What people tell us through https://wisp.place/report. Main-app writes one row per report and never
 * reads it back; the labeler does everything after that. It holds names, contacts and the places of
 * intimate pictures, so no public role, endpoint, label or log line may show any of it.
 */

/** What a report can be about. Copyright is not one: it needs a proper notice by email. */
export const REPORT_KINDS = ['intimate', 'child', 'scam', 'harm', 'other'] as const
export type ReportKind = (typeof REPORT_KINDS)[number]

/** Main-app and the labeler both run these, whichever starts first. Idempotent: safe to rerun. */
export const REPORT_SCHEMA_STATEMENTS: readonly string[] = [
	`CREATE TABLE IF NOT EXISTS moderation_reports (
		number TEXT PRIMARY KEY,
		-- made by the page, so that sending the same form again answers with the same report
		request_id UUID NOT NULL UNIQUE,
		kind TEXT NOT NULL,
		-- as they were typed, one on each line
		links TEXT NOT NULL,
		note TEXT NOT NULL DEFAULT '',
		contact TEXT NOT NULL DEFAULT '',
		-- intimate pictures only: what 47 USC 223a(a)(1)(B) asks of a request
		picture TEXT NOT NULL DEFAULT '',
		standing TEXT NOT NULL DEFAULT '',
		no_consent BOOLEAN NOT NULL DEFAULT false,
		evidence TEXT NOT NULL DEFAULT '',
		signature TEXT NOT NULL DEFAULT '',
		created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
		deadline_at TIMESTAMPTZ,

		-- the labeler's: the sites and accounts the links name, NULL until it has looked
		subjects TEXT[],
		-- waiting, sending, sent, or unsure when the server never said whether it took the mail
		mail_state TEXT NOT NULL DEFAULT 'waiting',
		mail_attempts INTEGER NOT NULL DEFAULT 0,
		mail_after TIMESTAMPTZ NOT NULL DEFAULT now(),
		mail_at TIMESTAMPTZ,
		cybertip_id TEXT NOT NULL DEFAULT '',
		outcome TEXT,
		outcome_note TEXT NOT NULL DEFAULT '',
		closed_by TEXT,
		closed_at TIMESTAMPTZ
	)`,
	`CREATE INDEX IF NOT EXISTS moderation_reports_created ON moderation_reports (created_at)`,
	`CREATE INDEX IF NOT EXISTS moderation_reports_open ON moderation_reports (deadline_at, created_at) WHERE closed_at IS NULL`,
]
