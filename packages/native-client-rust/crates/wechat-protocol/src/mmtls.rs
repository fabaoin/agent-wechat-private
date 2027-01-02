//! Fresh pinned MMTLS handshake and authenticated shortlink exchange.
use crate::crypto::*;
use crate::transport::{
    AsyncByteStream, Clock, HttpMethod, HttpRequest, HttpTransport, ReadOutcome, StreamTransport,
    TransportError,
};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{sync::Arc, time::Duration};
use zeroize::Zeroize;

mod application;

pub const VERSION: u16 = 0xf104;
const MAX_RECORD_PLAINTEXT: usize = u16::MAX as usize - 16;
pub struct Cursor<'a> {
    bytes: &'a [u8],
    offset: usize,
}
impl<'a> Cursor<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }
    pub fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        ensure!(n <= self.bytes.len() - self.offset, "Truncated structure");
        let b = &self.bytes[self.offset..self.offset + n];
        self.offset += n;
        Ok(b)
    }
    pub fn uint(&mut self, n: usize) -> Result<u64> {
        ensure!(n <= 8, "Integer too wide");
        Ok(self.take(n)?.iter().fold(0, |a, &b| (a << 8) | b as u64))
    }
    pub fn sized(&mut self, width: usize) -> Result<&'a [u8]> {
        let n = usize::try_from(self.uint(width)?)?;
        self.take(n)
    }
    pub fn end(&self) -> Result<()> {
        ensure!(self.offset == self.bytes.len(), "Trailing structure bytes");
        Ok(())
    }
}
pub fn section(b: &[u8]) -> Vec<u8> {
    [(b.len() as u32).to_be_bytes().as_slice(), b].concat()
}
fn sized(b: &[u8]) -> Result<Vec<u8>> {
    ensure!(b.len() <= u16::MAX as usize, "Section too large");
    Ok([(b.len() as u16).to_be_bytes().as_slice(), b].concat())
}
#[derive(Clone)]
pub struct Record {
    pub header: [u8; 5],
    pub body: Vec<u8>,
}
pub fn frame(kind: u8, body: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        (0x15..=0x19).contains(&kind) && body.len() <= 65535,
        "Invalid MMTLS record"
    );
    Ok([
        vec![kind],
        VERSION.to_be_bytes().to_vec(),
        (body.len() as u16).to_be_bytes().to_vec(),
        body.to_vec(),
    ]
    .concat())
}
pub fn nonce(iv: &[u8], sequence: u64) -> Result<[u8; 12]> {
    ensure!(iv.len() == 12, "Invalid IV");
    let mut b: [u8; 12] = iv.try_into()?;
    for (i, v) in sequence.to_be_bytes().iter().enumerate() {
        b[i + 4] ^= v;
    }
    Ok(b)
}
pub fn seal(kind: u8, plain: &[u8], key: &[u8], iv: &[u8], sequence: u64) -> Result<Vec<u8>> {
    ensure!(
        plain.len() <= MAX_RECORD_PLAINTEXT,
        "MMTLS plaintext too large"
    );
    let header = frame(kind, &vec![0; plain.len() + 16])?[..5].to_vec();
    let aad = [sequence.to_be_bytes().as_slice(), &header].concat();
    let (cipher, tag) = gcm_seal(key, &nonce(iv, sequence)?, &aad, plain)?;
    Ok([header, cipher, tag.to_vec()].concat())
}
pub fn open(record: &Record, key: &[u8], iv: &[u8], sequence: u64) -> Result<Vec<u8>> {
    ensure!(record.body.len() >= 16, "Missing authentication tag");
    let n = record.body.len() - 16;
    gcm_open(
        key,
        &nonce(iv, sequence)?,
        &[sequence.to_be_bytes().as_slice(), &record.header].concat(),
        &record.body[..n],
        &record.body[n..],
    )
}
struct Traffic {
    client_key: Vec<u8>,
    server_key: Vec<u8>,
    client_iv: Vec<u8>,
    server_iv: Vec<u8>,
}
impl Drop for Traffic {
    fn drop(&mut self) {
        self.client_key.zeroize();
        self.server_key.zeroize();
        self.client_iv.zeroize();
        self.server_iv.zeroize();
    }
}
fn traffic(secret: &[u8], label: &str, transcript: &[u8]) -> Result<Traffic> {
    let mut b = expand(
        secret,
        &[label.as_bytes(), &sha256(transcript)].concat(),
        56,
    )?;
    let t = Traffic {
        client_key: b[..16].to_vec(),
        server_key: b[16..32].to_vec(),
        client_iv: b[32..44].to_vec(),
        server_iv: b[44..].to_vec(),
    };
    b.zeroize();
    Ok(t)
}
fn handshake_secret(shared_x: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        shared_x.len() == 32,
        "Invalid MMTLS P256 shared secret width"
    );
    // The P256 coordinate has a fixed width. A leading zero is part of the
    // shared secret and must participate in the key schedule.
    Ok(sha256(shared_x))
}
fn signed_payload(bytes: &[u8], kind: u8) -> Result<Vec<u8>> {
    let mut top = Cursor::new(bytes);
    let mut body = Cursor::new(top.sized(4)?);
    top.end()?;
    ensure!(body.uint(1)? == kind as u64, "Unexpected handshake message");
    let value = body.sized(2)?.to_vec();
    body.end()?;
    Ok(value)
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Ticket {
    pub kind: u8,
    pub lifetime: u32,
    pub reserved: u32,
    pub nonce: Vec<u8>,
    pub opaque: Vec<u8>,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct ShortSession {
    pub access_psk: Vec<u8>,
    pub ticket: Ticket,
}
impl Drop for ShortSession {
    fn drop(&mut self) {
        self.access_psk.zeroize();
        self.ticket.opaque.zeroize();
        self.ticket.nonce.zeroize();
    }
}

/// Longest reuse of one short-link ticket, even when its lifetime is longer.
const SHORT_LINK_MAX_REUSE: Duration = Duration::from_secs(3600);
/// Stop reusing a ticket this long before its advertised lifetime ends.
const SHORT_LINK_EXPIRY_MARGIN: Duration = Duration::from_secs(60);

/// Longest reuse of one short-link ticket for a call request. A call request
/// with an unknown outcome is never resent and leaves its call needing review,
/// so calls take less risk of a stale ticket than other requests.
const CALL_SHORT_LINK_MAX_REUSE: Duration = Duration::from_secs(15 * 60);

struct CachedShortLink {
    host: String,
    session: ShortSession,
    issued_ms: u64,
    /// Wall-clock issue time, when the issuer had one.
    issued_unix_ms: Option<u64>,
}
impl CachedShortLink {
    fn reusable(&self, host: &str, now_ms: u64) -> bool {
        let lifetime_ms = u64::from(self.session.ticket.lifetime)
            .saturating_mul(1000)
            .saturating_sub(SHORT_LINK_EXPIRY_MARGIN.as_millis() as u64)
            .min(SHORT_LINK_MAX_REUSE.as_millis() as u64);
        self.host == host && now_ms.saturating_sub(self.issued_ms) < lifetime_ms
    }
    /// Whether the ticket is younger than `max_age` on both clocks. A
    /// monotonic clock may pause while the host sleeps, and a wall clock may be
    /// set; a ticket from the future, or of unknown wall age, is not younger.
    fn younger_than(&self, max_age: Duration, now_ms: u64, now_unix_ms: u64) -> bool {
        let max_age_ms = max_age.as_millis() as u64;
        let younger =
            |now: u64, issued: u64| now.checked_sub(issued).is_some_and(|age| age < max_age_ms);
        younger(now_ms, self.issued_ms)
            && self
                .issued_unix_ms
                .is_some_and(|issued| younger(now_unix_ms, issued))
    }
}

/// The short-link resumption ticket an account's owner reuses between
/// requests. The long-link handshake issues an access PSK and ticket with a
/// lifetime; short-link requests present it, so a new long-link handshake is
/// only needed when no ticket is cached for the host, the cached one is near
/// the end of its lifetime or too old for the request, or a short exchange that
/// used it failed. Held only in memory and zeroized with the session when
/// replaced.
#[derive(Default)]
pub(crate) struct ShortLinkCache {
    state: std::sync::Mutex<ShortLinkState>,
}

#[derive(Default)]
struct ShortLinkState {
    entry: Option<(u64, CachedShortLink)>,
    next_generation: u64,
    flight: Option<std::sync::Arc<ShortLinkFlight>>,
}

/// One in-flight handshake shared by every waiter on the same cache (one
/// account). The leader publishes exactly one outcome; waiters never retry
/// the handshake themselves after a failure.
struct ShortLinkFlight {
    outcome: std::sync::Mutex<Option<std::result::Result<(ShortSession, u64), String>>>,
    done: tokio::sync::Notify,
}

impl ShortLinkFlight {
    fn publish(&self, outcome: std::result::Result<(ShortSession, u64), String>) {
        if let Ok(mut slot) = self.outcome.lock() {
            if slot.is_none() {
                *slot = Some(outcome);
            }
        }
        self.done.notify_waiters();
    }
    async fn wait(&self) -> std::result::Result<(ShortSession, u64), String> {
        loop {
            let notified = self.done.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Ok(slot) = self.outcome.lock() {
                if let Some(outcome) = slot.as_ref() {
                    return outcome.clone();
                }
            }
            notified.await;
        }
    }
}

/// Clears the in-flight slot if the leader future is cancelled before it
/// publishes, so waiters are woken with an error instead of hanging.
struct FlightGuard<'a> {
    cache: &'a ShortLinkCache,
    flight: std::sync::Arc<ShortLinkFlight>,
    finished: bool,
}
impl Drop for FlightGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.cache.clear_flight(&self.flight);
            self.flight
                .publish(Err("short-link handshake cancelled".to_string()));
        }
    }
}

