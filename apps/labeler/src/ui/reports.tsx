import type { ReportKind } from '@wispplace/database'
import { type ReactNode, useCallback, useEffect, useState } from 'react'
import {
	type CopiesResponse,
	type Me,
	OUTCOMES,
	type Outcome,
	type Report,
	type SiteSummary,
} from '../moderation/types'
import { NCII, type Reason } from '../reasons'
import type { Api } from './api'
import { LabelChips } from './cards'
import { actorName, ago, isDid, openable, parseSiteUri, shortDid, timeLeft } from './format'
import { formatRoute, type Route } from './route'
import type { Base } from './state'
import type { Takedown } from './takedown'

const KINDS: Record<ReportKind, string> = {
	intimate: 'Intimate picture, without consent',
	child: 'Sexualises a child',
	scam: 'Phishing, scam or malware',
	harm: 'Hate, threats or private information',
	other: 'Something else',
}
/** What the takedown dialog starts with. A scam may be either of two labels, so it asks. */
const LIKELY: Partial<Record<ReportKind, Reason>> = { intimate: NCII }
const OUTCOME_NAMES: Record<Outcome, string> = {
	removed: 'taken down',
	'left-up': 'nothing wrong',
	'not-found': 'not here',
	duplicate: 'duplicate',
}
/** When a deadline starts to look like one. */
const SOON_MS = 12 * 3600_000

const messageOf = (error: unknown) => (error instanceof Error ? error.message : String(error))

type Shared = {
	api: Api
	sites: Base['sites']
	accounts: Base['accounts']
	me: Me | null
	onTakedown: (takedown: Takedown) => void
	notify: (text: string) => void
}

/** Every report that is open, the most urgent first; or the closed ones; or one by its number. */
export function ReportsPage(
	props: Shared & {
		route: Extract<Route, { kind: 'reports' | 'report' }>
		onSites: (sites: SiteSummary[]) => void
		onOpenCount: (open: number) => void
	},
) {
	const { route, api, onSites, onOpenCount } = props
	const [reports, setReports] = useState<Report[] | null>(null)
	const [cursor, setCursor] = useState<string | null>(null)
	const [loading, setLoading] = useState(false)
	const [error, setError] = useState<string | null>(null)
	const number = route.kind === 'report' ? route.number : null
	const state = route.kind === 'reports' ? route.state : 'open'

	const load = useCallback(
		async (from: string | null) => {
			setLoading(true)
			setError(null)
			try {
				const page = number
					? { items: [(await api.report(number)).report], cursor: null }
					: await api.reports(state, from)
				onSites(page.items.flatMap((report) => report.sites))
				if ('open' in page) onOpenCount(page.open)
				setReports((current) => (from && current ? [...current, ...page.items] : page.items))
				setCursor(page.cursor)
			} catch (failure) {
				setError(messageOf(failure))
			}
			setLoading(false)
		},
		[api, number, state, onSites, onOpenCount],
	)
	// The callbacks are made again on every render above; the page is keyed by its route.
	// biome-ignore lint/correctness/useExhaustiveDependencies: loads once per route
	useEffect(() => void load(null), [])

	const changed = (report: Report) => {
		onSites(report.sites)
		setReports((current) => current?.map((known) => (known.number === report.number ? report : known)) ?? null)
		api.reports('open', null).then(
			(result) => onOpenCount(result.open),
			() => {},
		)
	}

	return (
		<>
			<p className="report-views">
				{number ? (
					<a href="#/reports">all open reports</a>
				) : (
					<a href={formatRoute({ kind: 'reports', state: state === 'open' ? 'closed' : 'open' })}>
						{state === 'open' ? 'closed reports' : 'open reports'}
					</a>
				)}
			</p>
			{!reports && loading && <p className="empty">loading…</p>}
			{reports?.length === 0 && (
				<p className="empty">{state === 'open' ? 'No open reports. ✓' : 'Nothing was closed yet.'}</p>
			)}
			{reports?.map((report) => (
				<ReportCard key={report.number} {...props} report={report} onChange={changed} />
			))}
			{error && (
				<p className="card-error" role="alert">
					{error}
				</p>
			)}
			{(cursor || error) && (
				<div className="load-more">
					<button type="button" className="ghost" disabled={loading} onClick={() => load(cursor)}>
						{loading ? 'loading…' : error ? 'retry' : 'load more'}
					</button>
				</div>
			)}
		</>
	)
}

function Deadline({ at }: { at: string }) {
	const left = Date.parse(at) - Date.now()
	return (
		<span className={`deadline${left < SOON_MS ? ' is-soon' : ''}`} title={at}>
			{timeLeft(at, Date.now())}
		</span>
	)
}

