import { describe, expect, test } from 'bun:test'
import { withoutSignedInRedirect } from './landing-page'

const landingPage = await Bun.file(new URL('../../public/landingpage.html', import.meta.url)).text()

describe('landing page', () => {
	test('/home drops the signed-in redirect and nothing else', () => {
		expect(landingPage).toContain("location.replace('/editor')")
		const home = withoutSignedInRedirect(landingPage)
		expect(home).not.toContain("location.replace('/editor')")
		expect(landingPage.length - home.length).toBeLessThan(1200)
	})

	// The dashboard at /editor keeps its sign-ins in the browser. A landing page that asked the server
	// who is signed in, or signed people in through the server, sent them into a loop between / and /editor.
	test('signs people in through the dashboard and looks for its sessions, not the server', () => {
		expect(landingPage).not.toContain('/api/auth/')
		expect(landingPage).not.toContain('/api/user/')
		// The prefix of OAUTH_STORAGE in apps/dashboard/src/accounts/oauth-sessions.ts.
		expect(landingPage).toContain("key.startsWith('wisp-oauth:sessions:')")
		expect(landingPage).toContain('/editor/sign-in?handle=')
		expect(landingPage).toContain('/editor/sign-in?pds={{SIGNUP_PDS}}&amp;create')
	})

	test('the live feed escapes everything a record controls', () => {
		const item = landingPage.split('\n').find((line) => line.includes('class="feed-item"'))
		expect(item).toBeDefined()
		// Each interpolation is escaped, or built only from constants and the event time.
		for (const [, expr] of item!.matchAll(/\$\{((?:[^{}]|\{[^{}]*\})*)\}/g)) {
			expect(expr).toMatch(
				/^(esc\(|ago\(e\.t\)$|e\.op === 'create' \?|e\.files \? ` · \$\{esc\(e\.files\)\} files` : ''$)/,
			)
		}
		expect(landingPage).toContain(
			'files: Number.isSafeInteger(m.commit.record?.fileCount) ? m.commit.record.fileCount : 0,',
		)
	})
})