impl ShortLinkCache {
    /// A clone of the cached ticket for `host` while it is still reusable,
    /// with the generation it was issued under.
    pub(crate) fn get_at_ms(&self, host: &str, now_ms: u64) -> Option<(ShortSession, u64)> {
        let state = self.state.lock().ok()?;
        let (generation, cached) = state.entry.as_ref()?;
        cached
            .reusable(host, now_ms)
            .then(|| (cached.session.clone(), *generation))
    }
    /// The cached ticket for `host` while it is fresh enough for a call
    /// request, with its generation.
    pub(crate) fn get_for_call(
        &self,
        host: &str,
        clock: &dyn Clock,
    ) -> Option<(ShortSession, u64)> {
        let now_ms = clock.monotonic_ms();
        let now_unix_ms = clock.unix_time_ms().ok()?;
        let state = self.state.lock().ok()?;
        let (generation, cached) = state.entry.as_ref()?;
        (cached.reusable(host, now_ms)
            && cached.younger_than(CALL_SHORT_LINK_MAX_REUSE, now_ms, now_unix_ms))
        .then(|| (cached.session.clone(), *generation))
    }
    /// Remember the ticket a long-link handshake to `host` just issued.
    #[cfg(test)]
    pub(crate) fn put_issued(&self, host: &str, session: ShortSession, clock: &dyn Clock) {
        let generation = self.allocate_generation();
        self.put_entry(
            generation,
            host,
            session,
            clock.monotonic_ms(),
            clock.unix_time_ms().ok(),
        );
    }
    /// Remember a ticket whose wall-clock issue time is unknown.
    #[cfg(test)]
    pub(crate) fn put_at_ms(&self, host: &str, session: ShortSession, issued_ms: u64) {
        let generation = self.allocate_generation();
        self.put_entry(generation, host, session, issued_ms, None);
    }
    #[cfg(test)]
    fn allocate_generation(&self) -> u64 {
        match self.state.lock() {
            Ok(mut state) => {
                state.next_generation += 1;
                state.next_generation
            }
            Err(_) => 0,
        }
    }
    /// Store `session` under `generation` unless a newer ticket is already
    /// cached; returns the ticket callers should use. A late-finishing old
    /// handshake therefore never overwrites a newer ticket.
    fn put_entry(
        &self,
        generation: u64,
        host: &str,
        session: ShortSession,
        issued_ms: u64,
        issued_unix_ms: Option<u64>,
    ) -> (ShortSession, u64) {
        if let Ok(mut state) = self.state.lock() {
            if let Some((current, cached)) = state.entry.as_ref() {
                if *current > generation {
                    return (cached.session.clone(), *current);
                }
            }
            state.entry = Some((
                generation,
                CachedShortLink {
                    host: host.to_string(),
                    session: session.clone(),
                    issued_ms,
                    issued_unix_ms,
                },
            ));
        }
        (session, generation)
    }
    /// Forget the cached ticket only if it is still the generation the
    /// failed request actually used.
    pub(crate) fn invalidate(&self, generation: u64) {
        if let Ok(mut state) = self.state.lock() {
            if state
                .entry
                .as_ref()
                .is_some_and(|(current, _)| *current == generation)
            {
                state.entry = None;
            }
        }
    }
    fn clear_flight(&self, flight: &std::sync::Arc<ShortLinkFlight>) {
        if let Ok(mut state) = self.state.lock() {
            if state
                .flight
                .as_ref()
                .is_some_and(|current| std::sync::Arc::ptr_eq(current, flight))
            {
                state.flight = None;
            }
        }
    }
    /// Run `handshake` once for concurrent callers on this cache; the rest
    /// wait for the same outcome. No lock is held across the await. On
    /// failure or leader cancellation every waiter receives the error and
    /// none retries on its own. The issued ticket is cached under the
    /// flight's generation unless a newer ticket already replaced it.
    pub(crate) async fn shared_handshake<F, Fut>(
        &self,
        host: &str,
        clock: &dyn Clock,
        handshake: F,
    ) -> Result<(ShortSession, u64)>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<ShortSession>>,
    {
        enum Role {
            Leader(std::sync::Arc<ShortLinkFlight>, u64),
            Waiter(std::sync::Arc<ShortLinkFlight>),
        }
        let role = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| anyhow::anyhow!("short-link cache unavailable"))?;
            match state.flight.clone() {
                Some(flight) => Role::Waiter(flight),
                None => {
                    state.next_generation += 1;
                    let generation = state.next_generation;
                    let flight = std::sync::Arc::new(ShortLinkFlight {
                        outcome: std::sync::Mutex::new(None),
                        done: tokio::sync::Notify::new(),
                    });
                    state.flight = Some(flight.clone());
                    Role::Leader(flight, generation)
                }
            }
        };
        match role {
            Role::Waiter(flight) => flight
                .wait()
                .await
                .map_err(|message| anyhow::anyhow!(message)),
            Role::Leader(flight, generation) => {
                let mut guard = FlightGuard {
                    cache: self,
                    flight: flight.clone(),
                    finished: false,
                };
                let outcome = match handshake().await {
                    Ok(session) => Ok(self.put_entry(
                        generation,
                        host,
                        session,
                        clock.monotonic_ms(),
                        clock.unix_time_ms().ok(),
                    )),
                    Err(error) => Err(format!("{error:#}")),
                };
                self.clear_flight(&flight);
                flight.publish(outcome.clone());
                guard.finished = true;
                outcome.map_err(|message| anyhow::anyhow!(message))
            }
        }
    }
}
/// Sans-I/O cryptographic and framing state for an established MMTLS long-link
/// session, driven by [`AsyncSession`].
struct SessionCore {
    short: ShortSession,
    certificate_region: u32,
    certificate_version: u32,
    traffic: Traffic,
    outgoing: u64,
    incoming: u64,
    record_pending: Vec<u8>,
    application_pending: LonglinkDecoder,
}

