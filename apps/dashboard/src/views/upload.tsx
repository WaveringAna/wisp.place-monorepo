import type { Did } from '@atcute/lexicons'
import { useQueryClient } from '@tanstack/react-query'
import type { DeployProgress } from '@wispplace/site-records'
import { isValidSiteName } from '@wispplace/site-records'
import { type DragEvent, type FormEvent, useEffect, useId, useReducer, useRef, useState } from 'react'
import { setActor } from '../accounts/scope'
import type { Account } from '../accounts/types'
import { type UploadLimits, useAccountStatuses } from '../data/account'
import { useDomains } from '../data/domains'
import { keys } from '../data/query'
import { expectSiteChange, useSites } from '../data/sites'
import { deployErrorText, deployPublic, limitProblem, pdsRefusedSize, uploadPrivate } from '../engines/deploy'
import { followRollout, type Rollout } from '../engines/rollout'
import { formatBytes, formatLimit, plural } from '../format'
import { addressSuffix, defaultClaim, labelOf, siteAddressUnder, type WispDomain } from '../model/domains'
import { defaultSiteAddress, isPreviewSite, type PublicSite, type SiteAddress, siteAddress } from '../model/sites'
import { useConfig, useScope, useServices } from '../services'
import { notify } from '../store'
import { Button, cx, Input, Section, Segmented } from '../ui'
import { uploadRoot } from '../upload/paths'
import {
	idleUpload,
	RECENT_FILES,
	rolloutText,
	type UploadOutcome,
	type UploadState,
	uploadReducer,
} from '../upload/progress'
import { type ActingAs, useActingAs } from './acting-as'

type Mode = 'update' | 'create' | 'private'
type Expiry = 'default' | 'never' | 'custom'

const MODES = [
	{ value: 'update', label: 'update a site' },
	{ value: 'create', label: 'new site' },
	{ value: 'private', label: 'private' },
] as const

const EXPIRIES = [
	{ value: 'default', label: '7 days' },
	{ value: 'never', label: 'never' },
	{ value: 'custom', label: 'custom' },
] as const

const readEntries = (reader: FileSystemDirectoryReader) =>
	new Promise<FileSystemEntry[]>((resolve, reject) => reader.readEntries(resolve, reject))

/** readEntries hands back directories in batches; an empty batch means done. */
async function readAllEntries(reader: FileSystemDirectoryReader): Promise<FileSystemEntry[]> {
	const batch = await readEntries(reader)
	return batch.length ? [...batch, ...(await readAllEntries(reader))] : []
}

const isFileEntry = (entry: FileSystemEntry): entry is FileSystemFileEntry => entry.isFile
const isDirectoryEntry = (entry: FileSystemEntry): entry is FileSystemDirectoryEntry => entry.isDirectory

