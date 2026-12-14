/**
 * GENERATED CODE - DO NOT MODIFY
 */
import { type ValidationResult, BlobRef } from '@atproto/lexicon'
import { CID } from 'multiformats/cid'
import { validate as _validate } from '../../../../../lexicons'
import {
  type $Typed,
  is$typed as _is$typed,
  type OmitKey,
} from '../../../../../util'

const is$typed = _is$typed,
  validate = _validate
const id = 'place.wisp.v2.domain.setDefault'

export type QueryParams = {}

export interface InputSchema {
  /** A wisp subdomain the caller holds, such as bunny.wisp.place. */
  domain: string
}

export interface OutputSchema {
  domain: string
  /** The host site addresses of the default subdomain are under, such as sites.wisp.place for my-blog--bunny.sites.wisp.place. */
  sitesHost: string
}

export interface HandlerInput {
  encoding: 'application/json'
  body: InputSchema
}

export interface HandlerSuccess {
  encoding: 'application/json'
  body: OutputSchema
  headers?: { [key: string]: string }
}

export interface HandlerError {
  status: number
  message?: string
  error?:
    'AuthenticationRequired' | 'InvalidRequest' | 'InvalidDomain' | 'NotFound'
}

export type HandlerOutput = HandlerError | HandlerSuccess