impl SessionCore {
    fn drain_pending_packet(&mut self) -> Result<Option<Longlink>> {
        loop {
            if let Some(packet) = self.application_pending.next_packet()? {
                return Ok(Some(packet));
            }
            if self.record_pending.len() < 5 {
                return Ok(None);
            }
            let h: [u8; 5] = self.record_pending[..5].try_into()?;
            ensure!(
                (0x15..=0x19).contains(&h[0]) && u16::from_be_bytes([h[1], h[2]]) == VERSION,
                "Unexpected MMTLS header"
            );
            let n = u16::from_be_bytes([h[3], h[4]]) as usize;
            if self.record_pending.len() < n + 5 {
                return Ok(None);
            }
            ensure!(h[0] == 0x17, "Unexpected persistent MMTLS record");
            let record = Record {
                header: h,
                body: self.record_pending[5..n + 5].to_vec(),
            };
            let plain = open(
                &record,
                &self.traffic.server_key,
                &self.traffic.server_iv,
                self.incoming,
            )?;
            self.incoming = self
                .incoming
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("Sequence exhausted"))?;
            self.record_pending.drain(..n + 5);
            self.application_pending.feed(&plain)?;
        }
    }

    fn push_pending_bytes(&mut self, chunk: &[u8]) -> Result<()> {
        // At most one incomplete record precedes a socket read.
        ensure!(
            self.record_pending.len().saturating_add(chunk.len()) <= 131080,
            "MMTLS pending record limit"
        );
        self.record_pending.extend_from_slice(chunk);
        Ok(())
    }
}