const MAIL: Record<Report['mail']['state'], string | null> = {
	waiting: 'not mailed yet',
	sending: 'mail on its way',
	sent: null,
	unsure: 'the mail may not have arrived',
}

function ReportCard(props: Shared & { report: Report; onChange: (report: Report) => void }) {
	const { report, api, me, onChange, notify } = props
	const [busy, setBusy] = useState(false)
	const [error, setError] = useState<string | null>(null)
	const child = report.kind === 'child'

	const change = async (write: () => Promise<{ report: Report }>) => {
		setBusy(true)
		setError(null)
		try {
			onChange((await write()).report)
		} catch (failure) {
			setError(messageOf(failure))
		}
		setBusy(false)
	}
	const hold = (subject: string) =>
		change(async () => {
			const placed = await api.holdReported({ number: report.number, subject })
			if (placed.purges > 0) notify('On hold, but copies from before an earlier takedown are already gone.')
			return placed
		})

	return (
		<article className={`card report${child ? ' is-child' : ''}`} aria-busy={busy}>
			<header className="card-head">
				<h2 className="card-title">{KINDS[report.kind]}</h2>
				{report.deadlineAt && !report.closed && <Deadline at={report.deadlineAt} />}
			</header>
			<p className="meta">
				<a href={formatRoute({ kind: 'report', number: report.number })}>{report.number}</a>
				<span title={report.createdAt}>came in {ago(report.createdAt, Date.now())}</span>
				{!report.closed && MAIL[report.mail.state] && <span>{MAIL[report.mail.state]}</span>}
			</p>

			{child && (
				<p className="sealed">
					Don’t open it, save it or send it to anybody. Nothing on this page loads it, and its link is only text.
				</p>
			)}
			<ul className="links">
				{report.links.map((link, at) => {
					const href = child ? null : openable(link)
					return (
						// biome-ignore lint/suspicious/noArrayIndexKey: the lines never move, and two can be the same
						<li key={at}>
							{href ? (
								<a href={href} target="_blank" rel="noopener noreferrer">
									{link}
								</a>
							) : (
								link
							)}
						</li>
					)
				})}
			</ul>

			<Words report={report} />

			{report.subjects.length === 0 && (
				<p className="muted">
					No public site matches the link.
					{child && ' If you find the site, take it down as “sexualises a child”. That puts it on hold.'}
				</p>
			)}
			{report.subjects.map((subject) => (
				<Subject
					key={subject}
					{...props}
					subject={subject}
					known={report.sites.find((site) => site.uri === subject) ?? null}
					action={
						child
							? { name: 'put on hold', done: report.held.includes(subject) && 'on hold', run: () => hold(subject) }
							: null
					}
				/>
			))}

			{child && <Cybertip key={report.cybertipId} report={report} busy={busy} change={change} api={api} />}
			{report.kind === 'intimate' && <Copies {...props} />}

			{error && (
				<p className="card-error" role="alert">
					{error}
				</p>
			)}
			{report.closed ? (
				<p className="verdict-line">
					closed: <strong>{OUTCOME_NAMES[report.closed.outcome]}</strong>
					{report.closed.note && <span className="note-text"> “{report.closed.note}”</span>}
					<span className="muted">
						{' '}
						· {actorName(report.closed.by, me)} · {ago(report.closed.at, Date.now())}
					</span>{' '}
					<button
						type="button"
						className="ghost small"
						disabled={busy}
						onClick={() => change(() => api.closeReport({ number: report.number, outcome: null }))}
					>
						open again
					</button>
				</p>
			) : (
				<Close
					busy={busy}
					onClose={(outcome, note) => change(() => api.closeReport({ number: report.number, outcome, note }))}
				/>
			)}
		</article>
	)
}

/** What the reporter wrote, as text and nothing else. */
function Words({ report }: { report: Report }) {
	const who = { me: 'the person reporting', for: 'somebody they may speak for', '': '' }[report.standing]
	const words: [string, string][] = [
		['which picture', report.picture],
		['who is in it', who],
		['what shows it', report.evidence],
		['note', report.note],
		['signed', report.signature],
		['reach them', report.contact],
	]
	const given = words.filter(([, text]) => text)
	if (given.length === 0) return null
	return (
		<>
			<dl className="words">
				{given.map(([name, text]) => (
					<div key={name}>
						<dt>{name}</dt>
						<dd>{text}</dd>
					</div>
				))}
			</dl>
			{report.kind === 'intimate' && !report.closed && (
				<p className="muted">The page said we tell them when it’s gone. Nothing does that by itself.</p>
			)}
		</>
	)
}

