import { type FormEvent, type ReactNode, useId, useState } from 'react'
import type { Account } from '../accounts/types'
import { errorText } from '../api/errors'
import { useDomains } from '../data/domains'
import { keys, useAction } from '../data/query'
import { type SiteConfigChange, saveSiteConfig, useSiteSettings } from '../data/site-config'
import { addressSuffix, type CustomDomain, defaultClaim, siteAddressUnder, type WispDomain } from '../model/domains'
import {
	addressChange,
	domainChoices,
	domainMappingChanges,
	fromSettingsDraft,
	mappedDomains,
	type RoutingMode,
	type SettingsDraft,
	type SiteSettings,
	toSettingsDraft,
} from '../model/site-config'
import type { PublicSite } from '../model/sites'
import { useAccountOf, useConfig, useServices } from '../services'
import { Button, Dialog, Notice, SkeletonRows, Tag, TextField, Toggle } from '../ui'

interface SiteConfigDialogProps {
	site: PublicSite | null
	onClose: () => void
	onDelete: (site: PublicSite) => void
}

/** Where a site is served and how: its address, its domains, its routing. All of it belongs to the site's own account. */
export function SiteConfigDialog({ site, onClose, onDelete }: SiteConfigDialogProps) {
	const formId = useId()
	const { clients } = useServices()
	const accountOf = useAccountOf()
	const account = site ? accountOf(site.did) : undefined
	const save = useAction(
		(change: SiteConfigChange & { did: Account['did'] }) => saveSiteConfig(clients(change.did), change),
		{
			invalidates: ({ did, rkey }) => [keys.sites(did), keys.domains(did), keys.siteSettings(did, rkey)],
			success: (_, change) => `saved ${change.rkey}`,
			failure: 'could not save settings',
		},
	)

	return (
		<Dialog
			open={site !== null}
			onClose={onClose}
			title={`configure ${site?.name ?? ''}`}
			footer={
				site && (
					<>
						<Button variant="danger" onClick={() => onDelete(site)}>
							delete site
						</Button>
						<Button variant="ghost" className="ml-auto" onClick={onClose}>
							cancel
						</Button>
						<Button variant="primary" type="submit" form={formId} busy={save.isPending}>
							save
						</Button>
					</>
				)
			}
		>
			{site && account && (
				<SettingsLoader
					site={site}
					account={account}
					formId={formId}
					onSubmit={(change) => save.mutate({ ...change, did: site.did }, { onSuccess: onClose })}
				/>
			)}
		</Dialog>
	)
}

interface SettingsFormProps {
	site: PublicSite
	account: Account
	formId: string
	onSubmit: (change: SiteConfigChange) => void
}

function SettingsLoader(props: SettingsFormProps) {
	const settings = useSiteSettings(props.account, props.site.rkey)
	const domains = useDomains([props.account])
	const owned = domains.rows[0]
	const failure = settings.error ?? domains.failed[0]?.error
	if (failure) return <Notice tone="bad">could not load settings: {errorText(failure)}</Notice>
	if (!settings.data || !owned) return <SkeletonRows count={4} />
	return <SettingsForm {...props} settings={settings.data} wisp={owned.wisp} custom={owned.custom} />
}

const ROUTING: { mode: RoutingMode; label: string }[] = [
	{ mode: 'default', label: 'default' },
	{ mode: 'spa', label: 'spa' },
	{ mode: 'directory', label: 'directory listing' },
	{ mode: 'custom404', label: 'custom 404' },
]

const Group = ({ legend, children }: { legend: string; children: ReactNode }) => (
	<fieldset className="mb-6 space-y-2">
		<legend className="mb-2 font-bold">
			<span className="text-rose" aria-hidden="true">
				##{' '}
			</span>
			{legend}
		</legend>
		{children}
	</fieldset>
)