struct HandshakeClient {
    keys: [Ecdh; 2],
    hello: Vec<u8>,
}

struct HandshakeVerify {
    server: ServerHello,
    secret: Vec<u8>,
    handshake: Traffic,
    transcript: Vec<u8>,
    access_psk: Option<Vec<u8>>,
    ticket: Option<Ticket>,
}

impl Drop for HandshakeVerify {
    fn drop(&mut self) {
        self.secret.zeroize();
        if let Some(psk) = &mut self.access_psk {
            psk.zeroize();
        }
        if let Some(ticket) = &mut self.ticket {
            ticket.opaque.zeroize();
            ticket.nonce.zeroize();
        }
    }
}

struct HandshakeEstablished {
    server: ServerHello,
    short: ShortSession,
    application: Traffic,
}

impl HandshakeClient {
    fn start(now_secs: u32) -> Result<(Self, Vec<u8>)> {
        let keys = [
            Ecdh::generate_for(Curve::P256).context("MMTLS key generation")?,
            Ecdh::generate_for(Curve::P256).context("MMTLS key generation")?,
        ];
        let mut shares = vec![];
        for (i, k) in keys.iter().enumerate() {
            let point = k.public().context("MMTLS public key encoding")?;
            shares.extend(section(
                &[((i + 5) as u32).to_be_bytes().to_vec(), sized(&point)?].concat(),
            ));
        }
        let mut extra = vec![0; 4];
        extra.push(2);
        extra.extend(5u32.to_be_bytes());
        extra.extend(1000u32.to_be_bytes());
        let extension = section(&[0x10u16.to_be_bytes().to_vec(), vec![2], shares, extra].concat());
        let hello = section(
            &[
                vec![1],
                VERSION.to_le_bytes().to_vec(),
                vec![1],
                0xc02bu16.to_be_bytes().to_vec(),
                random::<32>().context("MMTLS hello random")?.to_vec(),
                now_secs.to_be_bytes().to_vec(),
                section(&[vec![1], extension].concat()),
            ]
            .concat(),
        );
        let wire = frame(0x16, &hello)?;
        Ok((Self { keys, hello }, wire))
    }

    fn process_server_hello(self, server_record: Record) -> Result<HandshakeVerify> {
        ensure!(server_record.header[0] == 0x16, "Expected handshake");
        let server = parse_server_hello(&server_record.body)?;
        let index = server
            .key_id
            .checked_sub(5)
            .ok_or_else(|| anyhow::anyhow!("Unoffered key"))? as usize;
        ensure!(index < 2, "Unoffered key");
        let mut x = self.keys[index]
            .derive(&server.point)
            .context("MMTLS shared secret derivation")?;
        let secret = handshake_secret(&x)?;
        x.zeroize();
        let transcript = [self.hello, server_record.body].concat();
        let handshake = traffic(&secret, "handshake key expansion", &transcript)
            .context("MMTLS handshake key derivation")?;
        Ok(HandshakeVerify {
            server,
            secret,
            handshake,
            transcript,
            access_psk: None,
            ticket: None,
        })
    }
}

impl HandshakeVerify {
    fn verify_signature(&mut self, record: Record) -> Result<()> {
        ensure!(record.header[0] == 0x16, "Expected signature record");
        let signature_body = open(
            &record,
            &self.handshake.server_key,
            &self.handshake.server_iv,
            1,
        )
        .context("MMTLS signature record authentication")?;
        let signature = signed_payload(&signature_body, 0x0f)?;
        let pins: serde_json::Value =
            serde_json::from_str(include_str!("../fixtures/mmtls-public-keys.json"))?;
        let pin = pins["profiles"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["version"].as_u64() == Some(self.server.version as u64))
            .ok_or_else(|| anyhow::anyhow!("Unsupported MMTLS certificate version"))?;
        ensure!(
            [5, 1000].contains(&self.server.version),
            "Unoffered MMTLS pin"
        );
        verify_signature(
            pin["ecdsaPEM"].as_str().unwrap(),
            &sha256(&self.transcript),
            &signature,
        )
        .context("MMTLS signature verification")?;
        self.transcript.extend(signature_body);
        Ok(())
    }

    fn process_tickets(&mut self, record: Record) -> Result<()> {
        ensure!(record.header[0] == 0x16, "Expected ticket record");
        let ticket_body = open(
            &record,
            &self.handshake.server_key,
            &self.handshake.server_iv,
            2,
        )
        .context("MMTLS ticket record authentication")?;
        let tickets = parse_tickets(&ticket_body)?;
        let access_psk = expand(
            &self.secret,
            &[b"PSK_ACCESS".as_slice(), &sha256(&self.transcript)].concat(),
            32,
        )?;
        self.transcript.extend(ticket_body);
        self.access_psk = Some(access_psk);
        self.ticket = Some(tickets[0].clone());
        Ok(())
    }

