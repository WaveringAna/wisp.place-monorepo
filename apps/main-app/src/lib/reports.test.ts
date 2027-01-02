import { describe, expect, test } from 'bun:test'
import { createReportNumber, MAX_REPORT_LINKS, parseReport, REPORT_LIMITS, ReportRefusal } from './reports'

const id = '6f9619ff-8b86-4d01-b42d-00cf4fc964ff'
const scam = { id, url: 'https://bad.wisp.place/login', kind: 'scam' }
const intimate = {
	id,
	url: 'https://bad.wisp.place/gallery',
	kind: 'intimate',
	which: 'the third photo down',
	who: 'me',
	noconsent: true,
	reach: '+49 30 1234',
	sign: 'Ada L.',
}

const refused = (form: unknown): string | null => {
	try {
		parseReport(form)
		return null
	} catch (error) {
		if (error instanceof ReportRefusal) return error.field
		throw error
	}
}

describe('parseReport', () => {
	test('a scam needs a link and nothing else', () => {
		expect(parseReport(scam)).toEqual({
			requestId: id,
			kind: 'scam',
			links: 'https://bad.wisp.place/login',
			note: '',
			contact: '',
			picture: '',
			standing: '',
			noConsent: false,
			evidence: '',
			signature: '',
		})
	})

	test('an intimate picture needs everything the law asks of a request', () => {
		expect(parseReport({ ...intimate, why: 'I never saw it before' })).toMatchObject({
			picture: 'the third photo down',
			standing: 'me',
			noConsent: true,
			evidence: 'I never saw it before',
			contact: '+49 30 1234',
			signature: 'Ada L.',
		})
		for (const field of ['which', 'who', 'noconsent', 'reach', 'sign'])
			expect(refused({ ...intimate, [field]: undefined })).toBe(field)
		expect(refused({ ...intimate, sign: '   ' })).toBe('sign')
		expect(refused({ ...intimate, noconsent: 'on' })).toBe('noconsent')
	})

	test('answers to questions that were not asked are not kept', () => {
		expect(parseReport({ ...scam, sign: 'Ada', which: 'x', reach: 'y', noconsent: true })).toMatchObject({
			signature: '',
			picture: '',
			contact: '',
			noConsent: false,
		})
	})

	test('refuses what is missing, unknown, too long or no link', () => {
		for (const form of [null, 'x', [], {}, { ...scam, id: 'x' }]) expect(refused(form)).toBe('id')
		for (const url of [undefined, '', ' \n ', 'the casino one', { a: 1 }]) expect(refused({ ...scam, url })).toBe('url')
		for (const kind of [undefined, 'copyright', 'constructor']) expect(refused({ ...scam, kind })).toBe('kind')
		expect(refused({ ...scam, note: 'x'.repeat(REPORT_LIMITS.note + 1) })).toBe('note')
		expect(refused({ ...scam, mail: 'not an address' })).toBe('mail')
		expect(refused({ ...scam, url: 'a.example\n'.repeat(MAX_REPORT_LINKS + 1) })).toBe('url')
	})

	test('keeps lines and letters, and drops what postgres or a terminal would choke on', () => {
		const report = parseReport({ ...scam, url: 'a.example\r\nb.example', note: 'hé\u0000llo\u001b[31m\tthere 🙂' })
		expect(report.links).toBe('a.example\nb.example')
		expect(report.note).toBe('héllo[31m\tthere 🙂')
	})
})

test('report numbers are short, readable and do not repeat', () => {
	const numbers = new Set(Array.from({ length: 2000 }, createReportNumber))
	expect(numbers.size).toBe(2000)
	for (const number of numbers) expect(number).toMatch(/^R-[2-9B-DF-HJKMNP-TV-Z]{4}-[2-9B-DF-HJKMNP-TV-Z]{4}$/)
})