/** A site or account a report is about, and what can be done with it. */
function Subject(
	props: Shared & {
		report: Report
		subject: string
		known: SiteSummary | null
		/** Instead of the takedown. */
		action: { name: string; done: string | false; run: () => void } | null
		children?: ReactNode
	},
) {
	const { subject, action, onTakedown, report } = props
	// The card's own copy is from when it was loaded; a takedown since then is in the shared state.
	const site = props.sites[subject] ?? props.known
	const did = isDid(subject) ? subject : (parseSiteUri(subject)?.did ?? subject)
	const labels = site?.labels ?? props.accounts[subject]?.labels ?? []
	const down = labels.some((label) => label.val === '!takedown')
	const name = site ? `@${site.handle} / ${site.rkey}` : isDid(subject) ? `all of ${shortDid(subject)}` : subject
	return (
		<div className="subject">
			<div className="subject-head">
				<a href={formatRoute({ kind: 'account', did })}>{name}</a>
				{action ? (
					action.done ? (
						<strong>{action.done} ✓</strong>
					) : (
						<button type="button" className="danger solid" onClick={action.run}>
							{action.name}
						</button>
					)
				) : (
					!down && (
						<button
							type="button"
							className="danger"
							onClick={() =>
								onTakedown({
									subject,
									what: name,
									reason: LIKELY[report.kind],
									note: `report ${report.number}`,
								})
							}
						>
							take down
						</button>
					)
				)}
			</div>
			<LabelChips labels={labels} accountDid={did} />
			{props.children}
		</div>
	)
}

function Cybertip(props: {
	report: Report
	busy: boolean
	api: Api
	change: (write: () => Promise<{ report: Report }>) => Promise<void>
}) {
	const { report } = props
	const [id, setId] = useState(report.cybertipId)
	return (
		<form
			className="cybertip"
			onSubmit={(event) => {
				event.preventDefault()
				void props.change(() => props.api.saveCybertip({ number: report.number, id }))
			}}
		>
			<p>
				Then report it at{' '}
				<a href="https://report.cybertip.org/" target="_blank" rel="noopener noreferrer">
					report.cybertip.org
				</a>{' '}
				and keep the number they give you.
			</p>
			<label className="field">
				<span>CyberTipline report number</span>
				<input value={id} maxLength={64} autoComplete="off" onChange={(event) => setId(event.target.value)} />
			</label>
			<button type="submit" disabled={props.busy || id.trim() === report.cybertipId}>
				{report.cybertipId && id.trim() === report.cybertipId ? 'saved' : 'save number'}
			</button>
		</form>
	)
}

/** Other sites with the very same files, which the law wants removed too. */
function Copies(props: Shared & { report: Report }) {
	const { api, report } = props
	const [found, setFound] = useState<CopiesResponse | null>(null)
	const [error, setError] = useState<string | null>(null)
	const look = useCallback(() => {
		setError(null)
		api.copies(report.number).then(setFound, (failure) => setError(messageOf(failure)))
	}, [api, report.number])
	useEffect(look, [look])

	if (error)
		return (
			<p className="card-error" role="alert">
				Could not look for the same files elsewhere: {error}{' '}
				<button type="button" className="small" onClick={look}>
					retry
				</button>
			</p>
		)
	if (!found) return <p className="muted">looking for the same files elsewhere…</p>
	const compared = `${found.compared} picture${found.compared === 1 ? '' : 's'} or other media file${found.compared === 1 ? '' : 's'}`
	if (found.copies.length === 0)
		return (
			<p className="muted">
				{found.compared === 0
					? 'There are no pictures to compare with other sites. Look by hand if there should be.'
					: `No other site has the same file (${compared} compared).`}
			</p>
		)
	return (
		<section className="copies">
			<h3>The same files on other sites</h3>
			<p className="muted">
				{compared} compared, on {found.copies.length} site{found.copies.length === 1 ? '' : 's'}
				{found.truncated && ', and there are more'}. Check that it is the picture they mean.
			</p>
			{found.copies.map((copy) => (
				<Subject key={copy.uri} {...props} subject={copy.uri} known={copy.site} action={null}>
					<ul className="same">
						{copy.files.map((file) => (
							<li key={file.path}>
								{file.path} <span className="muted">is {file.same}</span>
							</li>
						))}
					</ul>
				</Subject>
			))}
		</section>
	)
}

function Close(props: { busy: boolean; onClose: (outcome: Outcome, note: string) => void }) {
	const [note, setNote] = useState('')
	return (
		<div className="more">
			<p className="more-label">close as</p>
			<div className="danger-row">
				{OUTCOMES.map((outcome) => (
					<button key={outcome} type="button" disabled={props.busy} onClick={() => props.onClose(outcome, note.trim())}>
						{OUTCOME_NAMES[outcome]}
					</button>
				))}
			</div>
			<input
				className="note"
				value={note}
				maxLength={1000}
				onChange={(event) => setNote(event.target.value)}
				placeholder="note, for moderators"
				aria-label="note"
			/>
		</div>
	)
}
