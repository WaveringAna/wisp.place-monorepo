import type { Did } from '@atcute/lexicons'
import { type FormEvent, useState } from 'react'
import { confirmAction } from '../confirm'
import { keys, useAction } from '../data/query'
import { createShare, type NewShare, revokeShare, type Share, useShares } from '../data/shares'
import { expiresIn, timeAgo } from '../format'
import { useAccountOf, useServices } from '../services'
import { Button, CopyButton, Notice, Tag, TextField } from '../ui'

const statusTone = { active: 'mint', expired: 'butter', revoked: 'pink' } as const

/** Who a link is only for: by handle when that account is signed in here, else as the link stores it. */
const audienceName = (audience: Did, accountOf: (did: Did) => { handle: string } | undefined) => {
	const handle = accountOf(audience)?.handle
	return handle ? `@${handle}` : audience
}

/** The links that let other people into a private site: made, listed and revoked as the site's owner. */
export function PrivateShares({ did, siteId }: { did: Did; siteId: string }) {
	const { clients, sessions } = useServices()
	const accountOf = useAccountOf()
	const shares = useShares(did, siteId)
	const [created, setCreated] = useState<string | null>(null)
	const touched = () => [keys.shares(did, siteId), keys.sites(did)]

	const create = useAction((share: NewShare) => createShare(clients(did), sessions, share), {
		invalidates: touched,
		failure: 'could not create share link',
	})

	const revoke = useAction((shareId: string) => revokeShare(clients(did), siteId, shareId), {
		invalidates: touched,
		success: 'share link revoked',
		failure: 'could not revoke share link',
	})

	const submit = (event: FormEvent<HTMLFormElement>) => {
		event.preventDefault()
		const form = event.currentTarget
		const data = new FormData(form)
		create.mutate(
			{ siteId, label: String(data.get('label') ?? ''), account: String(data.get('account') ?? '') },
			{
				onSuccess: (url) => {
					setCreated(url)
					form.reset()
				},
			},
		)
	}

	const askRevoke = async (share: Share) => {
		const confirmed = await confirmAction({
			title: `revoke ${share.tokenPrefix}…?`,
			body: 'Anyone holding this link loses access immediately.',
			action: 'revoke',
		})
		if (confirmed) revoke.mutate(share.shareId)
	}

	return (
		<div className="mt-4">
			<h3 className="mb-2 text-xs text-ink-soft">share links</h3>
			{created && (
				<Notice>
					copy it now, it is shown only once: <code className="break-all text-ink">{created}</code>{' '}
					<CopyButton text={created} />
				</Notice>
			)}
			<form onSubmit={submit} className="mb-3 grid gap-2 sm:grid-cols-[1fr_1fr_auto] sm:items-end">
				<TextField label="label" name="label" placeholder="optional" autoComplete="off" />
				<TextField
					label="only for account"
					name="account"
					placeholder="alice.bsky.social (blank = anyone)"
					autoCapitalize="none"
					autoComplete="off"
					spellCheck={false}
				/>
				<Button type="submit" busy={create.isPending}>
					new link
				</Button>
			</form>
			{shares.isSuccess && shares.data.length === 0 && <p className="text-xs text-ink-soft">no share links yet</p>}
			<ul className="space-y-1">
				{shares.data?.map((share) => (
					<li key={share.shareId} className="flex min-h-8 flex-wrap items-center gap-x-3 gap-y-1 text-xs">
						<Tag tone={statusTone[share.status]}>{share.status}</Tag>
						<code>{share.tokenPrefix}…</code>
						{share.label && <span className="text-ink">{share.label}</span>}
						{share.audienceDid && (
							<span className="truncate text-ink-soft">only {audienceName(share.audienceDid, accountOf)}</span>
						)}
						<span className="text-ink-soft">
							{[
								share.status === 'active' && expiresIn(share.expiresAt ?? null),
								share.lastUsedAt && `used ${timeAgo(share.lastUsedAt)}`,
							]
								.filter(Boolean)
								.join(' · ')}
						</span>
						{share.status === 'active' && (
							<Button
								variant="danger"
								className="ml-auto"
								busy={revoke.isPending && revoke.variables === share.shareId}
								onClick={() => askRevoke(share)}
							>
								revoke
							</Button>
						)}
					</li>
				))}
			</ul>
		</div>
	)
}
