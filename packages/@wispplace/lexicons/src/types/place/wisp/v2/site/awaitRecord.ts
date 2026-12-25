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
const id = 'place.wisp.v2.site.awaitRecord'

export type QueryParams = {
  /** The caller's place.wisp.fs record URI, with a DID authority. */
  uri: string
  /** Manifest CID returned by the PDS write. */
  cid: string
  /** Revision from the previous response. Omit for an immediate snapshot. */
  after?: number
}
export type InputSchema = undefined

export interface OutputSchema {
  /** The caller's place.wisp.fs record URI, with a DID authority. */
  uri: string
  /** Manifest CID returned by the PDS write. */
  cid: string
  /** Only live confirms that all configured edges applied the update. */
  status:
    | 'waiting'
    | 'processing'
    | 'propagating'
    | 'live'
    | 'rejected'
    | 'superseded'
    | (string & {})
  /** Opaque change cursor for this URI and CID. */
  revision: number
  filesCompleted?: number
  filesTotal?: number
  pendingEdges?: string[]
  /** Stable reason for rejection, without upstream error text. */
  reason?: string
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
  error?:
    'AuthenticationRequired' | 'InvalidRequest' | 'Overloaded' | 'Unavailable'
}

export type HandlerOutput = HandlerError | HandlerSuccess
