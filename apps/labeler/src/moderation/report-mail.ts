import type { ReportKind } from '@wispplace/database'
import { createLogger } from '@wispplace/observability'
import type { MailableReport, ReportStore } from './reports'
import { type Mail, MailRefused, MailUnsure } from './smtp'

const logger = createLogger('moderation-reports')

/** Enough for any real day; the rest of a flood waits in the queue, which shows it at once anyway. */
const MAILS_PER_HOUR = 20
const MAX_LINKS = 5
const MAX_LINK_LENGTH = 200
const FIRST_RETRY_SECONDS = 60
const LAST_RETRY_SECONDS = 30 * 60

const WHAT: Record<ReportKind, string> = {
	intimate: 'an intimate picture, without consent',
	child: 'a site that sexualises a child',
	scam: 'phishing, a scam or malware',
	harm: 'hate, threats or private information',
	other: 'something else',
}

/**
 * A reported link as text nothing turns into a link again: a reporter must not be able to put one
 * in this inbox, and mail filters drop mails with phishing links. Null when it is no address.
 */
export function defang(link: string): string | null {
	let text = link
	if (!/^at:\/\//i.test(link)) {
		try {
			const url = new URL(/^https?:\/\//i.test(link) ? link : `https://${link}`)
			text = `${url.protocol.replace('tt', 'xx')}//${url.host}${url.pathname}${url.search}`
		} catch {
			return null
		}
	}
	if (!/^[\x21-\x7e]+$/.test(text)) return null
	return text.slice(0, MAX_LINK_LENGTH).replaceAll('.', '[.]')
}

const utc = (iso: string) =>
	new Intl.DateTimeFormat('en-GB', {
		timeZone: 'UTC',
		weekday: 'short',
		day: 'numeric',
		month: 'short',
		year: 'numeric',
		hour: '2-digit',
		minute: '2-digit',
	}).format(new Date(iso))

/**
 * The mail about one report. Every word of it is ours except the links, and those are defanged.
 * Nothing says who reported, and for a child not even where: that is on the moderation page only.
 */
export function composeReportMail(
	report: MailableReport,
	publicUrl: string,
	addresses: { from: string; to: string },
): Mail {
	const deadline = report.deadlineAt ? `${utc(report.deadlineAt)} UTC` : null
	const links = report.links.map(defang).filter((link) => link !== null)
	const where =
		report.kind === 'child'
			? ['Please do not open what it is about. The link is on the page below and nowhere else.']
			: [
					'Where, written so that it cannot be clicked:',
					...links.slice(0, MAX_LINKS),
					...(links.length > MAX_LINKS ? [`and ${links.length - MAX_LINKS} more`] : []),
				]
	const message = [
		`From: wisp.place reports <${addresses.from}>`,
		`To: <${addresses.to}>`,
		`Subject: [${report.number}] ${WHAT[report.kind]}${deadline ? `, by ${deadline}` : ''}`,
		`Date: ${new Date().toUTCString().replace('GMT', '+0000')}`,
		`Message-ID: <${report.number}@wisp.place>`,
		'Auto-Submitted: auto-generated',
		'MIME-Version: 1.0',
		'Content-Type: text/plain; charset=us-ascii',
		'',
		`Report ${report.number}: ${WHAT[report.kind]}.`,
		...(deadline ? [`It has to be down by ${deadline}, 48 hours after it came in.`] : []),
		'',
		...where,
		'',
		`Read it and decide: ${publicUrl}/#/report/${report.number}`,
		'',
	]
	return { ...addresses, message: message.join('\n') }
}

/**
 * Mails each new report once. The mail is claimed in the database right before the server may take
 * it. A failure before that is tried again for as long as the report is open. One after it is not,
 * since the mail may have arrived; the moderation page says so instead.
 */
export function createReportMailer({
	reports,
	send,
	publicUrl,
	addresses,
	perHour = MAILS_PER_HOUR,
}: {
	reports: Pick<ReportStore, 'dueMail' | 'claimMail' | 'mailSettled' | 'mailRefused'>
	send: (mail: Mail, commit: () => Promise<boolean>) => Promise<boolean>
	publicUrl: string
	addresses: { from: string; to: string }
	perHour?: number
}) {
	async function deliver(report: MailableReport): Promise<void> {
		const { number } = report
		let claimed = false
		const claim = async () => {
			claimed = await reports.claimMail(number)
			return claimed
		}
		try {
			if (await send(composeReportMail(report, publicUrl, addresses), claim)) await reports.mailSettled(number, 'sent')
		} catch (error) {
			if (error instanceof MailUnsure) {
				logger.warn('The mail about a report may not have arrived', { number, error: error.message })
				await reports.mailSettled(number, 'unsure')
				return
			}
			if (!(error instanceof MailRefused)) throw error
			const wait = Math.min(FIRST_RETRY_SECONDS * 2 ** report.attempts, LAST_RETRY_SECONDS)
			logger.warn('Could not mail a report yet', { number, error: error.message, retrySeconds: wait })
			await reports.mailRefused(number, claimed ? 'sending' : 'waiting', wait)
		}
	}

	return {
		async run(): Promise<void> {
			for (const report of await reports.dueMail(perHour)) await deliver(report)
		},
	}
}
