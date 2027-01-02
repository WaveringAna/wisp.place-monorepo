import { type QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { type ReactNode, useEffect, useEffectEvent, useId, useRef, useState } from 'react'
import { canScopeTo, nextScope, type Scope, setScope } from './accounts/scope'
import type { Account } from './accounts/types'
import { ConfirmHost } from './confirm'
import { useAccountStatuses } from './data/account'
import { useAction } from './data/query'
import { DonateDialog } from './donate'
import { type TabIcon, TabMark } from './icons'
import { isTypingTarget } from './keys'
import { type Services, ServicesProvider, useScope, useServices } from './services'
import { noticeStore, useStore } from './store'
import { useTheme } from './theme'
import { Button, cx, ExternalLink, Kbd, Tag } from './ui'
import { AccountsView, ExpiredAccounts } from './views/accounts'
import { CliView } from './views/cli'
import { DomainsView } from './views/domains'
import { SitesView, useSitesFilter } from './views/sites'
import { SubdomainCallout } from './views/subdomain-callout'
import { UploadView } from './views/upload'
import { WebhooksView } from './views/webhooks'

type Hint = readonly [keys: string, action: string]

const MOVE: Hint = ['j k', 'move']
/** Shown only while a second account is signed in: with one there is nowhere to send anything. */
const TO_ACCOUNT: Hint = ['t', 'to account']
/** Shown only while the site list is long enough to have a filter. */
const FILTER: Hint = ['/', 'filter']
/** Shown only while there is more than one account to choose between. */
const SHOW_ONLY: Hint = ['⏎', 'show only']

const TABS = [
	{
		id: 'sites',
		hints: [MOVE, ['⏎', 'expand'], FILTER, ['o', 'open'], ['c', 'configure'], TO_ACCOUNT, ['d', 'delete']],
	},
	{
		id: 'domains',
		hints: [
			MOVE,
			['⏎', 'visit · dns'],
			['o', 'open'],
			['m', 'make default'],
			['v', 'verify'],
			TO_ACCOUNT,
			['d', 'remove'],
		],
	},
	{ id: 'upload', hints: [['tab', 'next field']] },
	{ id: 'webhooks', hints: [MOVE, ['⏎', 'expand'], ['n', 'new'], ['r', 'rotate'], ['d', 'delete']] },
	{ id: 'cli', label: 'cli & ci', hints: [MOVE, ['⏎', 'set up'], ['tab', 'next field']] },
	{ id: 'accounts', hints: [MOVE, SHOW_ONLY, ['s', 'sign in'], ['d', 'sign out']] },
] as const satisfies readonly { id: string; label?: string; hints: readonly Hint[] }[]

type TabId = (typeof TABS)[number]['id']

/** Number keys jump straight to a tab; ← and → step through them, wrapping at either end. */
const tabForKey = (key: string, current: number): number | null => {
	if (/^[1-9]$/.test(key)) return Number(key) - 1
	if (key === 'ArrowLeft') return (current - 1 + TABS.length) % TABS.length
	if (key === 'ArrowRight') return (current + 1) % TABS.length
	return null
}

/**
 * Each list keeps its cursor row in the tab order, so focusing that row puts the cursor back where it was.
 * The pane only scrolls if the row is out of view, so a restored scroll position survives.
 */
const focusCurrentRow = (panel: HTMLElement | null | undefined) => {
	const row = panel?.querySelector<HTMLElement>('[data-row][tabindex="0"]')
	row?.focus({ preventScroll: true })
	row?.scrollIntoView({ block: 'nearest' })
}

const tabFromHash = (): TabId => TABS.find((tab) => `#${tab.id}` === window.location.hash)?.id ?? 'sites'

const panelFor = (tab: TabId, select: (tab: TabId) => void): ReactNode => {
	switch (tab) {
		case 'sites':
			return (
				<>
					<SubdomainCallout onDomains={() => select('domains')} />
					<SitesView onDeploy={() => select('upload')} />
				</>
			)
		case 'domains':
			return <DomainsView />
		case 'upload':
			return <UploadView />
		case 'webhooks':
			return <WebhooksView />
		case 'cli':
			return <CliView />
		case 'accounts':
			return <AccountsView />
	}
}

export function App({ services, queryClient }: { services: Services; queryClient: QueryClient }) {
	return (
		<ServicesProvider services={services}>
			<QueryClientProvider client={queryClient}>
				<Dashboard />
			</QueryClientProvider>
		</ServicesProvider>
	)
}

function Dashboard() {
	const { sessions } = useServices()
	const ready = useStore(sessions.ready)
	const { accounts, scope, several } = useScope()
	const [tab, setTab] = useState<TabId>(tabFromHash)
	const panels = useRef<Partial<Record<TabId, HTMLElement | null>>>({})
	const signedOut = ready && accounts.length === 0

	useEffect(() => {
		if (signedOut) window.location.replace('/')
	}, [signedOut])

	const body = useRef<HTMLElement>(null)
	// The panels share one scrolling body, so each tab's position is saved on the way out and restored on the way back.
	const scrollFor = useRef<Partial<Record<TabId, number>>>({})

	const select = (next: TabId) => {
		scrollFor.current[tab] = body.current?.scrollTop ?? 0
		setTab(next)
		window.history.replaceState(null, '', `#${next}`)
	}

	// Another account's list is another list: it starts at its top, in every tab.
	const listed = useRef(scope)
	useEffect(() => {
		if (listed.current === scope) return
		listed.current = scope
		scrollFor.current = {}
		body.current?.scrollTo({ top: 0 })
	}, [scope])

	// Set when a key switches tabs from inside a list: the new panel's cursor takes focus once it is visible.
	const returnToRow = useRef(false)

	useEffect(() => {
		body.current?.scrollTo({ top: scrollFor.current[tab] ?? 0 })
		if (!returnToRow.current) return
		returnToRow.current = false
		focusCurrentRow(panels.current[tab])
	}, [tab])

	const onGlobalKey = useEffectEvent((event: KeyboardEvent) => {
		if (event.defaultPrevented || event.altKey || event.ctrlKey || event.metaKey) return
		if (isTypingTarget(event.target) || document.querySelector('dialog[open]')) return

		const target = tabForKey(
			event.key,
			TABS.findIndex((entry) => entry.id === tab),
		)
		const next = target === null ? undefined : TABS[target]
		if (next) {
			event.preventDefault()
			const onTab = event.target instanceof HTMLElement && event.target.role === 'tab'
			returnToRow.current = !onTab
			select(next.id)
			if (onTab) document.getElementById(`tab-${next.id}`)?.focus()
			return
		}

		// `a` steps the whole pane through the accounts: everyone, then each one, then everyone again.
		if (event.key === 'a' && several) {
			event.preventDefault()
			setScope(nextScope(scope, accounts))
			return
		}

		// Section actions like "+ new" carry data-hotkey and answer from anywhere in their panel; a field takes the caret.
		const hotkey = panels.current[tab]?.querySelector<HTMLElement>(`[data-hotkey="${CSS.escape(event.key)}"]`)
		if (hotkey) {
			event.preventDefault()
			if (hotkey instanceof HTMLInputElement) hotkey.select()
			else hotkey.click()
			return
		}

		// Nothing in the panel focused yet (page or tab strip): j/k drop back onto the list's cursor.
		const outsidePanel =
			document.activeElement === document.body || (event.target instanceof HTMLElement && event.target.role === 'tab')
		if (outsidePanel && ['j', 'k', 'ArrowDown', 'ArrowUp'].includes(event.key)) {
			event.preventDefault()
			focusCurrentRow(panels.current[tab])
		}
	})

	useEffect(() => {
		const listener = (event: KeyboardEvent) => onGlobalKey(event)
		window.addEventListener('keydown', listener)
		return () => window.removeEventListener('keydown', listener)
	}, [])

	const canFilter = useSitesFilter()
	const canMove = accounts.filter((account) => account.status === 'ready').length > 1
	const offered = new Map<Hint, boolean>([
		[TO_ACCOUNT, canMove],
		[FILTER, canFilter],
		[SHOW_ONLY, several],
	])
	const hints = (TABS.find((entry) => entry.id === tab)?.hints ?? []).filter((hint) => offered.get(hint) ?? true)

	return (
		// The page itself never scrolls: header, key hints, tabs and footer stay put and only the pane's body scrolls.
		<div className="flex h-dvh flex-col overflow-hidden">
			<Header onDeploy={() => select('upload')} />
			<div className="mx-auto flex min-h-0 w-full max-w-6xl flex-1 flex-col sm:px-6 sm:pt-4 sm:pb-5">
				<KeyHints hints={hints} several={several} />
				{/* One terminal pane: the tabs are its title strip, the rows live inside. The fairy holds its left edge. */}
				<div className="flex min-h-0 flex-1 flex-col overflow-hidden bg-pane sm:rounded-xl sm:border-2 sm:border-rail">
					{/* On a phone the tabs are the bar under the thumb instead (PhoneTabs). */}
					<div
						role="tablist"
						aria-label="dashboard"
						className="grid grid-cols-6 gap-1.5 border-b-2 border-rail bg-paper-2 px-4 py-2 max-sm:hidden"
					>
						{TABS.map((entry, index) => (
							<button
								key={entry.id}
								type="button"
								role="tab"
								id={`tab-${entry.id}`}
								aria-selected={tab === entry.id}
								aria-controls={`panel-${entry.id}`}
								tabIndex={tab === entry.id ? 0 : -1}
								onClick={() => select(entry.id)}
								className={cx(
									'whitespace-nowrap rounded-full border-2 px-3.5 py-0.5 text-center text-sm transition-colors',
									tab === entry.id
										? 'border-line bg-pink font-bold text-on-pastel shadow-[2px_2px_0_var(--shadow)]'
										: 'border-transparent text-ink-soft hover:text-ink',
								)}
							>
								<span className={cx('mr-1.5', tab === entry.id ? 'opacity-70' : 'text-ink-faint')}>{index + 1}</span>
								{'label' in entry ? entry.label : entry.id}
							</button>
						))}
					</div>
					{/* The padding is on the inside: a scroller's own padding would hold a sticky header row away from its top edge. */}
					<main ref={body} className="pane-body min-h-0 flex-1 overflow-y-auto">
						<div className="px-3 py-4 sm:px-6 sm:py-6">
							{tab !== 'accounts' && <ExpiredAccounts onAccounts={() => select('accounts')} />}
							{TABS.map((entry) => (
								<section
									key={entry.id}
									ref={(element) => {
										panels.current[entry.id] = element
									}}
									role="tabpanel"
									id={`panel-${entry.id}`}
									aria-labelledby={`tab-${entry.id}`}
									hidden={tab !== entry.id}
								>
									{panelFor(entry.id, select)}
								</section>
							))}
							<FooterLinks className="mt-8 flex flex-wrap gap-x-4 gap-y-1 text-xs text-ink-soft sm:hidden" />
						</div>
					</main>
				</div>
			</div>
			<PhoneTabs tab={tab} onSelect={select} />
			<Footer />
			<ConfirmHost />
			<DonateDialog ready={ready && accounts.length > 0} />
		</div>
	)
}

function Header({ onDeploy }: { onDeploy: () => void }) {
	const { sessions } = useServices()
	const { accounts, several } = useScope()
	const statuses = useAccountStatuses(accounts)
	const { isDark, toggle } = useTheme()
	const only = several ? undefined : accounts[0]
	const supporters = new Set([...statuses].flatMap(([did, status]) => (status.supporter ? [did] : [])))
	const signOut = useAction((account: Account) => sessions.signOut(account.did), { failure: 'could not sign out' })

	return (
		<header className="border-b-2 border-dashed border-rule">
			<div className="mx-auto flex max-w-6xl flex-wrap items-center gap-x-4 gap-y-2 px-3 py-3 sm:flex-nowrap sm:px-6">
				<a
					href="/home"
					className="group flex shrink-0 items-center gap-2 font-display text-xl font-bold text-ink hover:no-underline"
				>
					<img
						src="/fairy.webp"
						alt=""
						width={21}
						height={32}
						className="transition-transform duration-300 group-hover:-translate-y-0.5 group-hover:-rotate-12"
					/>
					wisp.place
				</a>
				<span className="shrink-0 text-ink-soft max-sm:hidden">/ dashboard</span>
				<div className="ml-auto flex min-w-0 items-center gap-3">
					{several && <ScopeSwitch supporters={supporters} className="max-sm:hidden" />}
					{only && (
						<ExternalLink href={`https://bsky.app/profile/${only.did}`} className="text-ink-soft max-sm:hidden">
							@{only.handle}
						</ExternalLink>
					)}
					{!several && !only && <span className="skeleton h-4 w-28" />}
					{only && statuses.get(only.did)?.supporter && (
						<span className="max-sm:hidden">
							<Tag tone="butter">supporter ♡</Tag>
						</span>
					)}
					<button
						type="button"
						onClick={toggle}
						aria-label={`switch to the ${isDark ? 'light' : 'dark'} theme`}
						className="grid size-8 shrink-0 place-items-center rounded-full border-2 border-line bg-card text-ink shadow-[2px_2px_0_var(--shadow)] transition-transform hover:rotate-12"
					>
						{isDark ? '☀' : '☾'}
					</button>
					{only && (
						<Button
							variant="ghost"
							className="max-sm:hidden"
							busy={signOut.isPending}
							onClick={() => signOut.mutate(only)}
						>
							sign out
						</Button>
					)}
					{/* A phone has no upload tab in its bar: deploying is the one thing always within reach up here. */}
					<Button variant="primary" className="sm:hidden" onClick={onDeploy}>
						+ deploy
					</Button>
				</div>
			</div>
			{several && (
				<div className="px-3 pb-2.5 sm:hidden">
					<ScopeSwitch supporters={supporters} />
				</div>
			)}
		</header>
	)
}

/**
 * Whose sites and domains the pane lists. It sits where the one handle used to: with a second
 * account signed in, "who" becomes a choice, and `all` is the answer most of the time. However
 * many accounts there are it stays one line: handles are cut to a length and the strip scrolls.
 */
function ScopeSwitch({ supporters, className }: { supporters: ReadonlySet<string>; className?: string }) {
	const { accounts, scope } = useScope()
	const name = useId()
	const strip = useRef<HTMLFieldSetElement>(null)

	// The `a` key can step to an account that has scrolled off the end of the strip.
	useEffect(() => {
		const chosen = strip.current?.querySelector(`input[value="${CSS.escape(scope)}"]`)
		chosen?.parentElement?.scrollIntoView({ block: 'nearest', inline: 'nearest' })
	}, [scope])

	const option = (value: Scope, label: ReactNode, disabled = false) => (
		<label key={value}>
			<input
				type="radio"
				name={name}
				value={value}
				checked={scope === value}
				disabled={disabled}
				onChange={() => setScope(value)}
			/>
			{label}
		</label>
	)

	return (
		<fieldset ref={strip} className={cx('segmented scope-switch', className)}>
			<legend className="sr-only">show the sites and domains of</legend>
			{option('all', 'all')}
			{accounts.map((account) =>
				option(
					account.did,
					<>
						<span className="handle">@{account.handle}</span>
						{supporters.has(account.did) && <span title="supporter">♡</span>}
						{account.status === 'expired' && (
							<span className="font-bold text-warn" title="signed out">
								!
							</span>
						)}
					</>,
					!canScopeTo(account),
				),
			)}
		</fieldset>
	)
}

const FOOTER_LINKS = [
	{ label: 'docs', href: 'https://docs.wisp.place' },
	{ label: 'status', href: 'https://status.wisp.place' },
	{ label: 'acceptable use', href: '/acceptable-use' },
	{ label: 'privacy', href: '/privacy' },
	{ label: 'report a site', href: '/report' },
	{ label: 'contact@wisp.place', href: 'mailto:contact@wisp.place' },
	{ label: 'legal@wisp.place', href: 'mailto:legal@wisp.place' },
] as const

/** The fairy sits on the footer's rail in the left gutter, one hand over the pane's edge. */
const Mascot = () => (
	<span className="mascot" aria-hidden="true">
		<img src="/corner.png" alt="" decoding="async" />
	</span>
)

const FooterLinks = ({ className }: { className: string }) => (
	<div className={className}>
		<span>built with ♡ by @nekomimi.pet</span>
		{FOOTER_LINKS.map((link) => (
			<a key={link.href} href={link.href} className="text-ink-soft hover:text-rose">
				{link.label}
			</a>
		))}
	</div>
)

/** The bottom bar: its top edge is the rail the fairy sits on. A phone has its tab bar there, and these links end the list instead. */
const Footer = () => (
	<footer className="border-t-2 border-rail bg-paper-2 max-sm:hidden">
		<div className="relative mx-auto max-w-6xl">
			<Mascot />
			<FooterLinks className="flex flex-wrap gap-x-5 gap-y-1 px-6 py-3 text-xs text-ink-soft" />
		</div>
	</footer>
)

const PHONE_TABS: readonly { id: TabId; label: string; icon: TabIcon }[] = [
	{ id: 'sites', label: 'sites', icon: 'sites' },
	{ id: 'domains', label: 'domains', icon: 'domains' },
	{ id: 'webhooks', label: 'webhooks', icon: 'webhooks' },
	{ id: 'cli', label: 'cli & ci', icon: 'cli' },
	{ id: 'accounts', label: 'accounts', icon: 'accounts' },
]

/** The tabs on a phone, under the thumb. Upload is the deploy button in the top bar rather than a sixth mark here. */
const PhoneTabs = ({ tab, onSelect }: { tab: TabId; onSelect: (tab: TabId) => void }) => (
	<nav aria-label="dashboard" className="phone-tabs sm:hidden">
		{PHONE_TABS.map((entry) => (
			<button
				key={entry.id}
				type="button"
				aria-current={tab === entry.id ? 'page' : undefined}
				onClick={() => onSelect(entry.id)}
			>
				<span className="mark">
					<TabMark name={entry.icon} />
				</span>
				{entry.label}
			</button>
		))}
	</nav>
)

/** Shortcuts for the visible tab above the pane, with the latest status on the right. */
function KeyHints({ hints, several }: { hints: readonly Hint[]; several: boolean }) {
	const notice = useStore(noticeStore)
	return (
		<div className="flex items-center gap-4 text-xs sm:min-h-7 sm:pb-3">
			{/* One line, always: a status message takes its room from the end of the hints rather than pushing the pane down. */}
			<span className="flex min-w-0 flex-1 gap-x-4 overflow-hidden whitespace-nowrap text-ink-soft max-md:hidden">
				<span>
					<Kbd>1–{TABS.length}</Kbd> tabs
				</span>
				{several && (
					<span>
						<Kbd>a</Kbd> account
					</span>
				)}
				{hints.map(([keys, action]) => (
					<span key={action}>
						<Kbd>{keys}</Kbd> {action}
					</span>
				))}
			</span>
			<output aria-live="polite" className="status-line ml-auto max-w-[60%] shrink-0 truncate max-md:max-w-full">
				{notice && (
					<span key={notice.id} className={notice.tone === 'ok' ? 'text-ok' : 'text-bad'}>
						{notice.tone === 'ok' ? '✓' : '✗'} {notice.text}
					</span>
				)}
			</output>
		</div>
	)
}
