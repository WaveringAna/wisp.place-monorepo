//! The server half of a WebSocket that only sends binary messages.
//!
//! A message goes from shared memory to the socket without a copy per connection, which a general
//! WebSocket library makes: with a thousand relays that copy is the largest cost of a slow one.
use bytes::Bytes;
use http::request::Parts;
use http::{HeaderMap, header};
use std::io;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tungstenite::handshake::derive_accept_key;

/// Relays send nothing but control frames.
const MAX_MESSAGE: u64 = 4096;
const MAX_CONTROL: usize = 125;
/// A peer silent this long is pinged, and dropped after `PING_GRACE` more without a word.
const PING_AFTER: Duration = Duration::from_secs(104);
const PING_GRACE: Duration = Duration::from_secs(16);

pub const GOING_AWAY: u16 = 1001;

const FIN: u8 = 0x80;
const MASKED: u8 = 0x80;
const RESERVED: u8 = 0x70;
const CONTINUATION: u8 = 0x0;
const BINARY: u8 = 0x2;
const CLOSE: u8 = 0x8;
const PING: u8 = 0x9;
const PONG: u8 = 0xa;

/// Whether the request asks for a WebSocket at all.
pub fn wants_upgrade(headers: &HeaderMap) -> bool {
    headers
        .get(header::UPGRADE)
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"websocket"))
}

/// The `Sec-WebSocket-Accept` that answers a well-formed upgrade.
pub fn accept_key(request: &Parts) -> Option<String> {
    let key = request.headers.get(header::SEC_WEBSOCKET_KEY)?;
    let version = request.headers.get(header::SEC_WEBSOCKET_VERSION);
    let upgrading = request
        .headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|token| token.trim().eq_ignore_ascii_case("upgrade"));
    (upgrading && key.len() == 24 && version.is_none_or(|version| version == "13"))
        .then(|| derive_accept_key(key.as_bytes()))
}

/// What the peer's half asks this side to write.
#[derive(Debug)]
pub enum Control {
    Ping,
    Pong(Vec<u8>),
    Close(Vec<u8>),
}

/// Read until the peer closes, breaks the protocol or goes silent, passing on what needs an answer.
/// Data is discarded unbuffered.
pub async fn read(mut socket: impl AsyncRead + Unpin, controls: &mpsc::Sender<Control>) {
    let mut message = 0;
    let mut in_message = false;
    let mut close_seen = false;
    while let Some((first, length)) = next_header(&mut socket, controls).await {
        let opcode = first & 0x0f;
        let whole = first & FIN != 0;
        if first & RESERVED != 0 {
            return;
        }
        let mut mask = [0; 4];
        if fill(&mut socket, &mut mask).await.is_none() {
            return;
        }
        if opcode & 0x8 == 0 {
            let starts = opcode != CONTINUATION;
            if opcode > BINARY || starts == in_message {
                return;
            }
            in_message = !whole;
            message = if starts { length } else { message + length };
            if message > MAX_MESSAGE || discard(&mut socket, length).await.is_none() {
                return;
            }
            continue;
        }
        if !whole || length > MAX_CONTROL as u64 {
            return;
        }
        let mut payload = vec![0; length as usize];
        if fill(&mut socket, &mut payload).await.is_none() {
            return;
        }
        for (byte, key) in payload.iter_mut().zip(mask.iter().cycle()) {
            *byte ^= key;
        }
        let answer = match opcode {
            PING => Control::Pong(payload),
            PONG => continue,
            CLOSE if !close_seen => {
                close_seen = true;
                payload.truncate(2);
                Control::Close(payload)
            }
            _ => return,
        };
        // Full only behind a peer that is not reading: it does not get its pong either.
        let _ = controls.try_send(answer);
    }
}

/// The first byte and payload length of the next frame, pinging a silent peer while waiting.
async fn next_header(
    socket: &mut (impl AsyncRead + Unpin),
    controls: &mpsc::Sender<Control>,
) -> Option<(u8, u64)> {
    let mut first = [0];
    let waited = timeout(PING_AFTER, socket.read_exact(&mut first)).await;
    match waited {
        Ok(read) => read.ok()?,
        Err(_) => {
            let _ = controls.try_send(Control::Ping);
            fill(socket, &mut first).await?
        }
    };
    let mut second = [0];
    fill(socket, &mut second).await?;
    if second[0] & MASKED == 0 {
        return None;
    }
    let length = match second[0] & !MASKED {
        126 => {
            let mut length = [0; 2];
            fill(socket, &mut length).await?;
            u16::from_be_bytes(length).into()
        }
        127 => {
            let mut length = [0; 8];
            fill(socket, &mut length).await?;
            u64::from_be_bytes(length)
        }
        length => length.into(),
    };
    (length <= MAX_MESSAGE).then_some((first[0], length))
}

/// Fill `buffer` with bytes the peer owes at once: the rest of a frame, or a pong.
async fn fill(socket: &mut (impl AsyncRead + Unpin), buffer: &mut [u8]) -> Option<usize> {
    timeout(PING_GRACE, socket.read_exact(buffer))
        .await
        .ok()?
        .ok()
}

async fn discard(socket: &mut (impl AsyncRead + Unpin), mut length: u64) -> Option<()> {
    let mut scratch = [0; 512];
    while length > 0 {
        let part = length.min(scratch.len() as u64) as usize;
        fill(socket, &mut scratch[..part]).await?;
        length -= part as u64;
    }
    Some(())
}

/// Send one whole binary message.
pub async fn send(socket: &mut (impl AsyncWrite + Unpin), payload: &Bytes) -> io::Result<()> {
    let mut head = [0; 10];
    let head = frame_head(&mut head, BINARY, payload.len());
    let mut message = bytes::Buf::chain(head, payload.clone());
    socket.write_all_buf(&mut message).await?;
    socket.flush().await
}

