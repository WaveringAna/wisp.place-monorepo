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
const id = 'place.wisp.v2.account.getStatus'

export type QueryParams = {}
export type InputSchema = undefined

export interface OutputSchema {
  did: string
  supporter: boolean
  limits: Limits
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
  error?: 'AuthenticationRequired'
}

export type HandlerOutput = HandlerError | HandlerSuccess

export interface Limits {
  $type?: 'place.wisp.v2.account.getStatus#limits'
  /** Largest total size of one site, in bytes. */
  siteBytes: number
  /** Largest single file, in bytes. */
  fileBytes: number
  /** Most files in one site. */
  fileCount: number
  /** Largest total size of one private site, in bytes. */
  privateSiteBytes: number
  /** Most files in one private site. */
  privateSiteFileCount: number
  /** Most wisp subdomains the account may hold. Absent when there is no limit. */
  wispSubdomains?: number
}

const hashLimits = 'limits'

export function isLimits<V>(v: V) {
  return is$typed(v, id, hashLimits)
}

export function validateLimits<V>(v: V) {
  return validate<Limits & V>(v, id, hashLimits)
}
