import { MODERATION_SCHEMA_STATEMENTS, REPORT_SCHEMA_STATEMENTS } from '@wispplace/database'
import { createLogger } from '@wispplace/observability'
import type postgres from 'postgres'
import type { ModerationConfig } from '../config'
import interfacePage from '../ui/index.html'
import loginPage from '../ui/login.html'
import { createModerationApi, type LabelerActions } from './api'
import { createModeratorAuth } from './auth'
import { createReportMailer } from './report-mail'
import { createReportStore } from './reports'
import { sendMail } from './smtp'
import { createModerationStore } from './store'
import { createSiteSync, resolveHandleFromDidDoc } from './sync'
import { createModelClassifier, createTriageWorker } from './triage'

const logger = createLogger('moderation')
/** How soon a new report shows its sites and is mailed. */
const REPORT_INTERVAL_MS = 10_000

export async function migrateModeration(sql: postgres.Sql) {
	for (const statement of [...MODERATION_SCHEMA_STATEMENTS, ...REPORT_SCHEMA_STATEMENTS]) await sql.unsafe(statement)
}

/**
 * The moderation queue: keeps moderation_sites in step with site_cache, runs the
 * model's first pass, and serves the interface and its API.
 */
export async function startModeration({
	sql,
	config,
	labelerDid,
	labeler,
}: {
	sql: postgres.Sql
	config: ModerationConfig
	labelerDid: string
	labeler: LabelerActions
}) {
	await migrateModeration(sql)
	const store = createModerationStore(sql, labelerDid)
	const reports = createReportStore(sql, store)
	const sync = createSiteSync({ sql, store })
	const triage = config.triageUrl
		? createTriageWorker({
				store,
				model: config.triageModel,
				classify: createModelClassifier({ endpoint: config.triageUrl, model: config.triageModel }),
			})
		: null
	const auth = createModeratorAuth({
		sql,
		publicUrl: config.publicUrl,
		moderators: new Set(config.moderators),
		resolveHandle: resolveHandleFromDidDoc,
	})
	const api = createModerationApi({ store, reports, auth, labeler, apiToken: config.apiToken })

	const { reportMail } = config
	const mailer = reportMail
		? createReportMailer({
				reports,
				send: (mail, commit) => sendMail(reportMail, mail, commit),
				publicUrl: config.publicUrl,
				addresses: { from: reportMail.from, to: reportMail.to },
			})
		: null
	if (!mailer) logger.info('New reports are not mailed: REPORT_MAIL_USER is not set')

	/** Runs `pass`, unless the one before is still at it. */
	function oneAtATime(name: string, pass: () => Promise<void>) {
		let running = false
		return async () => {
			if (running) return
			running = true
			try {
				await pass()
			} catch (error) {
				logger.warn(`${name} failed`, { error: (error as Error).message })
			} finally {
				running = false
			}
		}
	}
	const tick = oneAtATime('Moderation pass', async () => {
		await sync.syncAll()
		if (triage) await triage.drain()
	})
	// Apart from the pass above, which can spend many minutes with the model.
	const reportTick = oneAtATime('Report pass', async () => {
		await reports.nameSubjects()
		await mailer?.run()
	})
	const syncTimer = setInterval(tick, config.syncIntervalMs)
	const reportTimer = setInterval(reportTick, REPORT_INTERVAL_MS)
	const tidyTick = oneAtATime('Tidy pass', async () => {
		await store.markMissingDeleted()
		await reports.forgetReporters()
	})
	const tidyTimer = setInterval(tidyTick, 10 * 60_000)
	void tick()
	void reportTick()

	const text = (body: string, status: number) => new Response(`${body}\n`, { status })
	return {
		store,
		stop() {
			clearInterval(syncTimer)
			clearInterval(reportTimer)
			clearInterval(tidyTimer)
		},
		routes: {
			'/': interfacePage,
			'/login': loginPage,
			'/logout': (req: Request) => auth.logout(req),
			'/oauth-client-metadata.json': () => auth.metadata(),
			'/oauth/login': async (req: Request) => {
				const handle = new URL(req.url).searchParams.get('handle')?.trim().replace(/^@/, '')
				if (!handle) return new Response(null, { status: 302, headers: { location: '/login' } })
				return auth.start(handle).catch((error) => text(`could not start sign-in: ${(error as Error).message}`, 400))
			},
			'/oauth/callback': (req: Request) =>
				auth.callback(req).catch((error) => text(`sign-in failed: ${(error as Error).message}`, 400)),
			...api,
		},
	}
}
