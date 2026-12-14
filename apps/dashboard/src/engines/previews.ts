import type { Did, Nsid } from '@atcute/lexicons'
import {
	PREVIEW_SECRET_KEY,
	type PreviewSetupPorts,
	parsePreviewHook,
	previewHookRecord,
	previewHookRkey,
	type TangledRepo,
	toTangledRepos,
} from '@wispplace/preview-setup'
import { type AccountClients, ok } from '../api/clients'
import { listRecordsUpTo } from '../api/list-records'
import { deleteWebhook, listWebhookRecords, putWebhook } from './webhooks'

const MAX_REPOS = 300
const TIMEOUT_MS = 8_000

export interface BrowserPreviewDeps {
	clients: AccountClients
	/** Origin of the account's PDS, where the app-password check signs in. */
	pds: string
	botUrl: string
	/** The account's wisp subdomain labels. */
	claims: () => Promise<string[]>
	/** Whether the account's sign-in was granted the spindle secret methods. */
	canSetSecrets: () => Promise<boolean>
	/**
	 * Requests to hosts outside the account's session: its spindle, and its PDS for the password
	 * check. Tests pass a fake; the page passes `fetch`.
	 */
	fetch: typeof fetch
	timeoutMs?: number
}

const repoUri = (did: Did, repo: TangledRepo) => `at://${did}/sh.tangled.repo/${repo.rkey}`

/** The JWT payload's `scope`, unverified: it only tells an app password from the account password. */
function tokenScope(jwt: unknown): string | undefined {
	if (typeof jwt !== 'string') return undefined
	try {
		const part = (jwt.split('.')[1] ?? '').replace(/-/g, '+').replace(/_/g, '/')
		const payload = JSON.parse(atob(part.padEnd(Math.ceil(part.length / 4) * 4, '=')))
		return typeof payload?.scope === 'string' ? payload.scope : undefined
	} catch {
		return undefined
	}
}

/**
 * Preview setup done from the browser, as main-app's route did it on the server: records go to the
 * account's own repo, the deploy secret goes from here straight to the repo's spindle with a
 * short-lived token the PDS mints for that one method, and the app password reaches only the PDS
 * (to check it) and the spindle.
 */
export function browserPreviewPorts(deps: BrowserPreviewDeps): PreviewSetupPorts {
	const { clients, botUrl } = deps
	const { did } = clients
	const timeout = () => AbortSignal.timeout(deps.timeoutMs ?? TIMEOUT_MS)
	// A redirect would carry the token or the password to a host nobody chose.
	const external = (url: string, init: RequestInit) =>
		deps.fetch(url, { ...init, redirect: 'error', signal: timeout() })

	const spindleCall = async (repo: TangledRepo, lxm: string, init: RequestInit & { query?: string } = {}) => {
		const { token } = await ok(
			clients.pds.get('com.atproto.server.getServiceAuth', {
				params: { aud: `did:web:${repo.spindle}` as Did, lxm: lxm as Nsid, exp: Math.floor(Date.now() / 1000) + 60 },
			}),
		)
		const { query = '', ...rest } = init
		const response = await external(`https://${repo.spindle}/xrpc/${lxm}${query}`, {
			...rest,
			headers: { ...rest.headers, Authorization: `Bearer ${token}` },
		})
		if (!response.ok) throw new Error(`the spindle answered ${response.status}`)
		return response
	}

	const pdsOrigin = () => {
		if (!deps.pds) throw new Error('the account’s server is not known yet')
		return deps.pds.replace(/\/$/, '')
	}

	return {
		listRepos: async () => toTangledRepos(await listRecordsUpTo(clients, 'sh.tangled.repo', MAX_REPOS)),
		listHooks: async () =>
			(await listWebhookRecords(clients)).flatMap(({ uri, value }) => {
				const hook = parsePreviewHook(botUrl, uri.split('/').pop() ?? '', value)
				return hook ? [hook] : []
			}),
		claims: deps.claims,
		canSetSecrets: deps.canSetSecrets,
		hasSecret: async (repo) => {
			const query = `?${new URLSearchParams({ repo: repoUri(did, repo) })}`
			const body = (await (await spindleCall(repo, 'sh.tangled.repo.listSecrets', { query })).json()) as {
				secrets?: { key?: unknown }[]
			}
			return (body.secrets ?? []).some((secret) => secret.key === PREVIEW_SECRET_KEY)
		},
		checkAppPassword: async (password) => {
			const origin = pdsOrigin()
			const response = await external(`${origin}/xrpc/com.atproto.server.createSession`, {
				method: 'POST',
				headers: { 'Content-Type': 'application/json' },
				body: JSON.stringify({ identifier: did, password }),
			})
			if (response.status === 401) return false
			if (!response.ok) throw new Error(`the pds answered ${response.status}`)
			const created = (await response.json()) as { accessJwt?: unknown; refreshJwt?: unknown }
			// The check made a session; end it so the only one left is the workflow's.
			if (typeof created.refreshJwt === 'string') {
				await external(`${origin}/xrpc/com.atproto.server.deleteSession`, {
					method: 'POST',
					headers: { Authorization: `Bearer ${created.refreshJwt}` },
				}).catch(() => undefined)
			}
			// Only the access token's scope tells an app password apart from the account password.
			return tokenScope(created.accessJwt)?.startsWith('com.atproto.appPass') === true
		},
		setSecret: async (repo, value) => {
			await spindleCall(repo, 'sh.tangled.repo.addSecret', {
				method: 'POST',
				headers: { 'Content-Type': 'application/json' },
				body: JSON.stringify({ repo: repoUri(did, repo), key: PREVIEW_SECRET_KEY, value }),
			})
		},
		putHook: async (repo, claim) => {
			await putWebhook(clients, previewHookRecord(botUrl, did, repo.name, claim), {
				allowLoopbackDev: false,
				rkey: previewHookRkey(repo.name),
			})
		},
		deleteHook: (rkey) => deleteWebhook(clients, rkey),
	}
}