    fn finish(mut self, record: Record) -> Result<(HandshakeEstablished, Vec<u8>, Vec<u8>)> {
        ensure!(record.header[0] == 0x16, "Expected Finished");
        let finish = signed_payload(
            &open(
                &record,
                &self.handshake.server_key,
                &self.handshake.server_iv,
                3,
            )
            .context("MMTLS finished record authentication")?,
            0x14,
        )?;
        let expected = hmac(
            &expand(&self.secret, b"server finished", 32)?,
            &sha256(&self.transcript),
        )?;
        ensure!(
            constant_time_eq(&finish, &expected),
            "Server Finished verification failed"
        );
        let client_finish = hmac(
            &expand(&self.secret, b"client finished", 32)?,
            &sha256(&self.transcript),
        )?;
        let client_finish_wire = seal(
            0x16,
            &section(&[vec![0x14], sized(&client_finish)?].concat()),
            &self.handshake.client_key,
            &self.handshake.client_iv,
            1,
        )?;
        let mut expanded = expand(
            &self.secret,
            &[b"expanded secret".as_slice(), &sha256(&self.transcript)].concat(),
            32,
        )?;
        let application = traffic(
            &expanded,
            "application data key expansion",
            &self.transcript,
        )
        .context("MMTLS application key derivation")?;
        expanded.zeroize();
        let noop = pack_longlink(6, u32::MAX, &[])?;
        let noop_wire = seal(
            0x17,
            &noop,
            &application.client_key,
            &application.client_iv,
            2,
        )
        .context("MMTLS noop record sealing")?;
        let access_psk = self
            .access_psk
            .take()
            .ok_or_else(|| anyhow::anyhow!("Missing MMTLS access PSK"))?;
        let ticket = self
            .ticket
            .take()
            .ok_or_else(|| anyhow::anyhow!("Missing MMTLS shortlink ticket"))?;
        let established = HandshakeEstablished {
            server: ServerHello {
                key_id: self.server.key_id,
                point: std::mem::take(&mut self.server.point),
                region: self.server.region,
                version: self.server.version,
            },
            short: ShortSession { access_psk, ticket },
            application,
        };
        Ok((established, client_finish_wire, noop_wire))
    }
}

impl HandshakeEstablished {
    fn verify_noop(self, record: Record, receive_budget: usize) -> Result<SessionCore> {
        ensure!(record.header[0] == 0x17, "Expected NOOP reply");
        let p = unpack_longlink(
            &open(
                &record,
                &self.application.server_key,
                &self.application.server_iv,
                4,
            )
            .context("MMTLS noop record authentication")?,
        )?;
        ensure!(
            p.command == 0x3b9aca06 && p.sequence == u32::MAX && p.payload.is_empty(),
            "Unexpected NOOP reply"
        );
        Ok(SessionCore {
            short: self.short,
            certificate_region: self.server.region,
            certificate_version: self.server.version,
            traffic: self.application,
            outgoing: 3,
            incoming: 5,
            record_pending: Vec::new(),
            application_pending: LonglinkDecoder {
                pending: Vec::new(),
                max_payload: receive_budget,
            },
        })
    }
}

/// Asynchronous MMTLS long-link session backed by a pluggable [`AsyncByteStream`].
pub struct AsyncSession {
    stream: Box<dyn AsyncByteStream>,
    clock: Arc<dyn Clock>,
    timeout: Duration,
    /// Resumption ticket and access PSK issued by this long-link handshake.
    pub short: ShortSession,
    /// Server certificate region advertised during the handshake.
    pub certificate_region: u32,
    /// Server certificate pin version verified during the handshake.
    pub certificate_version: u32,
    core: SessionCore,
}

fn host_valid(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 253
        && name.is_ascii()
        && name.split('.').all(|s| {
            !s.is_empty()
                && s.len() <= 63
                && s.bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
                && !s.starts_with('-')
                && !s.ends_with('-')
        })
        && (name.ends_with(".wechat.com") || name.ends_with(".weixin.qq.com"))
}
pub fn validate_host(name: &str) -> Result<()> {
    ensure!(host_valid(name), "Unsupported native server host");
    Ok(())
}
async fn read_exact_async_deadline(
    stream: &mut dyn AsyncByteStream,
    mut bytes: &mut [u8],
    clock: &dyn Clock,
    deadline_ms: u64,
) -> Result<()> {
    while !bytes.is_empty() {
        let now = clock.monotonic_ms();
        ensure!(now < deadline_ms, "MMTLS deadline exceeded");
        let remaining = Duration::from_millis(deadline_ms - now);
        match stream.read(bytes, remaining).await? {
            ReadOutcome::Bytes(0) => anyhow::bail!("Empty transport stream read"),
            ReadOutcome::Bytes(n) => {
                ensure!(n <= bytes.len(), "Transport stream read exceeded buffer");
                bytes = &mut bytes[n..];
            }
            ReadOutcome::Eof => {
                return Err(anyhow::Error::new(TransportError::Disconnected)
                    .context("MMTLS connection closed"));
            }
            ReadOutcome::TimedOut => {
                return Err(
                    anyhow::Error::new(TransportError::Timeout).context("MMTLS deadline exceeded")
                );
            }
        }
    }
    Ok(())
}

