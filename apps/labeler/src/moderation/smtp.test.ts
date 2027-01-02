import { afterAll, beforeAll, describe, expect, test } from 'bun:test'
import { mkdtemp, readFile, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { createServer, type Server } from 'node:tls'
import { MailRefused, MailUnsure, type SmtpConfig, sendMail } from './smtp'

/** What the fake server answers at each step; `null` closes the connection, `undefined` says nothing. */
type Script = { auth?: string; rcpt?: string; end?: string | null }
type Session = { commands: string[]; mail: string | null }

let directory: string
let key: string
let cert: string
const servers: Server[] = []

beforeAll(async () => {
	directory = await mkdtemp(join(tmpdir(), 'smtp-test-'))
	const made = Bun.spawnSync([
		...'openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 2'.split(' '),
		...'-subj /CN=localhost -addext subjectAltName=DNS:localhost'.split(' '),
		...['-keyout', join(directory, 'key.pem'), '-out', join(directory, 'cert.pem')],
	])
	if (!made.success) throw new Error(made.stderr.toString())
	key = await readFile(join(directory, 'key.pem'), 'utf8')
	cert = await readFile(join(directory, 'cert.pem'), 'utf8')
})
afterAll(async () => {
	for (const server of servers) server.close()
	await rm(directory, { recursive: true })
})

async function fakeServer(script: Script = {}): Promise<{ config: SmtpConfig; sessions: Session[] }> {
	const { auth = '235 ok', rcpt = '250 ok', end = '250 queued' } = script
	const sessions: Session[] = []
	const server = createServer({ key, cert }, (socket) => {
		const session: Session = { commands: [], mail: null }
		sessions.push(session)
		let buffered = ''
		let inData = false
		const say = (line: string) => void socket.write(`${line}\r\n`)
		socket.on('error', () => {})
		socket.on('data', (chunk) => {
			buffered += chunk.toString()
			if (inData) {
				const stop = buffered.indexOf('\r\n.\r\n')
				if (stop === -1) return
				session.mail = buffered.slice(0, stop)
				buffered = buffered.slice(stop + 5)
				inData = false
				if (end === null) socket.destroy()
				else if (end) say(end)
				return
			}
			for (let at = buffered.indexOf('\r\n'); at !== -1 && !inData; at = buffered.indexOf('\r\n')) {
				const line = buffered.slice(0, at)
				buffered = buffered.slice(at + 2)
				session.commands.push(line)
				if (line.startsWith('EHLO')) socket.write('250-fake\r\n250-SIZE 1000\r\n250 AUTH PLAIN\r\n')
				else if (line.startsWith('AUTH')) say(auth)
				else if (line.startsWith('RCPT')) say(rcpt)
				else if (line === 'DATA') {
					inData = true
					say('354 go on')
				} else say('250 ok')
			}
		})
		say('220 fake')
	})
	servers.push(server)
	await new Promise<void>((resolve) => server.listen(0, 'localhost', resolve))
	const { port } = server.address() as { port: number }
	return { config: { host: 'localhost', port, user: 'reports', password: 'pä ss', ca: cert }, sessions }
}

const mail = { from: 'reports@wisp.place', to: 'contact@wisp.place', message: 'Subject: x\n\nhello\n.\n.hidden\r\nbye' }
const yes = async () => true

describe('sendMail', () => {
	test('signs in and hands over the mail, with no line that could end it early', async () => {
		const { config, sessions } = await fakeServer()
		expect(await sendMail(config, mail, yes)).toBe(true)
		const [session] = sessions
		expect(session?.commands.slice(0, 5)).toEqual([
			'EHLO wisp.place',
			`AUTH PLAIN ${Buffer.from('\0reports\0pä ss').toString('base64')}`,
			'MAIL FROM:<reports@wisp.place>',
			'RCPT TO:<contact@wisp.place>',
			'DATA',
		])
		expect(session?.mail).toBe('Subject: x\r\n\r\nhello\r\n..\r\n..hidden\r\nbye')
	})

	test('a server that refuses, at any step, has not taken it', async () => {
		for (const script of [{ auth: '535 no' }, { rcpt: '550 no' }, { end: '554 spam' }]) {
			const { config } = await fakeServer(script)
			await expect(sendMail(config, mail, yes)).rejects.toBeInstanceOf(MailRefused)
		}
		await expect(sendMail({ ...(await fakeServer()).config, port: 1 }, mail, yes)).rejects.toBeInstanceOf(MailRefused)
	})

	test('no answer after the whole mail leaves it open', async () => {
		const closing = await fakeServer({ end: null })
		await expect(sendMail(closing.config, mail, yes)).rejects.toBeInstanceOf(MailUnsure)
		const silent = await fakeServer({ end: '' })
		await expect(sendMail(silent.config, mail, yes, 100)).rejects.toBeInstanceOf(MailUnsure)
		expect(silent.sessions[0]?.mail).not.toBeNull()
	})

	test('called off at the last moment, the server never gets a whole mail', async () => {
		const { config, sessions } = await fakeServer()
		expect(await sendMail(config, mail, async () => false)).toBe(false)
		expect(
			sendMail(config, mail, async () => {
				throw new Error('database gone')
			}),
		).rejects.toBeInstanceOf(MailRefused)
		await Bun.sleep(50)
		expect(sessions.map((session) => session.mail)).toEqual([null, null])
	})

	test('gives its password to nobody whose certificate does not check out', async () => {
		const { config, sessions } = await fakeServer()
		await expect(sendMail({ ...config, ca: undefined }, mail, yes)).rejects.toBeInstanceOf(MailRefused)
		expect(sessions.flatMap((session) => session.commands)).toEqual([])
	})
})
