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
import type * as PlaceWispV2TransferDefs from './defs.js'

const is$typed = _is$typed,
  validate = _validate
const id = 'place.wisp.v2.transfer.accept'

export type QueryParams = {}

export interface InputSchema {
  subject:
    | $Typed<PlaceWispV2TransferDefs.DomainSubject>
    | $Typed<PlaceWispV2TransferDefs.PrivateSiteSubject>
  /** Domains only: map the domain to this site of the caller on arrival. */
  siteRkey?: string
}

export interface OutputSchema {
  subject:
    | $Typed<PlaceWispV2TransferDefs.DomainSubject>
    | $Typed<PlaceWispV2TransferDefs.PrivateSiteSubject>
  sender: string
  siteRkey?: string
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
    | 'AuthenticationRequired'
    | 'NotFound'
    | 'DomainLimitReached'
    | 'SiteNotReady'
    | 'OwnershipNotProven'
}

export type HandlerOutput = HandlerError | HandlerSuccess
