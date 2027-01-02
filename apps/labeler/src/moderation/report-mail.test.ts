import { describe, expect, test } from 'bun:test'
import { composeReportMail, createReportMailer, defang } from './report-mail'
import type { MailableReport } from './reports'
import { MailRefused, MailUnsure } from './smtp'

const ADDRESSES = { from: 'reports@wisp.place', to: 'contact@wisp.place' }
const report: MailableReport = {
	number: 'R-2345-6789',
	kind: 'intimate',
	links: ['https://bad.wisp.place/gallery?a=1', 'see evil.example\r\nBcc: x@evil.example', 'b.example/'],
	deadlineAt: '2027-01-04T11:05:00.000Z',
	attempts: 0,
}
const compose = (change: Partial<MailableReport> = {}) =>
	composeReportMail({ ...report, ...change }, 'https://moderation.test', ADDRESSES).message

describe('the mail about a report', () => {
	test('has the number, the kind, the deadline and the page', () => {
		const [head, text] = compose()
			.split('\n\n', 1)
			.concat(compose().slice(compose().indexOf('\n\n') + 2))
		expect(head?.split('\n').slice(0, 3)).toEqual([
			'From: wisp.place reports <reports@wisp.place>',
			'To: <contact@wisp.place>',
			'Subject: [R-2345-6789] an intimate picture, without consent, by Mon, 4 Jan 2027, 11:05 UTC',
		])
		expect(text).toContain('down by Mon, 4 Jan 2027, 11:05 UTC')
		expect(text).toContain('https://moderation.test/#/report/R-2345-6789')
		expect(compose({ kind: 'scam', deadlineAt: null })).toContain(
			'Subject: [R-2345-6789] phishing, a scam or malware\n',
		)
	})

	test('no link a reporter typed is one again, and nothing of it is a header', () => {
		const text = compose()
		expect(text).toContain('hxxps://bad[.]wisp[.]place/gallery?a=1')
		expect(text).toContain('hxxps://b[.]example/')
		expect(text).not.toMatch(/bcc|evil\.example/i)
		expect(text.match(/https?:\/\/\S+/g)).toEqual(['https://moderation.test/#/report/R-2345-6789'])
		// biome-ignore lint/suspicious/noControlCharactersInRegex: the mail says it is ASCII
		expect(text).toMatch(/^[\x00-\x7f]*$/)
	})

	test('about a child it does not say where, or how much there is', () => {
		const text = compose({ kind: 'child', deadlineAt: null })
		expect(text).not.toMatch(/bad|gallery|b\[|example|hxxp/)
		expect(text).toContain('do not open')
	})

	test('defang takes addresses only', () => {
		expect(defang('at://did:plc:abc/place.wisp.fs/x')).toBe('at://did:plc:abc/place[.]wisp[.]fs/x')
		expect(defang('https://user:pw@bad.example/é')).toBe('hxxps://bad[.]example/%C3%A9')
		for (const text of ['', 'two words', 'javascript:alert(1)//.'])
			expect(defang(text) ?? '').not.toMatch(/:\/\/\S*\.\S/)
		expect(defang(`https://a.example/${'x'.repeat(5000)}`)?.length).toBeLessThan(220)
	})
})

describe('createReportMailer', () => {
	const setup = (send: (commit: () => Promise<boolean>) => Promise<boolean>, claimable = true, attempts = 0) => {
		const done: unknown[][] = []
		const mailer = createReportMailer({
			reports: {
				dueMail: async () => [{ ...report, attempts }],
				claimMail: async (number) => {
					done.push(['claim', number])
					return claimable
				},
				mailSettled: async (...args) => void done.push(['settled', ...args]),
				mailRefused: async (...args) => void done.push(['refused', ...args]),
			},
			send: (_mail, commit) => send(commit),
			publicUrl: 'https://moderation.test',
			addresses: ADDRESSES,
		})
		return { run: () => mailer.run(), done }
	}
	const number = report.number

	test('claims, sends, and notes that it went', async () => {
		const { run, done } = setup((commit) => commit())
		await run()
		expect(done).toEqual([
			['claim', number],
			['settled', number, 'sent'],
		])
	})

	test('tries again later when the server did not take it, less and less often', async () => {
		for (const [attempts, wait] of [
			[0, 60],
			[3, 480],
			[50, 1800],
		] as const) {
			const early = setup(() => Promise.reject(new MailRefused('down')), true, attempts)
			await early.run()
			expect(early.done).toEqual([['refused', number, 'waiting', wait]])
		}
		const late = setup(async (commit) => {
			await commit()
			throw new MailRefused('554 no')
		})
		await late.run()
		expect(late.done[1]).toEqual(['refused', number, 'sending', 60])
	})

	test('never again when it may have arrived, or when somebody else has it', async () => {
		const unsure = setup(async (commit) => {
			await commit()
			throw new MailUnsure('closed')
		})
		await unsure.run()
		expect(unsure.done[1]).toEqual(['settled', number, 'unsure'])
		const taken = setup((commit) => commit(), false)
		await taken.run()
		expect(taken.done).toEqual([['claim', number]])
	})
})