pub async fn send_control(
    socket: &mut (impl AsyncWrite + Unpin),
    control: &Control,
) -> io::Result<()> {
    let (opcode, payload) = match control {
        Control::Ping => (PING, &[][..]),
        Control::Pong(payload) => (PONG, &payload[..]),
        Control::Close(payload) => (CLOSE, &payload[..]),
    };
    let mut frame = Vec::with_capacity(2 + payload.len());
    frame.extend_from_slice(&[FIN | opcode, payload.len() as u8]);
    frame.extend_from_slice(payload);
    socket.write_all(&frame).await?;
    socket.flush().await
}

pub fn close(code: u16, reason: &str) -> Control {
    let mut payload = code.to_be_bytes().to_vec();
    payload.extend_from_slice(reason.as_bytes());
    Control::Close(payload)
}

fn frame_head(head: &mut [u8; 10], opcode: u8, length: usize) -> &[u8] {
    head[0] = FIN | opcode;
    if length <= MAX_CONTROL {
        head[1] = length as u8;
        &head[..2]
    } else if let Ok(short) = u16::try_from(length) {
        head[1] = 126;
        head[2..4].copy_from_slice(&short.to_be_bytes());
        &head[..4]
    } else {
        head[1] = 127;
        head[2..].copy_from_slice(&(length as u64).to_be_bytes());
        &head[..]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;

    fn client_frame(first: u8, payload: &[u8]) -> Vec<u8> {
        let mask = [1, 2, 3, 4];
        let mut frame = vec![first];
        match payload.len() {
            length @ ..=125 => frame.push(MASKED | length as u8),
            length => {
                frame.push(MASKED | 126);
                frame.extend((length as u16).to_be_bytes());
            }
        }
        frame.extend(mask);
        frame.extend(payload.iter().zip(mask.iter().cycle()).map(|(b, k)| b ^ k));
        frame
    }

    /// What `read` passes on before it returns, for a peer that sends `bytes` and stays connected.
    async fn controls_for(bytes: Vec<u8>) -> (Vec<Control>, bool) {
        let (mut peer, socket) = duplex(64 * 1024);
        let (tx, mut rx) = mpsc::channel(16);
        peer.write_all(&bytes).await.unwrap();
        let ended = timeout(Duration::from_millis(50), read(socket, &tx))
            .await
            .is_ok();
        let mut seen = Vec::new();
        while let Ok(control) = rx.try_recv() {
            seen.push(control);
        }
        (seen, ended)
    }

    #[tokio::test]
    async fn answers_pings_and_discards_data() {
        let mut bytes = client_frame(FIN | BINARY, &[7; 4096]);
        bytes.extend(client_frame(0x1, b"split"));
        bytes.extend(client_frame(FIN | PING, b"hello"));
        bytes.extend(client_frame(FIN | CONTINUATION, b"rest"));
        bytes.extend(client_frame(FIN | PONG, b""));
        bytes.extend(client_frame(FIN | CLOSE, &[3, 232, b'x']));
        let (seen, ended) = controls_for(bytes).await;
        assert!(matches!(
            &seen[..],
            [Control::Pong(pong), Control::Close(code)] if pong == b"hello" && code == &[3, 232]
        ));
        assert!(!ended, "the close is answered before the socket is dropped");
    }

    #[tokio::test]
    async fn drops_peers_that_break_the_protocol() {
        let unmasked = vec![FIN | PING, 0];
        let mut too_long = client_frame(0x1, &[0; 4000]);
        too_long.extend(client_frame(FIN | CONTINUATION, &[0; 97]));
        for (name, bytes) in [
            ("unmasked", unmasked),
            ("over the message cap", too_long),
            ("over the frame cap", client_frame(FIN | BINARY, &[0; 4097])),
            ("reserved bit", client_frame(FIN | 0x40 | BINARY, b"")),
            ("fragmented control", client_frame(PING, b"")),
            ("long control", client_frame(FIN | PING, &[0; 126])),
            ("stray continuation", client_frame(FIN | CONTINUATION, b"")),
            ("unknown opcode", client_frame(FIN | 0x3, b"")),
        ] {
            let (seen, ended) = controls_for(bytes).await;
            assert!(ended && seen.is_empty(), "{name}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_peer_is_pinged_then_dropped() {
        let (peer, socket) = duplex(64);
        let (tx, mut rx) = mpsc::channel(1);
        let started = tokio::time::Instant::now();
        read(socket, &tx).await;
        assert!(matches!(rx.try_recv(), Ok(Control::Ping)));
        assert_eq!(started.elapsed(), PING_AFTER + PING_GRACE);
        drop(peer);
    }

    #[tokio::test]
    async fn frames_messages_of_every_length() {
        for (length, head) in [
            (0, &[0x82, 0][..]),
            (125, &[0x82, 125]),
            (126, &[0x82, 126, 0, 126]),
            (65_535, &[0x82, 126, 255, 255]),
            (65_536, &[0x82, 127, 0, 0, 0, 0, 0, 1, 0, 0]),
        ] {
            let mut written = Vec::new();
            send(&mut written, &Bytes::from(vec![9; length]))
                .await
                .unwrap();
            assert_eq!(&written[..head.len()], head);
            assert_eq!(written.len(), head.len() + length);
        }
        let mut written = Vec::new();
        send_control(&mut written, &close(GOING_AWAY, "bye"))
            .await
            .unwrap();
        assert_eq!(written, [0x88, 5, 3, 233, b'b', b'y', b'e']);
    }
}
