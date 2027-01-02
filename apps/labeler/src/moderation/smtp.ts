import { connect as connectTls } from 'node:tls'

/**
 * One mail over SMTP with TLS from the first byte (port 465). It says at which point a try failed,
 * because that decides whether trying again could deliver the mail twice.
 */

export type SmtpConfig = {
	host: string
	port: number
	user: string
	password: string
	/** A CA to trust instead of the public ones, for tests. */
	ca?: string
}

/** `message` is headers and body with any newlines; addresses are ours and never a reporter's. */
export type Mail = { from: string; to: string; message: string }

/** The server did not take the mail. */
export class MailRefused extends Error {}
/** The whole mail was sent, and then no answer came: it may have been delivered. */
export class MailUnsure extends Error {}

const TIMEOUT_MS = 30_000
const MAX_REPLY_BYTES = 64 * 1024

type Reply = { code: number; text: string }

function open(config: SmtpConfig, timeoutMs: number) {
	const socket = connectTls({
		host: config.host,
		port: config.port,
		servername: config.host,
		...(config.ca ? { ca: config.ca } : {}),
	})
	socket.setEncoding('utf8')
	let buffered = ''
	let failure: Error | null = null
	let wake = () => {}
	const fail = (error: Error) => {
		failure ??= error
		wake()
	}
	socket.on('data', (chunk: string) => {
		buffered += chunk
		if (buffered.length > MAX_REPLY_BYTES) fail(new Error('the answer is too long'))
		wake()
	})
	socket.on('error', fail)
	socket.on('close', () => fail(new Error('the connection closed')))

	/** One reply; `250-…` lines continue it and `250 …` ends it. */
	async function reply(): Promise<Reply> {
		const timer = setTimeout(() => fail(new Error('no answer in time')), timeoutMs)
		try {
			for (;;) {
				const end = /^(\d{3})(?: .*)?\r?\n/m.exec(buffered)
				if (end) {
					buffered = buffered.slice(end.index + end[0].length)
					return { code: Number(end[1]), text: end[0].trim() }
				}
				if (failure) throw failure
				await new Promise<void>((resolve) => {
					wake = resolve
				})
			}
		} finally {
			clearTimeout(timer)
		}
	}

	return {
		reply,
		send: (text: string) => void socket.write(text),
		/** Sends a command and wants one of the replies the protocol allows; `name` stands for it in errors. */
		async command(name: string, line: string, ...wanted: number[]): Promise<void> {
			socket.write(`${line}\r\n`)
			const { code, text } = await reply()
			if (!wanted.includes(code)) throw new Error(`${name}: ${text.slice(0, 200)}`)
		},
		/** Says goodbye after a mail that was taken; its answer does not matter. */
		quit: () => void socket.setTimeout(timeoutMs, () => socket.destroy()).end('QUIT\r\n'),
		close: () => void socket.destroy(),
	}
}

/** CRLF everywhere, and a line that starts with a dot gets a second one, so none can end the mail early. */
const wire = (message: string) => message.replace(/\r\n?|\n/g, '\r\n').replace(/^\./gm, '..')

/**
 * Sends one mail. `commit` runs right before the point where the server may take it, and answering
 * false calls it off. Throws {@link MailRefused} when it was not taken, {@link MailUnsure} when
 * nobody can know. Returns false when called off.
 */
export async function sendMail(
	config: SmtpConfig,
	mail: Mail,
	commit: () => Promise<boolean>,
	timeoutMs = TIMEOUT_MS,
): Promise<boolean> {
	const session = open(config, timeoutMs)
	let handedOver = false
	try {
		const greeting = await session.reply()
		if (greeting.code !== 220) throw new Error(`greeting: ${greeting.text.slice(0, 200)}`)
		await session.command('EHLO', 'EHLO wisp.place', 250)
		const credentials = Buffer.from(`\0${config.user}\0${config.password}`).toString('base64')
		await session.command('AUTH', `AUTH PLAIN ${credentials}`, 235)
		await session.command('MAIL FROM', `MAIL FROM:<${mail.from}>`, 250)
		await session.command('RCPT TO', `RCPT TO:<${mail.to}>`, 250, 251)
		await session.command('DATA', 'DATA', 354)
		session.send(wire(mail.message))
		if (!(await commit())) {
			session.close()
			return false
		}
		handedOver = true
		session.send('\r\n.\r\n')
		const { code, text } = await session.reply()
		if (code !== 250) throw new MailRefused(`mail: ${text.slice(0, 200)}`)
		session.quit()
		return true
	} catch (error) {
		session.close()
		if (error instanceof MailRefused) throw error
		const reason = error instanceof Error ? error.message : 'unknown'
		throw handedOver ? new MailUnsure(reason) : new MailRefused(reason)
	}
}