async fn read_record_async(
    stream: &mut dyn AsyncByteStream,
    clock: &dyn Clock,
    deadline_ms: u64,
    received: &mut usize,
    budget: usize,
) -> Result<Record> {
    let mut h = [0; 5];
    read_exact_async_deadline(stream, &mut h, clock, deadline_ms).await?;
    ensure!(
        (0x15..=0x19).contains(&h[0]) && u16::from_be_bytes([h[1], h[2]]) == VERSION,
        "Unexpected MMTLS header"
    );
    let n = u16::from_be_bytes([h[3], h[4]]) as usize;
    *received = received
        .checked_add(n + 5)
        .ok_or_else(|| anyhow::anyhow!("Receive overflow"))?;
    ensure!(*received <= budget, "MMTLS receive budget exceeded");
    let mut body = vec![0; n];
    read_exact_async_deadline(stream, &mut body, clock, deadline_ms).await?;
    ensure!(h[0] != 0x15, "Server returned MMTLS alert");
    Ok(Record { header: h, body })
}

fn validate_connect_params(host: &str, timeout: Duration, receive_budget: usize) -> Result<()> {
    validate_host(host)?;
    ensure!(
        (1024..=crate::MAX_MESSAGE_BYTES).contains(&receive_budget),
        "Invalid receive budget"
    );
    ensure!(
        !timeout.is_zero() && timeout <= Duration::from_secs(120),
        "Invalid MMTLS timeout"
    );
    Ok(())
}

impl AsyncSession {
    /// Open and authenticate an MMTLS long-link session over `streams`,
    /// enforcing host allowlists, pinned ECDSA verification, Finished MACs,
    /// and the handshake receive budget.
    pub async fn connect(
        host: &str,
        timeout: Duration,
        receive_budget: usize,
        streams: &dyn StreamTransport,
        clock: Arc<dyn Clock>,
    ) -> Result<Self> {
        validate_connect_params(host, timeout, receive_budget)?;
        let timeout_ms = u64::try_from(timeout.as_millis())
            .unwrap_or(u64::MAX)
            .max(1);
        let deadline_ms = clock.monotonic_ms().saturating_add(timeout_ms);
        let remaining_for = |clock: &dyn Clock| -> Result<Duration> {
            let now = clock.monotonic_ms();
            ensure!(now < deadline_ms, "MMTLS deadline exceeded");
            Ok(Duration::from_millis(deadline_ms - now))
        };
        let mut stream = streams
            .connect(host, 80, remaining_for(&*clock)?)
            .await
            .context("Native connection failed")?;
        let core_result: Result<SessionCore> = async {
            let (client, hello_wire) = HandshakeClient::start(clock.unix_time_secs()?)?;
            stream
                .write_all(&hello_wire, remaining_for(&*clock)?)
                .await?;
            let mut received = 0usize;
            let server_record = read_record_async(
                &mut *stream,
                &*clock,
                deadline_ms,
                &mut received,
                receive_budget,
            )
            .await?;
            let mut verify = client.process_server_hello(server_record)?;
            verify.verify_signature(
                read_record_async(
                    &mut *stream,
                    &*clock,
                    deadline_ms,
                    &mut received,
                    receive_budget,
                )
                .await?,
            )?;
            verify.process_tickets(
                read_record_async(
                    &mut *stream,
                    &*clock,
                    deadline_ms,
                    &mut received,
                    receive_budget,
                )
                .await?,
            )?;
            let (established, client_finish_wire, noop_wire) = verify.finish(
                read_record_async(
                    &mut *stream,
                    &*clock,
                    deadline_ms,
                    &mut received,
                    receive_budget,
                )
                .await?,
            )?;
            stream
                .write_all(&client_finish_wire, remaining_for(&*clock)?)
                .await?;
            stream
                .write_all(&noop_wire, remaining_for(&*clock)?)
                .await?;
            let noop_reply = read_record_async(
                &mut *stream,
                &*clock,
                deadline_ms,
                &mut received,
                receive_budget,
            )
            .await?;
            established.verify_noop(noop_reply, receive_budget)
        }
        .await;
        let core = match core_result {
            Ok(core) => core,
            Err(error) => {
                let _ = stream.close().await;
                return Err(error);
            }
        };
        let short = core.short.clone();
        let certificate_region = core.certificate_region;
        let certificate_version = core.certificate_version;
        Ok(Self {
            stream,
            clock,
            timeout,
            short,
            certificate_region,
            certificate_version,
            core,
        })
    }

    /// Seal and send one encrypted MMTLS application record containing a
    /// long-link frame.
    pub async fn send_application(
        &mut self,
        command: u32,
        sequence: u32,
        payload: &[u8],
    ) -> Result<()> {
        let bytes = self.core.seal_application(command, sequence, payload)?;
        self.stream.write_all(&bytes, self.timeout).await
    }

    /// Whether a partial encrypted record or decrypted long-link packet is
    /// already buffered. This lets callers distinguish data still in flight
    /// from a silent connection after a bounded poll.
    pub(crate) fn has_pending_application_data(&self) -> bool {
        !self.core.record_pending.is_empty() || !self.core.application_pending.pending.is_empty()
    }

