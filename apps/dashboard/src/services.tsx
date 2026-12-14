import type { Did } from '@atcute/lexicons'
import type { SiteCodec } from '@wispplace/site-records'
import { createContext, type ReactNode, use } from 'react'
import { actorAmong, actorStore, scopeAmong, scopeStore } from './accounts/scope'
import type { Account, Sessions } from './accounts/types'
import { type AccountClients, clientsFor } from './api/clients'
import type { DashboardConfig } from './config'
import type { NameserverLookup } from './engines/marque'
import { useStore } from './store'

/** Everything a screen needs from outside React: the deployment's config and the signed-in accounts. */
export interface Services {
	config: DashboardConfig
	sessions: Sessions
	/** The account's connections, made once per account and kept. */
	clients: (did: Did) => AccountClients
	/** Compression and hashing for deploys; the page's own run in a worker. */
	codec: SiteCodec
	/** Absent where there is nobody to ask: a marque.at domain is then set up by hand like any other. */
	nameservers?: NameserverLookup
}

export function createServices(parts: Omit<Services, 'clients'>): Services {
	const { config, sessions } = parts
	const made = new Map<Did, AccountClients>()
	return {
		...parts,
		clients: (did) => {
			const existing = made.get(did)
			if (existing) return existing
			const clients = clientsFor(did, sessions.handlerFor(did), config.serviceDid)
			made.set(did, clients)
			return clients
		},
	}
}

const ServicesContext = createContext<Services | null>(null)

export const ServicesProvider = ({ services, children }: { services: Services; children: ReactNode }) => (
	<ServicesContext value={services}>{children}</ServicesContext>
)

export function useServices(): Services {
	const services = use(ServicesContext)
	if (!services) throw new Error('useServices needs a ServicesProvider above it')
	return services
}

export const useConfig = (): DashboardConfig => useServices().config

/** Every account signed in on this browser. */
export const useAccounts = (): readonly Account[] => useStore(useServices().sessions.accounts)

/**
 * Whose things the pane lists. With one account signed in there is nothing to choose and the
 * dashboard looks as it always has; `several` is what turns the account column and pickers on.
 */
export function useScope() {
	const accounts = useAccounts()
	const scope = scopeAmong(useStore(scopeStore), accounts)
	const last = useStore(actorStore)
	return {
		scope,
		accounts,
		/** The accounts whose things are listed. */
		shown: scope === 'all' ? accounts : accounts.filter((account) => account.did === scope),
		/** More than one account is signed in. */
		several: accounts.length > 1,
		/** Listing more than one account's things at once, so rows have to say whose they are. */
		mixed: scope === 'all' && accounts.length > 1,
		/** Who a form acts as until someone picks otherwise. */
		actor: actorAmong(scope, last, accounts),
	}
}

/** Looks an account up by DID, for rows that have to say whose they are. */
export function useAccountOf(): (did: Did) => Account | undefined {
	const accounts = useAccounts()
	return (did) => accounts.find((account) => account.did === did)
}
