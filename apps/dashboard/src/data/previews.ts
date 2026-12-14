import type { Did } from '@atcute/lexicons'
import { type QueryClient, useQueryClient } from '@tanstack/react-query'
import { loadPreviews, type PreviewSetupPorts, type PreviewsView } from '@wispplace/preview-setup'
import type { Account, Sessions } from '../accounts/types'
import type { AccountClients } from '../api/clients'
import { browserPreviewPorts } from '../engines/previews'
import { useConfig, useServices } from '../services'
import { type Across, useAcross } from './across'
import { domainsQuery } from './domains'
import { keys } from './query'

export interface PortsInput {
	client: QueryClient
	clients: AccountClients
	sessions: Pick<Sessions, 'addOns'>
	account: Pick<Account, 'did' | 'pds'>
	baseHost: string
	botUrl: string
}

/** Preview setup for one account, its claims read through the same cache the domains tab fills. */
export const previewPortsFor = ({
	client,
	clients,
	sessions,
	account,
	baseHost,
	botUrl,
}: PortsInput): PreviewSetupPorts =>
	browserPreviewPorts({
		clients,
		pds: account.pds,
		botUrl,
		claims: async () => {
			const suffix = `.${baseHost}`
			const { wisp } = await client.fetchQuery(domainsQuery(clients, baseHost))
			return wisp.flatMap(({ domain }) => (domain.endsWith(suffix) ? [domain.slice(0, -suffix.length)] : []))
		},
		canSetSecrets: async () => (await sessions.addOns(account.did)).includes('ci'),
		fetch: (input, init) => fetch(input, init),
	})

/** The previews one account has set up, with the account they belong to. */
export type AccountPreviews = PreviewsView & { did: Did; account: Account }

/** The ports for an account, for the actions on its rows. */
export function usePreviewPorts(): (account: Account) => PreviewSetupPorts {
	const { clients, sessions } = useServices()
	const { baseHost, previews } = useConfig()
	const client = useQueryClient()
	return (account) =>
		previewPortsFor({ client, clients: clients(account.did), sessions, account, baseHost, botUrl: previews.botUrl })
}

/** Each account's tangled repos and their preview state; nobody is asked while previews are off here. */
export function usePreviews(accounts: readonly Account[]): Across<AccountPreviews> {
	const { previews } = useConfig()
	const portsFor = usePreviewPorts()
	return useAcross(
		previews.host === null ? [] : accounts,
		(account) => ({ queryKey: keys.previews(account.did), queryFn: () => loadPreviews(portsFor(account)) }),
		(view: PreviewsView, account): AccountPreviews[] => [{ ...view, did: account.did, account }],
	)
}