    /// Bounded async wait for the next decrypted long-link packet. Partial
    /// encrypted records and application packets survive a timeout.
    pub async fn poll_application(&mut self, timeout: Duration) -> Result<Option<Longlink>> {
        ensure!(
            !timeout.is_zero() && timeout <= Duration::from_secs(120),
            "Invalid longlink poll timeout"
        );
        let timeout_ms = u64::try_from(timeout.as_millis())
            .unwrap_or(u64::MAX)
            .max(1);
        let deadline_ms = self.clock.monotonic_ms().saturating_add(timeout_ms);
        let mut bytes = vec![0u8; 65540];
        loop {
            if let Some(packet) = self.core.drain_pending_packet()? {
                return Ok(Some(packet));
            }
            let now = self.clock.monotonic_ms();
            if now >= deadline_ms {
                return Ok(None);
            }
            let remaining = Duration::from_millis(deadline_ms - now);
            match self.stream.read(&mut bytes, remaining).await? {
                ReadOutcome::Bytes(0) => anyhow::bail!("Empty transport stream read"),
                ReadOutcome::Bytes(n) => {
                    ensure!(n <= bytes.len(), "Transport stream read exceeded buffer");
                    self.core.push_pending_bytes(&bytes[..n])?;
                }
                ReadOutcome::TimedOut => return Ok(None),
                ReadOutcome::Eof => {
                    return Err(anyhow::Error::new(TransportError::Disconnected)
                        .context("MMTLS connection closed"));
                }
            }
        }
    }

    /// Best-effort graceful close of the underlying stream.
    pub async fn close(mut self) -> Result<()> {
        self.stream.close().await
    }
}
struct ServerHello {
    key_id: u32,
    point: Vec<u8>,
    region: u32,
    version: u32,
}
fn parse_server_hello(bytes: &[u8]) -> Result<ServerHello> {
    let mut top = Cursor::new(bytes);
    let mut b = Cursor::new(top.sized(4)?);
    top.end()?;
    ensure!(
        b.uint(1)? == 2 && b.take(2)? == VERSION.to_le_bytes() && b.uint(2)? == 0xc02b,
        "Unsupported ServerHello"
    );
    b.take(32)?;
    let mut e = Cursor::new(b.sized(4)?);
    b.end()?;
    let count = e.uint(1)?;
    let mut seen = std::collections::HashSet::new();
    let mut share = None;
    let mut cert = None;
    for _ in 0..count {
        let mut x = Cursor::new(e.sized(4)?);
        let kind = x.uint(2)?;
        ensure!(seen.insert(kind), "Duplicate extension");
        match kind {
            0x11 => {
                let id = x.uint(4)? as u32;
                let point = x.sized(2)?.to_vec();
                ensure!(point.len() == 65 && point[0] == 4, "Invalid ECDH point");
                x.end()?;
                share = Some((id, point));
            }
            0x13 => {
                let region = x.uint(4)? as u32;
                let version = x.uint(4)? as u32;
                x.end()?;
                cert = Some((region, version));
            }
            _ => {}
        }
    }
    e.end()?;
    let (key_id, point) = share.ok_or_else(|| anyhow::anyhow!("Missing ECDH selection"))?;
    let (region, version) = cert.ok_or_else(|| anyhow::anyhow!("Missing certificate selection"))?;
    Ok(ServerHello {
        key_id,
        point,
        region,
        version,
    })
}
fn parse_tickets(input: &[u8]) -> Result<Vec<Ticket>> {
    let mut top = Cursor::new(input);
    let mut b = Cursor::new(top.sized(4)?);
    top.end()?;
    ensure!(b.uint(1)? == 4, "Expected tickets");
    let count = b.uint(1)?;
    ensure!((1..=4).contains(&count), "Invalid ticket count");
    let mut out = vec![];
    for _ in 0..count {
        let mut t = Cursor::new(b.sized(4)?);
        let kind = t.uint(1)? as u8;
        let lifetime = t.uint(4)? as u32;
        t.sized(2)?;
        let reserved = t.uint(4)? as u32;
        let nonce = t.sized(2)?.to_vec();
        let opaque = t.sized(2)?.to_vec();
        t.end()?;
        ensure!(
            nonce.len() == 12 && !opaque.is_empty(),
            "Invalid shortlink ticket"
        );
        out.push(Ticket {
            kind,
            lifetime,
            reserved,
            nonce,
            opaque,
        });
    }
    b.end()?;
    Ok(out)
}
pub struct Longlink {
    pub command: u32,
    pub sequence: u32,
    pub payload: Vec<u8>,
}
struct LonglinkDecoder {
    pending: Vec<u8>,
    max_payload: usize,
}
impl Default for LonglinkDecoder {
    fn default() -> Self {
        Self {
            pending: Vec::new(),
            max_payload: crate::MAX_MESSAGE_BYTES,
        }
    }
}
impl LonglinkDecoder {
    fn feed(&mut self, bytes: &[u8]) -> Result<()> {
        ensure!(
            self.pending.len().saturating_add(bytes.len()) <= self.max_payload + 65540,
            "Longlink pending packet limit"
        );
        self.pending.extend_from_slice(bytes);
        Ok(())
    }
    fn next_packet(&mut self) -> Result<Option<Longlink>> {
        if self.pending.len() < 4 {
            return Ok(None);
        }
        let n = u32::from_be_bytes(self.pending[..4].try_into()?) as usize;
        ensure!(
            (16..=self.max_payload + 16).contains(&n),
            "Invalid longlink packet length"
        );
        if self.pending.len() >= 8 {
            ensure!(
                self.pending[4..8] == [0, 16, 0, 1],
                "Invalid longlink envelope"
            );
        }
        if self.pending.len() < n {
            return Ok(None);
        }
        let packet = unpack_longlink(&self.pending[..n])?;
        self.pending.drain(..n);
        Ok(Some(packet))
    }
}
pub fn pack_longlink(command: u32, sequence: u32, payload: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        payload.len() <= MAX_RECORD_PLAINTEXT - 16,
        "Longlink body too large"
    );
    longlink_envelope(command, sequence, payload)
}
fn longlink_envelope(command: u32, sequence: u32, payload: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        payload.len() <= crate::MAX_MESSAGE_BYTES,
        "Longlink body too large"
    );
    Ok([
        ((16 + payload.len()) as u32).to_be_bytes().to_vec(),
        0x10u16.to_be_bytes().to_vec(),
        1u16.to_be_bytes().to_vec(),
        command.to_be_bytes().to_vec(),
        sequence.to_be_bytes().to_vec(),
        payload.to_vec(),
    ]
    .concat())
}
pub fn unpack_longlink(input: &[u8]) -> Result<Longlink> {
    let mut c = Cursor::new(input);
    ensure!(
        c.uint(4)? == input.len() as u64 && c.uint(2)? == 0x10 && c.uint(2)? == 1,
        "Invalid longlink envelope"
    );
    let command = c.uint(4)? as u32;
    let sequence = c.uint(4)? as u32;
    let payload = c.take(input.len() - 16)?.to_vec();
    Ok(Longlink {
        command,
        sequence,
        payload,
    })
}

