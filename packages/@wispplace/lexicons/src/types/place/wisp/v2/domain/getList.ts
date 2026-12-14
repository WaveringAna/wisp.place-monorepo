/**
 * GENERATED CODE - DO NOT MODIFY
 */
import { type ValidationResult, BlobRef } from '@atproto/lexicon'
import { CID } from 'multiformats/cid'
import { validate as _validate } from '../../../../../lexicons.js'
import {
  type $Typed,
  is$typed as _is$typed,
  type OmitKey,
} from '../../../../../util.js'

const is$typed = _is$typed,
  validate = _validate
const id = 'place.wisp.v2.domain.getList'

export type QueryParams = {
  /** Read the primary database instead of a replica, for a client waiting to see its own change. */
  fresh?: boolean
}
export type InputSchema = undefined

export interface OutputSchema {
  /** Domains owned by the caller DID. */
  domains: DomainSummary[]
}

export type HandlerInput = void

export interface HandlerSuccess {
  encoding: 'application/json'
  body: OutputSchema
  headers?: { [key: string]: string }
}

export interface HandlerError {
  status: number
  message?: string
  error?: 'AuthenticationRequired' | 'InvalidRequest'
}

export type HandlerOutput = HandlerError | HandlerSuccess

/** Summary of a claimed domain for list views. */
export interface DomainSummary {
  $type?: 'place.wisp.v2.domain.getList#domainSummary'
  domain: string
  kind: 'wisp' | 'custom'
  status: 'pendingVerification' | 'verified'
  verified: boolean
  siteRkey?: string
  lastCheckedAt?: string
  /** Wisp subdomains only: whether this is the default address for the caller's sites. */
  sitesDefault?: boolean
  /** Wisp subdomains only: the host its site addresses are under, such as sites.wisp.place for my-blog--bunny.sites.wisp.place. */
  sitesHost?: string
  /** Custom domains only: identifier used to construct the DNS challenge targets. */
  challengeId?: string
  /** Custom domains only: TXT hostname to set for ownership proof. */
  txtName?: string
  /** Custom domains only: TXT value to set for ownership proof. */
  txtValue?: string
  /** Custom domains only: advisory CNAME target. */
  cnameTarget?: string
  /** Custom domains only: when the domain was claimed. */
  createdAt?: string
  /** Custom domains only: the warning stored by the last DNS check, such as extra TXT records. */
  warning?: string
}

const hashDomainSummary = 'domainSummary'

export function isDomainSummary<V>(v: V) {
  return is$typed(v, id, hashDomainSummary)
}

export function validateDomainSummary<V>(v: V) {
  return validate<DomainSummary & V>(v, id, hashDomainSummary)
}