/** Files under a dropped entry, named by their path so the folder layout survives the upload. */
async function entryFiles(entry: FileSystemEntry): Promise<File[]> {
	if (isFileEntry(entry)) {
		const file = await new Promise<File>((resolve, reject) => entry.file(resolve, reject))
		return [new File([file], entry.fullPath.replace(/^\//, ''), { type: file.type, lastModified: file.lastModified })]
	}
	if (isDirectoryEntry(entry)) {
		const children = await readAllEntries(entry.createReader())
		return (await Promise.all(children.map(entryFiles))).flat()
	}
	return []
}

const droppedFiles = async (items: DataTransferItemList) =>
	(
		await Promise.all(
			Array.from(items, (item) => item.webkitGetAsEntry())
				.filter((entry) => entry !== null)
				.map(entryFiles),
		)
	).flat()

const totalBytes = (files: readonly File[]) => files.reduce((sum, file) => sum + file.size, 0)

const submitLabel = (mode: Mode, fileCount: number) => {
	if (mode === 'private') return 'upload privately'
	if (mode === 'create' && fileCount === 0) return 'create empty site'
	return 'deploy ✦'
}

const expiryText = (expiry: Expiry, minutes: string) => {
	if (expiry === 'never') return 'never expires'
	if (expiry === 'custom') return minutes ? `expires in ${minutes} min` : 'expires in … min'
	return 'expires in 7 days'
}

/** What the heading says may be uploaded, once the account's limits are known. */
const limitsText = (mode: Mode, limits: UploadLimits | undefined) => {
	if (!limits) return null
	return mode === 'private'
		? `${formatLimit(limits.privateSiteBytes)} total · kept off your pds`
		: `${formatLimit(limits.fileBytes)} per file · ${formatLimit(limits.siteBytes)} total`
}

interface Destination {
	text: string
	/** Nothing chosen yet, so there is nowhere to show. */
	pending: boolean
}

/** What the form runs: a title for the log, and the work itself. */
type Run = (
	title: string,
	work: (signal: AbortSignal, onProgress: (progress: DeployProgress) => void) => Promise<UploadOutcome>,
) => Promise<boolean>

/**
 * Deploys from this browser. The files go from here to the account's own PDS (or, for a private
 * site, to wisp), so an upload lasts only as long as the tab stays open: the log is where it is
 * followed, and leaving mid-way asks first.
 */
export function UploadView() {
	const { accounts } = useScope()
	const { clients } = useServices()
	const acting = useActingAs()
	const statuses = useAccountStatuses(accounts)
	const [mode, setMode] = useState<Mode>('update')
	const [state, dispatch] = useReducer(uploadReducer, idleUpload)
	const abort = useRef<AbortController | null>(null)
	const { actor } = acting
	const limits = actor && statuses.get(actor.did)?.upload

	useEffect(() => {
		if (!state.running) return
		const warn = (event: BeforeUnloadEvent) => event.preventDefault()
		window.addEventListener('beforeunload', warn)
		return () => window.removeEventListener('beforeunload', warn)
	}, [state.running])

	// Asked as the account that deployed, whoever the form acts as by now. The next upload, or leaving, ends it.
	const manifest = state.outcome?.manifest
	useEffect(() => {
		if (!manifest) return
		const controller = new AbortController()
		void followRollout({
			clients: clients(manifest.did),
			manifest,
			signal: controller.signal,
			onChange: (rollout) => dispatch({ type: 'rollout', manifest, rollout }),
		})
		return () => controller.abort()
	}, [manifest, clients])

	const run: Run = async (title, work) => {
		const controller = new AbortController()
		abort.current = controller
		dispatch({ type: 'start', title, status: 'reading files' })
		try {
			const outcome = await work(controller.signal, (progress) => dispatch({ type: 'progress', progress }))
			dispatch({ type: 'done', outcome })
			return true
		} catch (error) {
			dispatch({ type: 'fail', error: deployErrorText(error), pdsSizeLimit: pdsRefusedSize(error) })
			return false
		}
	}

	return (
		<Section title="upload" meta={limitsText(mode, limits)}>
			{actor && (
				// Another account is another form: its sites, its subdomains, its limits.
				<UploadForm
					key={actor.did}
					actor={actor}
					acting={acting}
					limits={limits}
					mode={mode}
					onMode={setMode}
					busy={state.running}
					run={run}
					onStop={() => abort.current?.abort()}
				/>
			)}
			{state.title && <UploadLog state={state} />}
		</Section>
	)
}

interface UploadFormProps {
	actor: Account
	acting: ActingAs
	/** Unset until wisp has said what this account may upload. */
	limits: UploadLimits | undefined
	mode: Mode
	onMode: (mode: Mode) => void
	busy: boolean
	run: Run
	onStop: () => void
}

function UploadForm({ actor, acting, limits, mode: chosenMode, onMode, busy, run, onStop }: UploadFormProps) {
	const { clients, codec } = useServices()
	const { baseHost, sitesHost } = useConfig()
	const client = useQueryClient()
	const accountId = useId()
	const sites = useSites([actor])
	const publicSites = sites.rows.filter((site): site is PublicSite => site.kind === 'public' && !isPreviewSite(site))
	const [name, setName] = useState('')
	const [expiry, setExpiry] = useState<Expiry>('default')
	const [minutes, setMinutes] = useState('')
	const [files, setFiles] = useState<File[]>([])
	const claims = useDomains([actor]).rows[0]?.wisp ?? []
	// Null follows the account default, which may change while the form is open.
	const [chosenClaim, setClaim] = useState<string | null>(null)
	const accountDefault = defaultClaim(claims)
	const claim = claims.find((candidate) => candidate.domain === chosenClaim) ?? accountDefault

	// Nothing to update yet: start people on a new site instead of an empty picker.
	const mode = chosenMode === 'update' && sites.isSettled && publicSites.length === 0 ? 'create' : chosenMode
	const siteName = name.trim()
	const existing = publicSites.find((candidate) => candidate.rkey === siteName)
	const problem = limits && files.length > 0 ? limitProblem(files, limits, mode === 'private') : null
	// A name that cannot be a host label has no address under a claim: that site stays on the shared sites host.
	const canHold = (candidate: WispDomain) =>
		!siteName || siteAddressUnder(siteName, candidate.domain, { baseHost, sitesHost }) !== null
	/** The claim the new site will live under, if any can hold it. */
	const home = claim && canHold(claim) ? claim : undefined

	/** Where the upload will land, shown beside the submit button before anything is sent. */
	const target = ((): Destination => {
		if (mode === 'private') return { text: `private link · ${expiryText(expiry, minutes)}`, pending: false }
		if (existing) return { text: siteAddress(existing, actor.handle, sitesHost), pending: false }
		if (mode === 'update') return { text: 'pick a site', pending: true }
		const rkey = siteName || '…'
		return {
			text: home
				? `${rkey}${addressSuffix(home.domain, sitesHost)}`
				: defaultSiteAddress(sitesHost, actor.handle, rkey),
			pending: !siteName,
		}
	})()

	const chooseMode = (next: Mode) => {
		onMode(next)
		setName('')
	}

	const clear = () => {
		setFiles([])
		setName('')
		setClaim(null)
	}

	const size = files.length ? ` · ${plural(files.length, 'file')}, ${formatBytes(totalBytes(files))}` : ''
	const who = acting.several ? `@${actor.handle}/` : ''

	const deploy = () => {
		if (!limits) return
		// A new site starts out following the default, so picking another subdomain is the only change.
		const pin = !existing && home && accountDefault && home.domain !== accountDefault.domain ? home.domain : undefined
		const address: SiteAddress | undefined =
			!existing && home ? { domain: home.domain, text: target.text, pinned: pin !== undefined } : undefined
		return run(`deploy ${who}${siteName}${size}`, async (signal, onProgress) => {
			const result = await deployPublic({
				clients: clients(actor.did),
				codec,
				siteName,
				files,
				limits,
				pin,
				signal,
				onProgress,
			})
			// Not awaited: the row shows at once and the list catches up behind the log.
			void expectSiteChange(client, {
				kind: 'written',
				did: actor.did,
				rkey: result.rkey,
				cid: result.cid,
				at: Date.now(),
				as: 'deploying',
				...(address ? { address } : {}),
			})
			return {
				fileCount: result.fileCount,
				uploadedCount: result.uploadedCount,
				reusedCount: result.reusedCount,
				skipped: result.skipped,
				skippedCount: result.skippedCount,
				destination: target.text,
				manifest: { did: actor.did, uri: result.uri, cid: result.cid },
				...(result.pinFailure ? { warning: `it is not at ${pin} yet: ${result.pinFailure}` } : {}),
			}
		})
	}

	const sendPrivately = () =>
		run(`upload --private ${who}${siteName}${size}`, async (signal) => {
			const created = await uploadPrivate({
				clients: clients(actor.did),
				name: siteName,
				files,
				...(expiry === 'default' ? {} : { expiryMinutes: expiry === 'never' ? 0 : Number(minutes) }),
				signal,
			})
			void client.invalidateQueries({ queryKey: keys.sites(actor.did) })
			return {
				fileCount: created.fileCount,
				uploadedCount: created.fileCount,
				reusedCount: 0,
				skipped: [],
				skippedCount: 0,
				destination: null,
			}
		})

	const submit = async (event: FormEvent<HTMLFormElement>) => {
		event.preventDefault()
		if (mode !== 'create' && files.length === 0) return notify.error('choose some files first')
		if (mode !== 'private' && !isValidSiteName(siteName)) {
			return notify.error('a site name can use letters, digits and . _ ~ : -')
		}
		// Files and fields are kept when an upload fails, so retrying is one click.
		if (await (mode === 'private' ? sendPrivately() : deploy())) clear()
	}

	return (
		<form onSubmit={submit} className="mx-auto mt-5 max-w-3xl">
			<fieldset disabled={busy} className="upload-fields">
				{acting.several && (
					<>
						<label htmlFor={accountId} className="upload-label">
							account
						</label>
						<select
							id={accountId}
							className="input"
							value={actor.did}
							disabled={acting.locked}
							onChange={(event) => setActor(event.target.value as Did)}
						>
							{acting.choices.map((account) => (
								<option key={account.did} value={account.did}>
									@{account.handle}
								</option>
							))}
						</select>
					</>
				)}
				<span className="upload-label">mode</span>
				<Segmented label="what to upload" options={MODES} value={mode} onChange={chooseMode} />
				<SiteField mode={mode} sites={sites.isSettled ? publicSites : null} name={name} onName={setName} />
				{mode === 'create' && claim && !existing && claims.length > 1 && claims.some(canHold) && (
					<AddressField claims={claims} claim={claim} address={target.text} onClaim={setClaim} />
				)}
				{mode === 'private' && (
					<>
						<span className="upload-label">expires</span>
						<div className="flex flex-wrap items-center gap-3">
							<Segmented label="expires after" options={EXPIRIES} value={expiry} onChange={setExpiry} />
							{expiry === 'custom' && (
								<span className="inline-flex items-center gap-2">
									<Input
										aria-label="minutes until it expires"
										className="w-28"
										type="number"
										min={1}
										max={525600}
										step={1}
										required
										value={minutes}
										onChange={(event) => setMinutes(event.target.value)}
									/>
									<span className="text-ink-soft">min</span>
								</span>
							)}
						</div>
					</>
				)}
				<span className="upload-label upload-label-top">files</span>
				<DropZone files={files} onFiles={setFiles} busy={busy} />
			</fieldset>
			<div className="upload-command">
				{problem ? (
					<span className="min-w-0 flex-1 truncate text-bad">✗ {problem}</span>
				) : (
					!target.pending && (
						<>
							<span className="text-rose" aria-hidden="true">
								→
							</span>
							<span className="min-w-0 flex-1 truncate">
								{target.text}
								{mode === 'create' && existing && <span className="text-ink-soft"> · replaces what is there</span>}
							</span>
						</>
					)
				)}
				{busy && (
					<Button variant="ghost" className="ml-auto" onClick={onStop}>
						stop
					</Button>
				)}
				<Button
					variant="primary"
					type="submit"
					busy={busy}
					disabled={problem !== null || !limits}
					className={busy ? undefined : 'ml-auto'}
				>
					{submitLabel(mode, files.length)}
				</Button>
			</div>
		</form>
	)
}

interface SiteFieldProps {
	mode: Mode
	/** Null until the site list has loaded. */
	sites: PublicSite[] | null
	name: string
	onName: (name: string) => void
}

/** The label/control pair for which site: a picker when updating, a name otherwise. */
function SiteField({ mode, sites, name, onName }: SiteFieldProps) {
	const id = useId()
	const label = (
		<label htmlFor={id} className="upload-label">
			site
		</label>
	)

	if (mode === 'update') {
		return (
			<>
				{label}
				<select
					id={id}
					className="input"
					required
					value={name}
					onChange={(event) => onName(event.target.value)}
					disabled={!sites}
				>
					<option value="" disabled>
						{sites ? 'pick a site…' : 'loading sites…'}
					</option>
					{sites?.map((site) => (
						<option key={site.rkey} value={site.rkey}>
							{site.name}
						</option>
					))}
				</select>
			</>
		)
	}

	return (
		<>
			{label}
			<Input
				id={id}
				required
				placeholder={mode === 'private' ? 'client-preview' : 'my-cool-zine'}
				autoCapitalize="none"
				autoComplete="off"
				spellCheck={false}
				value={name}
				onChange={(event) => onName(event.target.value)}
			/>
		</>
	)
}

interface AddressFieldProps {
	claims: readonly WispDomain[]
	claim: WispDomain
	/** Where the site will answer with `claim` picked. */
	address: string
	onClaim: (domain: string) => void
}

/** Which subdomain a new site goes under, with its address beside the picker. Shown only when there is a choice. */
function AddressField({ claims, claim, address, onClaim }: AddressFieldProps) {
	const id = useId()
	return (
		<>
			<label htmlFor={id} className="upload-label">
				address
			</label>
			<span className="address-field">
				<select id={id} className="input" value={claim.domain} onChange={(event) => onClaim(event.target.value)}>
					{claims.map((candidate) => (
						<option key={candidate.domain} value={candidate.domain}>
							{labelOf(candidate.domain)}
						</option>
					))}
				</select>
				<span className="min-w-0 truncate text-ink-soft">{address}</span>
			</span>
		</>
	)
}

interface DropZoneProps {
	files: readonly File[]
	onFiles: (files: File[]) => void
	busy: boolean
}

/** An outlined folder that opens while something is dragged over it. */
const FolderIcon = ({ open }: { open: boolean }) => (
	<svg
		className="dropzone-icon"
		viewBox="0 0 48 40"
		width="48"
		height="40"
		fill="none"
		stroke="currentColor"
		strokeWidth="2.25"
		strokeLinejoin="round"
		strokeLinecap="round"
		aria-hidden="true"
	>
		<path d="M4 9a3 3 0 0 1 3-3h10l4 4.5h20a3 3 0 0 1 3 3V33a3 3 0 0 1-3 3H7a3 3 0 0 1-3-3Z" />
		{open ? <path d="M4 33 9.5 19a3 3 0 0 1 2.8-2H45l-6 17" /> : <path d="M4 16h40" />}
	</svg>
)

/**
 * A large drop target that is also the folder picker: dropping a folder or clicking anywhere on it
 * both work. Loose files and clearing sit underneath, outside the button.
 */
function DropZone({ files, onFiles, busy }: DropZoneProps) {
	const [dragging, setDragging] = useState(false)
	const filePicker = useRef<HTMLInputElement>(null)
	const folderPicker = useRef<HTMLInputElement | null>(null)
	const root = uploadRoot(files)
	const chosen = files.length > 0

	const pick = (picked: FileList | null) => {
		if (picked?.length) onFiles(Array.from(picked))
	}

	const drop = async (event: DragEvent) => {
		event.preventDefault()
		setDragging(false)
		if (busy) return
		try {
			const dropped = await droppedFiles(event.dataTransfer.items)
			if (dropped.length) onFiles(dropped)
		} catch {
			notify.error('could not read the dropped folder, try choosing it instead')
		}
	}

	return (
		<div className="min-w-0">
			<button
				type="button"
				className={cx('dropzone', dragging && 'dropzone-over', chosen && 'dropzone-full')}
				onClick={() => folderPicker.current?.click()}
				onDragOver={(event) => {
					event.preventDefault()
					if (!busy) setDragging(true)
				}}
				onDragLeave={(event) => {
					if (!event.currentTarget.contains(event.relatedTarget as Node | null)) setDragging(false)
				}}
				onDrop={drop}
			>
				<FolderIcon open={dragging} />
				{chosen ? (
					<>
						<span className="dropzone-title">
							<span className="text-ok" aria-hidden="true">
								✓{' '}
							</span>
							{root ? `${root}/` : 'loose files'}
						</span>
						<span className="dropzone-hint">
							{plural(files.length, 'file')} · {formatBytes(totalBytes(files))} · click to choose another folder
						</span>
					</>
				) : (
					<>
						<span className="dropzone-title">{dragging ? 'let go to add it' : 'drop your site folder here'}</span>
						<span className="dropzone-hint">or click to choose one</span>
					</>
				)}
			</button>
			<p className="dropzone-alt">
				{chosen ? (
					<button type="button" className="link-button" onClick={() => onFiles([])}>
						clear
					</button>
				) : (
					<>
						just a few files?{' '}
						<button type="button" className="link-button" onClick={() => filePicker.current?.click()}>
							pick them instead
						</button>
					</>
				)}
			</p>
			<input ref={filePicker} type="file" multiple hidden onChange={(event) => pick(event.target.files)} />
			<input
				ref={(input) => {
					// React has no typed prop for directory pickers yet.
					input?.setAttribute('webkitdirectory', '')
					folderPicker.current = input
				}}
				type="file"
				multiple
				hidden
				onChange={(event) => pick(event.target.files)}
			/>
		</div>
	)
}

const statusLine = {
	uploading: ['dim', '↑', 'uploading'],
	uploaded: ['good', '✓', ''],
	reused: ['dim', '↺', 'unchanged'],
} as const

function UploadLog({ state }: { state: UploadState }) {
	return (
		<div role="log" aria-live="polite" className="terminal mx-auto mt-6 max-w-3xl p-4 text-[0.8rem] leading-relaxed">
			<div>
				<span className="prompt">$</span> {state.title}
			</div>
			{state.running && <ProgressLines state={state} />}
			{state.outcome && <OutcomeLines outcome={state.outcome} />}
			{state.rollout && <RolloutLine rollout={state.rollout} />}
			{state.error && <div className="fail">✗ {state.error}</div>}
			{state.pdsSizeLimit && (
				<div className="warn">
					! ask your pds host to raise its upload limit (a cloudflare free-tier proxy in front of it can cause this too)
				</div>
			)}
		</div>
	)
}

function ProgressLines({ state }: { state: UploadState }) {
	return (
		<>
			<div>
				<span className="dim">◇</span> {state.status}…
			</div>
			{state.recent.map((file) => {
				const [tone, glyph, note] = statusLine[file.status]
				return (
					<div key={file.name} className="truncate pl-4">
						<span className={tone}>{glyph}</span> {file.name} {note && <span className="dim">{note}</span>}
					</div>
				)
			})}
			{state.recent.length === RECENT_FILES && <div className="dim pl-4">…</div>}
		</>
	)
}

const SHOWN_SKIPPED = 5

function OutcomeLines({ outcome }: { outcome: UploadOutcome }) {
	const { destination, skipped, skippedCount } = outcome
	return (
		<>
			<div className={outcome.warning ? 'warn' : 'good'}>
				{outcome.warning ? '!' : '✓'} {outcome.manifest ? 'uploaded' : 'done'} · {plural(outcome.fileCount, 'file')}
				{outcome.reusedCount > 0 && ` · ${outcome.reusedCount} unchanged`}
				{destination && (
					<>
						{' → '}
						<a href={`https://${destination}`} target="_blank" rel="noopener noreferrer">
							{destination}
						</a>
					</>
				)}
			</div>
			{outcome.warning && <div className="warn pl-4">{outcome.warning}</div>}
			{skipped.slice(0, SHOWN_SKIPPED).map((file) => (
				<div key={file.name} className="dim pl-4">
					skipped {file.name} · {file.reason}
				</div>
			))}
			{skippedCount > SHOWN_SKIPPED && <div className="dim pl-4">…and {skippedCount - SHOWN_SKIPPED} more skipped</div>}
		</>
	)
}

const rolloutTone = {
	waiting: ['dim', '◇'],
	processing: ['dim', '◇'],
	propagating: ['dim', '◇'],
	live: ['good', '✓'],
	superseded: ['warn', '!'],
	unconfirmed: ['warn', '!'],
	rejected: ['fail', '✗'],
} as const

/** What wisp is doing with the uploaded deploy. The upload has already succeeded, and no line here takes that back. */
function RolloutLine({ rollout }: { rollout: Rollout }) {
	const [tone, glyph] = rolloutTone[rollout.status]
	return (
		<div>
			<span className={tone}>{glyph}</span> {rolloutText(rollout)}
		</div>
	)
}