#[path = "mmtls_routes.rs"]
mod routes;
pub(crate) use routes::{validate_short_route, UnsupportedNativeRoute};
#[path = "mmtls_short.rs"]
mod short;
#[cfg(test)]
use short::prepare_short_exchange_at;
pub use short::short_exchange_async;
pub(crate) use short::short_exchange_raw_async;

fn early_hello_at(ticket: &Ticket, now: u32) -> Result<(Vec<u8>, Vec<u8>)> {
    ensure!(
        ticket.nonce.len() == 12 && !ticket.opaque.is_empty(),
        "Invalid short ticket"
    );
    let encoded = [
        vec![ticket.kind],
        ticket.lifetime.to_be_bytes().to_vec(),
        sized(&[])?,
        ticket.reserved.to_be_bytes().to_vec(),
        sized(&ticket.nonce)?,
        sized(&ticket.opaque)?,
    ]
    .concat();
    let ext = section(&[0x0fu16.to_be_bytes().to_vec(), vec![1], section(&encoded)].concat());
    let hello = section(
        &[
            vec![1],
            VERSION.to_le_bytes().to_vec(),
            vec![1],
            0xa8u16.to_be_bytes().to_vec(),
            random::<32>()?.to_vec(),
            now.to_be_bytes().to_vec(),
            section(&[vec![1], ext].concat()),
        ]
        .concat(),
    );
    let extensions = section(
        &[
            vec![8],
            section(
                &[
                    vec![1],
                    section(&[0x12u16.to_be_bytes().to_vec(), now.to_be_bytes().to_vec()].concat()),
                ]
                .concat(),
            ),
        ]
        .concat(),
    );
    Ok((hello, extensions))
}
fn decode_short_reply(
    input: &[u8],
    session: &ShortSession,
    hello: &[u8],
    extensions: &[u8],
) -> Result<Vec<u8>> {
    let mut c = Cursor::new(input);
    let mut records = vec![];
    while c.offset < input.len() {
        let h: [u8; 5] = c.take(5)?.try_into()?;
        ensure!(
            (0x15..=0x19).contains(&h[0]) && u16::from_be_bytes([h[1], h[2]]) == VERSION,
            "Invalid shortlink header"
        );
        records.push(Record {
            header: h,
            body: c.take(u16::from_be_bytes([h[3], h[4]]) as usize)?.to_vec(),
        });
    }
    ensure!(
        records.len() >= 4
            && records[0].header[0] == 0x16
            && records[1].header[0] == 0x16
            && records.last().unwrap().header[0] == 0x15
            && records[2..records.len() - 1]
                .iter()
                .all(|r| r.header[0] == 0x17),
        "Invalid shortlink sequence"
    );
    let server = &records[0];
    let mut top = Cursor::new(&server.body);
    let mut b = Cursor::new(top.sized(4)?);
    top.end()?;
    ensure!(
        b.uint(1)? == 2 && b.take(2)? == VERSION.to_le_bytes() && b.uint(2)? == 0xa8,
        "Unsupported shortlink selection"
    );
    b.take(32)?;
    let mut e = Cursor::new(b.sized(4)?);
    b.end()?;
    ensure!(e.uint(1)? == 0, "Unsupported shortlink extensions");
    e.end()?;
    let transcript = [hello, extensions, &server.body].concat();
    let keys = expand(
        &session.access_psk,
        &[b"handshake key expansion".as_slice(), &sha256(&transcript)].concat(),
        28,
    )?;
    let finish = signed_payload(&open(&records[1], &keys[..16], &keys[16..], 1)?, 0x14)?;
    let expected = hmac(
        &expand(&session.access_psk, b"server finished", 32)?,
        &sha256(&transcript),
    )?;
    ensure!(
        constant_time_eq(&finish, &expected),
        "Shortlink Finished failed"
    );
    let mut plain = vec![];
    for (i, r) in records[2..records.len() - 1].iter().enumerate() {
        plain.extend(open(r, &keys[..16], &keys[16..], i as u64 + 2)?);
        ensure!(
            plain.len() <= crate::MAX_MESSAGE_BYTES,
            "Shortlink plaintext too large"
        );
    }
    ensure!(
        open(
            records.last().unwrap(),
            &keys[..16],
            &keys[16..],
            records.len() as u64 - 1
        )? == section(&[0, 1, 1]),
        "Unexpected shortlink close"
    );
    Ok(plain)
}

#[cfg(test)]
#[path = "mmtls_tests.rs"]
pub(crate) mod tests;