function SettingsForm({
	site,
	formId,
	onSubmit,
	settings,
	wisp,
	custom,
}: SettingsFormProps & { settings: SiteSettings; wisp: WispDomain[]; custom: CustomDomain[] }) {
	const { baseHost, sitesHost } = useConfig()
	const current = mappedDomains(site.rkey, wisp, custom)
	// The subdomains this site's name fits under. A name that cannot be a host label fits under none.
	const homes = wisp.filter((claim) => siteAddressUnder(site.rkey, claim.domain, { baseHost, sitesHost }) !== null)
	const [selected, setSelected] = useState<ReadonlySet<string>>(current)
	// A site the list has not given an address yet lives at the default, so that is what it starts on.
	const accountDefault = defaultClaim(wisp)?.domain
	const currentAddress = site.address ?? (accountDefault ? { domain: accountDefault, pinned: false } : undefined)
	const [address, setAddress] = useState(currentAddress?.domain ?? null)
	const [draft, setDraft] = useState(() => toSettingsDraft(settings))
	const patch = (change: Partial<SettingsDraft>) => setDraft((previous) => ({ ...previous, ...change }))
	const choices = domainChoices(site.rkey, wisp, custom)

	const toggleDomain = (domain: string, on: boolean) =>
		setSelected((previous) => {
			const next = new Set(previous)
			if (on) next.add(domain)
			else next.delete(domain)
			return next
		})

	const submit = (event: FormEvent) => {
		event.preventDefault()
		onSubmit({
			rkey: site.rkey,
			...domainMappingChanges(current, selected),
			settings: fromSettingsDraft(draft, settings),
			address:
				currentAddress && accountDefault && address
					? addressChange(currentAddress, address, accountDefault)
					: undefined,
		})
	}

	return (
		<form id={formId} onSubmit={submit}>
			{homes.length > 1 && (
				<Group legend="address">
					{homes.map((claim) => (
						<Toggle
							key={claim.domain}
							type="radio"
							name="address"
							className="flex"
							checked={address === claim.domain}
							onChange={() => setAddress(claim.domain)}
							label={
								<span className="inline-flex flex-wrap items-center gap-2">
									{site.rkey}
									{addressSuffix(claim.domain, sitesHost)}
									{claim.sitesDefault && <Tag tone="pink">default</Tag>}
								</span>
							}
						/>
					))}
				</Group>
			)}

			<Group legend="domains">
				{choices.length === 0 && (
					<p className="text-ink-soft">no domains yet, claim a wisp.place subdomain or verify a custom one first</p>
				)}
				{choices.map((choice) => (
					<Toggle
						key={choice.domain}
						className="flex"
						checked={selected.has(choice.domain)}
						onChange={(event) => toggleDomain(choice.domain, event.target.checked)}
						label={
							<span className="inline-flex flex-wrap items-center gap-2">
								{choice.domain}
								<Tag tone={choice.kind === 'custom' ? 'mint' : undefined}>{choice.kind}</Tag>
								{choice.elsewhere && <span className="text-xs text-ink-soft">now → {choice.elsewhere}</span>}
							</span>
						}
					/>
				))}
			</Group>

			<Group legend="routing">
				{ROUTING.map(({ mode, label }) => (
					<div key={mode}>
						<Toggle
							type="radio"
							name="routing"
							className="flex"
							checked={draft.routing === mode}
							onChange={() => patch({ routing: mode })}
							label={label}
						/>
						{mode === 'spa' && draft.routing === 'spa' && (
							<TextField
								label="spa file"
								className="ml-9 mt-1 max-w-xs"
								value={draft.spaFile}
								onChange={(event) => patch({ spaFile: event.target.value })}
							/>
						)}
						{mode === 'custom404' && draft.routing === 'custom404' && (
							<TextField
								label="404 file"
								className="ml-9 mt-1 max-w-xs"
								value={draft.notFoundFile}
								onChange={(event) => patch({ notFoundFile: event.target.value })}
							/>
						)}
					</div>
				))}
			</Group>

			<Group legend="serving">
				<TextField
					label="default html to serve"
					value={draft.indexFiles}
					onChange={(event) => patch({ indexFiles: event.target.value })}
					disabled={draft.routing === 'spa'}
					spellCheck={false}
				/>
				<Toggle
					className="flex pt-2"
					checked={draft.cleanUrls}
					onChange={(event) => patch({ cleanUrls: event.target.checked })}
					label="clean urls"
					hint="/about serves /about.html or /about/index.html"
				/>
				<Toggle
					className="flex"
					checked={draft.cors}
					onChange={(event) => patch({ cors: event.target.checked })}
					label="cors"
					hint="let other origins fetch from this site"
				/>
				{draft.cors && (
					<TextField
						label="allowed origin"
						hint="* for any origin, or one like https://example.com"
						className="ml-9 max-w-sm"
						value={draft.corsOrigin}
						onChange={(event) => patch({ corsOrigin: event.target.value })}
					/>
				)}
			</Group>
		</form>
	)
}
