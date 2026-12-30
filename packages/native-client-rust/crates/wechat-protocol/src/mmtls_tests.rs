#[path = "mmtls/tests/application_tests.rs"]
mod application_tests;
#[test]
fn call_requests_reuse_only_tickets_younger_than_15_minutes_on_both_clocks() {
    use super::*;
    struct At(u64, Option<u64>);
    impl Clock for At {
        fn monotonic_ms(&self) -> u64 {
            self.0
        }
        fn unix_time_ms(&self) -> Result<u64> {
            self.1.context("no wall clock")
        }
    }
    let session = |lifetime: u32| ShortSession {
        access_psk: vec![0x42; 32],
        ticket: Ticket {
            kind: 1,
            lifetime,
            reserved: 0,
            nonce: vec![0; 12],
            opaque: vec![1],
        },
    };
    let (mono, wall) = (10_000u64, 1_700_000_000_000u64);
    let at = |mono_age: i64, wall_age: i64| {
        At(
            mono.saturating_add_signed(mono_age),
            Some(wall.saturating_add_signed(wall_age)),
        )
    };
    const LIMIT: i64 = 15 * 60 * 1000;
    let cache = ShortLinkCache::default();
    let fresh = |clock: At| cache.get_for_call("long.example", &clock).is_some();
    assert!(!fresh(at(0, 0)));
    cache.put_issued("long.example", session(7200), &at(0, 0));
    assert!(fresh(at(0, 0)));
    assert!(fresh(at(LIMIT - 1, LIMIT - 1)));
    // Either clock reaching the limit is enough: a monotonic clock that
    // paused during sleep, or a wall clock that stood still.
    assert!(!fresh(at(1_000, LIMIT)));
    assert!(!fresh(at(LIMIT, 1_000)));
    // So is a wall clock set back before the ticket was issued, or missing.
    assert!(!fresh(at(1_000, -1)));
    assert!(!fresh(At(mono, None)));
    assert!(cache.get_for_call("other.example", &at(0, 0)).is_none());
    // The call limit leaves the ticket cached for other requests.
    assert!(cache
        .get_at_ms("long.example", mono + LIMIT as u64)
        .is_some());
    // A shorter ticket lifetime still applies to calls.
    cache.put_issued("long.example", session(600), &at(0, 0));
    assert!(fresh(at(539_000, 539_000)));
    assert!(!fresh(at(540_000, 540_000)));
    // A ticket whose wall age is unknown is never used for a call.
    cache.put_issued("long.example", session(7200), &At(mono, None));
    assert!(!fresh(at(0, 0)));
    cache.put_at_ms("long.example", session(7200), mono);
    assert!(!fresh(at(0, 0)));
}
struct TestClock;
impl Clock for TestClock {
    fn monotonic_ms(&self) -> u64 {
        10_000
    }
    fn unix_time_ms(&self) -> Result<u64> {
        Ok(1_700_000_000_000)
    }
}
fn test_session(marker: u8) -> ShortSession {
    ShortSession {
        access_psk: vec![marker; 32],
        ticket: Ticket {
            kind: 1,
            lifetime: 7200,
            reserved: 0,
            nonce: vec![0; 12],
            opaque: vec![marker],
        },
    }
}
#[tokio::test]
async fn concurrent_misses_share_one_handshake() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let cache = std::sync::Arc::new(ShortLinkCache::default());
    let calls = std::sync::Arc::new(AtomicUsize::new(0));
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let cache = cache.clone();
        let calls = calls.clone();
        tasks.push(tokio::spawn(async move {
            cache
                .shared_handshake("long.example", &TestClock, || async {
                    calls.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    Ok(test_session(7))
                })
                .await
        }));
    }
    let mut generations = Vec::new();
    for task in tasks {
        let (session, generation) = task.await.unwrap().unwrap();
        assert_eq!(session.ticket.opaque, vec![7]);
        generations.push(generation);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(generations.iter().all(|g| *g == generations[0]));
}
#[tokio::test]
async fn leader_failure_wakes_waiters_without_retry_storm() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let cache = std::sync::Arc::new(ShortLinkCache::default());
    let calls = std::sync::Arc::new(AtomicUsize::new(0));
    let mut tasks = Vec::new();
    for _ in 0..4 {
        let cache = cache.clone();
        let calls = calls.clone();
        tasks.push(tokio::spawn(async move {
            cache
                .shared_handshake("long.example", &TestClock, || async {
                    calls.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    Err(anyhow::anyhow!("handshake failed"))
                })
                .await
        }));
    }
    for task in tasks {
        assert!(task.await.unwrap().is_err());
    }
    // One handshake total: waiters got the error, none retried.
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    // The next request may lead a fresh handshake.
    let (session, _) = cache
        .shared_handshake("long.example", &TestClock, || async { Ok(test_session(9)) })
        .await
        .unwrap();
    assert_eq!(session.ticket.opaque, vec![9]);
}
#[tokio::test]
async fn leader_cancellation_wakes_waiters() {
    let cache = std::sync::Arc::new(ShortLinkCache::default());
    let leader_cache = cache.clone();
    let leader = tokio::spawn(async move {
        leader_cache
            .shared_handshake("long.example", &TestClock, || async {
                tokio::time::sleep(Duration::from_secs(60)).await;
                Ok(test_session(1))
            })
            .await
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    let waiter_cache = cache.clone();
    let waiter = tokio::spawn(async move {
        waiter_cache
            .shared_handshake("long.example", &TestClock, || async { Ok(test_session(2)) })
            .await
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    leader.abort();
    let outcome = tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .expect("waiter must not hang after leader cancellation")
        .unwrap();
    assert!(outcome.is_err());
}
#[test]
fn stale_generation_neither_invalidates_nor_overwrites_newer_ticket() {
    let cache = ShortLinkCache::default();
    cache.put_issued("long.example", test_session(1), &TestClock);
    let (_, old_generation) = cache.get_at_ms("long.example", 10_000).unwrap();
    cache.put_issued("long.example", test_session(2), &TestClock);
    let (current, new_generation) = cache.get_at_ms("long.example", 10_000).unwrap();
    assert!(new_generation > old_generation);
    assert_eq!(current.ticket.opaque, vec![2]);
    // A late failure from the old generation keeps the newer ticket.
    cache.invalidate(old_generation);
    assert!(cache.get_at_ms("long.example", 10_000).is_some());
    // A late-finishing old handshake does not overwrite it either.
    let (used, used_generation) = cache.put_entry(
        old_generation,
        "long.example",
        test_session(1),
        10_000,
        None,
    );
    assert_eq!(used.ticket.opaque, vec![2]);
    assert_eq!(used_generation, new_generation);
    // Invalidating the current generation still clears it.
    cache.invalidate(new_generation);
    assert!(cache.get_at_ms("long.example", 10_000).is_none());
}
#[test]
fn short_requests_split_large_uploads_and_authenticate_the_close_sequence() {
    let session = ShortSession {
        access_psk: vec![0x42; 32],
        ticket: Ticket {
            kind: 1,
            lifetime: 3600,
            reserved: 0,
            nonce: vec![0x24; 12],
            opaque: vec![0x17; 32],
        },
    };
    for size in [0, 60_000, 98_400, 200_000] {
        let payload = vec![0xa5; size];
        let (hello, extensions, wire) = prepare_short_exchange_at(
            &session,
            "short.weixin.qq.com",
            "/cgi-bin/micromsg-bin/mmemojiupload",
            &payload,
            1_700_000_000,
        )
        .unwrap();
        let keys = expand(
            &session.access_psk,
            &[b"early data key expansion".as_slice(), &sha256(&hello)].concat(),
            28,
        )
        .unwrap();
        let mut cursor = Cursor::new(&wire);
        let mut records = Vec::new();
        while cursor.offset < wire.len() {
            let header: [u8; 5] = cursor.take(5).unwrap().try_into().unwrap();
            let length = u16::from_be_bytes([header[3], header[4]]) as usize;
            records.push(Record {
                header,
                body: cursor.take(length).unwrap().to_vec(),
            });
        }
        assert_eq!(records[0].header[0], 0x19);
        assert_eq!(records[0].body, hello);
        assert_eq!(
            open(&records[1], &keys[..16], &keys[16..], 1).unwrap(),
            extensions
        );
        let mut route = Vec::new();
        for (sequence, record) in records[2..records.len() - 1].iter().enumerate() {
            assert_eq!(record.header[0], 0x17);
            route.extend(open(record, &keys[..16], &keys[16..], sequence as u64 + 2).unwrap());
        }
        let expected = section(
            &[
                sized(b"/cgi-bin/micromsg-bin/mmemojiupload").unwrap(),
                sized(b"short.weixin.qq.com").unwrap(),
                section(&payload),
            ]
            .concat(),
        );
        assert_eq!(route, expected);
        let close = records.last().unwrap();
        assert_eq!(close.header[0], 0x15);
        assert_eq!(
            open(close, &keys[..16], &keys[16..], records.len() as u64 - 1).unwrap(),
            section(&[0, 1, 1])
        );
        assert!(open(close, &keys[..16], &keys[16..], records.len() as u64).is_err());
        if size <= 60_000 {
            assert_eq!(records.len(), 4);
        } else {
            assert!(records.len() > 4);
        }
    }
}

#[test]
fn fresh_handshake_secret_requires_the_selected_p256_width() {
    for wrong in [0, 28, 31, 33] {
        assert!(handshake_secret(&vec![1; wrong]).is_err());
    }
    assert_eq!(handshake_secret(&[1; 32]).unwrap(), sha256(&[1; 32]));
}
#[test]
fn zero_prefixed_p256_secret_authenticates_an_independent_server_record() {
    // Synthetic P256 private scalars 1 and 379. The shared coordinate and
    // record were calculated independently using Python cryptography,
    // hashlib and hmac. No account data or captured traffic is used.
    let own = Ecdh::from_private_for(Curve::P256, &[1]).unwrap();
    let peer = Ecdh::from_private_for(Curve::P256, &[1, 123]).unwrap();
    let shared = own.derive(&peer.public().unwrap()).unwrap();
    assert_eq!(
        hex::encode(&shared),
        "005543894af3d00ed7d740abdbd75c96b06877b787db5f70eea78b90a8d7c00a"
    );
    let keys = traffic(
        &handshake_secret(&shared).unwrap(),
        "handshake key expansion",
        b"synthetic client hellosynthetic server hello",
    )
    .unwrap();
    let wire = hex::decode("16f10400314bbd4e0fa2f28903e143496cf3f42dd756b3e792e8359afb180b5bfaff820fcb03742b63ba60e98e9e3ac32f99f851f031").unwrap();
    let record = Record {
        header: wire[..5].try_into().unwrap(),
        body: wire[5..].to_vec(),
    };
    assert_eq!(
        open(&record, &keys.server_key, &keys.server_iv, 1).unwrap(),
        b"synthetic server signature record"
    );
    assert!(open(&record, &keys.server_key, &keys.server_iv, 2).is_err());
    let mut tampered = record;
    *tampered.body.last_mut().unwrap() ^= 1;
    assert!(open(&tampered, &keys.server_key, &keys.server_iv, 1).is_err());
}
use super::*;
#[test]
fn longlink_frames_can_split_or_share_records_and_reject_bad_lengths_early() {
    let a = pack_longlink(24, 0, &6u32.to_be_bytes()).unwrap();
    let b = pack_longlink(1000000238, 23, &[2; 256]).unwrap();
    let both = [a.as_slice(), b.as_slice()].concat();
    for cut in 0..a.len() {
        let mut decoder = LonglinkDecoder::default();
        decoder.feed(&both[..cut]).unwrap();
        assert!(decoder.next_packet().unwrap().is_none());
        decoder.feed(&both[cut..]).unwrap();
        assert_eq!(decoder.next_packet().unwrap().unwrap().command, 24);
        assert_eq!(decoder.next_packet().unwrap().unwrap().sequence, 23);
        assert!(decoder.next_packet().unwrap().is_none());
    }
    for n in [0u32, 15, (crate::MAX_MESSAGE_BYTES + 17) as u32, u32::MAX] {
        let mut decoder = LonglinkDecoder::default();
        decoder.feed(&n.to_be_bytes()).unwrap();
        assert!(decoder.next_packet().is_err());
    }
    let mut invalid = a.clone();
    invalid[7] = 2;
    let mut decoder = LonglinkDecoder::default();
    decoder.feed(&invalid[..8]).unwrap();
    assert!(decoder.next_packet().is_err());
    let mut limited = LonglinkDecoder {
        pending: Vec::new(),
        max_payload: 128,
    };
    limited.feed(&b[..4]).unwrap();
    assert!(limited.next_packet().is_err());
    let payload = vec![7; 200_000];
    let large = [
        (payload.len() as u32 + 16).to_be_bytes().to_vec(),
        vec![0, 16, 0, 1],
        1000000121u32.to_be_bytes().to_vec(),
        9u32.to_be_bytes().to_vec(),
        payload.clone(),
    ]
    .concat();
    let mut decoder = LonglinkDecoder::default();
    for part in large.chunks(20_000) {
        decoder.feed(part).unwrap();
    }
    assert_eq!(decoder.next_packet().unwrap().unwrap().payload, payload);
}
#[test]
fn published_mmtls_vector() {
    let key = hex::decode("29b37affd98238fb0370c564d8fa992e").unwrap();
    let wire_nonce = hex::decode("36ee037a258fbb83ca1f9762").unwrap();
    let base = nonce(&wire_nonce, 1).unwrap();
    let plain = hex::decode(
        "0000002314002009d6fc43a65a48dd64e3b6846562d13752f5abc2cb254539906ecd429df71082",
    )
    .unwrap();
    let expected=hex::decode("16f1040037e4bdea652cd80a273fd2ef549df4c87c1083c23f658fcc2d4152d163bc809f35a56fd0f4a62caa138d765a086eec02e21704892a981cf7").unwrap();
    assert_eq!(seal(0x16, &plain, &key, &base, 1).unwrap(), expected);
    let r = Record {
        header: expected[..5].try_into().unwrap(),
        body: expected[5..].to_vec(),
    };
    assert_eq!(open(&r, &key, &base, 1).unwrap(), plain);
    assert!(open(&r, &key, &base, 2).is_err());
}
#[test]
fn hosts_restricted() {
    for s in [
        "localhost",
        "127.0.0.1",
        "long.weixin.qq.com.attacker.org",
        "-x.wechat.com",
        "x.wechat.com:80",
    ] {
        assert!(validate_host(s).is_err());
    }
    assert!(validate_host("long.weixin.qq.com").is_ok());
}
#[test]
fn malformed_envelopes() {
    assert!(unpack_longlink(&[]).is_err());
    assert!(parse_server_hello(&[0; 4]).is_err());
    let mut v = pack_longlink(6, 123, &[1, 2]).unwrap();
    v[3] ^= 1;
    assert!(unpack_longlink(&v).is_err());
}

/// Decrypt one client MMTLS short-link request and build an authenticated
/// synthetic MMTLS short-link reply for `reply_payload`.
pub(crate) fn handle_mock_short_exchange(
    session: &ShortSession,
    wire: &[u8],
    reply_payload: &[u8],
) -> Result<(String, String, Vec<u8>, Vec<u8>)> {
    let mut c = Cursor::new(wire);
    let mut records = Vec::new();
    while c.offset < wire.len() {
        let h: [u8; 5] = c.take(5)?.try_into()?;
        let n = u16::from_be_bytes([h[3], h[4]]) as usize;
        records.push(Record {
            header: h,
            body: c.take(n)?.to_vec(),
        });
    }
    ensure!(records.len() >= 4, "Shortlink request too short");
    let hello = &records[0].body;
    let early_keys = expand(
        &session.access_psk,
        &[b"early data key expansion".as_slice(), &sha256(hello)].concat(),
        28,
    )?;
    let extensions = open(&records[1], &early_keys[..16], &early_keys[16..], 1)?;
    let mut route_bytes = Vec::new();
    for (i, rec) in records[2..records.len() - 1].iter().enumerate() {
        route_bytes.extend(open(
            rec,
            &early_keys[..16],
            &early_keys[16..],
            i as u64 + 2,
        )?);
    }
    let close = open(
        records.last().unwrap(),
        &early_keys[..16],
        &early_keys[16..],
        records.len() as u64 - 1,
    )?;
    ensure!(close == section(&[0, 1, 1]), "Unexpected request close");
    let mut top = Cursor::new(&route_bytes);
    let mut route = Cursor::new(top.sized(4)?);
    top.end()?;
    let path = std::str::from_utf8(route.sized(2)?)?.to_string();
    let host = std::str::from_utf8(route.sized(2)?)?.to_string();
    let payload = route.sized(4)?.to_vec();
    route.end()?;

    let server_hello = section(
        &[
            vec![2],
            VERSION.to_le_bytes().to_vec(),
            0xa8u16.to_be_bytes().to_vec(),
            vec![0x55; 32],
            section(&[0]),
        ]
        .concat(),
    );
    let transcript = [
        hello.as_slice(),
        extensions.as_slice(),
        server_hello.as_slice(),
    ]
    .concat();
    let reply_keys = expand(
        &session.access_psk,
        &[b"handshake key expansion".as_slice(), &sha256(&transcript)].concat(),
        28,
    )?;
    let finish = hmac(
        &expand(&session.access_psk, b"server finished", 32)?,
        &sha256(&transcript),
    )?;
    let finish_body = section(&[vec![0x14], sized(&finish)?].concat());
    let mut out = Vec::new();
    out.extend(frame(0x16, &server_hello)?);
    out.extend(seal(
        0x16,
        &finish_body,
        &reply_keys[..16],
        &reply_keys[16..],
        1,
    )?);
    let mut seq = 2u64;
    if reply_payload.is_empty() {
        out.extend(seal(0x17, &[], &reply_keys[..16], &reply_keys[16..], seq)?);
        seq += 1;
    } else {
        for chunk in reply_payload.chunks(MAX_RECORD_PLAINTEXT) {
            out.extend(seal(
                0x17,
                chunk,
                &reply_keys[..16],
                &reply_keys[16..],
                seq,
            )?);
            seq += 1;
        }
    }
    out.extend(seal(
        0x15,
        &section(&[0, 1, 1]),
        &reply_keys[..16],
        &reply_keys[16..],
        seq,
    )?);
    Ok((path, host, payload, out))
}

pub(crate) fn async_session_for_test(
    stream: Box<dyn AsyncByteStream>,
    clock: Arc<dyn Clock>,
    key: Vec<u8>,
    iv: Vec<u8>,
) -> AsyncSession {
    let short = ShortSession {
        access_psk: vec![0x42; 32],
        ticket: Ticket {
            kind: 1,
            lifetime: 3600,
            reserved: 0,
            nonce: vec![0x24; 12],
            opaque: vec![0x17; 32],
        },
    };
    AsyncSession {
        stream,
        clock,
        timeout: Duration::from_secs(5),
        short: short.clone(),
        certificate_region: 1,
        certificate_version: 5,
        core: SessionCore {
            short,
            certificate_region: 1,
            certificate_version: 5,
            traffic: Traffic {
                client_key: key.clone(),
                server_key: key,
                client_iv: iv.clone(),
                server_iv: iv,
            },
            outgoing: 3,
            incoming: 5,
            record_pending: Vec::new(),
            application_pending: LonglinkDecoder::default(),
        },
    }
}

struct ScriptedClock(std::sync::atomic::AtomicU64);
impl Clock for ScriptedClock {
    fn monotonic_ms(&self) -> u64 {
        self.0.load(std::sync::atomic::Ordering::Acquire)
    }
    fn unix_time_ms(&self) -> Result<u64> {
        Ok(1_700_000_000_000 + self.monotonic_ms())
    }
}

enum StreamStep {
    Bytes(Vec<u8>),
    TimedOut,
}

struct ScriptedStream {
    steps: std::collections::VecDeque<StreamStep>,
    written: Arc<std::sync::Mutex<Vec<u8>>>,
    closed: Arc<std::sync::atomic::AtomicBool>,
}

impl AsyncByteStream for ScriptedStream {
    fn read<'a>(
        &'a mut self,
        buf: &'a mut [u8],
        _timeout: Duration,
    ) -> crate::transport::TransportFuture<'a, Result<ReadOutcome>> {
        let outcome = match self.steps.pop_front() {
            Some(StreamStep::Bytes(mut chunk)) => {
                let take = chunk.len().min(buf.len());
                buf[..take].copy_from_slice(&chunk[..take]);
                if take < chunk.len() {
                    chunk.drain(..take);
                    self.steps.push_front(StreamStep::Bytes(chunk));
                }
                ReadOutcome::Bytes(take)
            }
            Some(StreamStep::TimedOut) => ReadOutcome::TimedOut,
            None => ReadOutcome::Eof,
        };
        Box::pin(async move { Ok(outcome) })
    }

    fn write_all<'a>(
        &'a mut self,
        buf: &'a [u8],
        _timeout: Duration,
    ) -> crate::transport::TransportFuture<'a, Result<()>> {
        self.written.lock().unwrap().extend_from_slice(buf);
        Box::pin(async { Ok(()) })
    }

    fn close<'a>(&'a mut self) -> crate::transport::TransportFuture<'a, Result<()>> {
        self.closed
            .store(true, std::sync::atomic::Ordering::Release);
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn async_session_idle_timeout_keeps_partial_record_and_packet_bytes() {
    let first = pack_longlink(24, 0, &6u32.to_be_bytes()).unwrap();
    let second = pack_longlink(1000000006, u32::MAX, &[]).unwrap();
    let key = vec![1; 16];
    let iv = vec![2; 12];
    let r1 = seal(0x17, &first[..10], &key, &iv, 5).unwrap();
    let r2 = seal(0x17, &[first[10..].to_vec(), second].concat(), &key, &iv, 6).unwrap();
    let mut corrupt = seal(0x17, &first, &key, &iv, 7).unwrap();
    *corrupt.last_mut().unwrap() ^= 1;

    let written = Arc::new(std::sync::Mutex::new(Vec::new()));
    let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stream = ScriptedStream {
        steps: [
            StreamStep::Bytes(r1[..3].to_vec()),
            StreamStep::TimedOut,
            StreamStep::Bytes(r1[3..].to_vec()),
            StreamStep::Bytes(r2),
            StreamStep::Bytes(corrupt),
        ]
        .into_iter()
        .collect(),
        written: written.clone(),
        closed: closed.clone(),
    };
    let clock = Arc::new(ScriptedClock(std::sync::atomic::AtomicU64::new(100)));
    let mut session = async_session_for_test(Box::new(stream), clock, key, iv);

    session.send_application(6, u32::MAX, &[]).await.unwrap();
    assert!(!written.lock().unwrap().is_empty());
    assert!(session
        .poll_application(Duration::from_millis(50))
        .await
        .unwrap()
        .is_none());
    assert_eq!(session.core.record_pending.len(), 3);
    assert_eq!(
        session
            .poll_application(Duration::from_secs(1))
            .await
            .unwrap()
            .unwrap()
            .command,
        24
    );
    assert_eq!(
        session
            .poll_application(Duration::from_secs(1))
            .await
            .unwrap()
            .unwrap()
            .sequence,
        u32::MAX
    );
    assert!(session
        .poll_application(Duration::from_secs(1))
        .await
        .is_err());
    assert_eq!(session.core.incoming, 7);
    session.close().await.unwrap();
    assert!(closed.load(std::sync::atomic::Ordering::Acquire));
}

#[tokio::test]
async fn short_exchange_async_roundtrips_over_http_over_stream() {
    let session = ShortSession {
        access_psk: vec![0x42; 32],
        ticket: Ticket {
            kind: 1,
            lifetime: 3600,
            reserved: 0,
            nonce: vec![0x24; 12],
            opaque: vec![0x17; 32],
        },
    };
    let session_for_server = session.clone();
    struct ShortLinkServerStream {
        session: ShortSession,
        written: Vec<u8>,
        reply_bytes: Option<Vec<u8>>,
        offset: usize,
    }
    impl AsyncByteStream for ShortLinkServerStream {
        fn write_all<'a>(
            &'a mut self,
            buf: &'a [u8],
            _timeout: Duration,
        ) -> crate::transport::TransportFuture<'a, Result<()>> {
            self.written.extend_from_slice(buf);
            Box::pin(async { Ok(()) })
        }
        fn read<'a>(
            &'a mut self,
            buf: &'a mut [u8],
            _timeout: Duration,
        ) -> crate::transport::TransportFuture<'a, Result<ReadOutcome>> {
            if self.reply_bytes.is_none() {
                let sep = self
                    .written
                    .windows(4)
                    .position(|w| w == b"\r\n\r\n")
                    .expect("http header separator");
                let wire = &self.written[sep + 4..];
                let (path, host, payload, reply_wire) =
                    handle_mock_short_exchange(&self.session, wire, b"synthetic-short-reply")
                        .expect("valid shortlink request");
                assert_eq!(path, "/cgi-bin/micromsg-bin/heartbeat");
                assert_eq!(host, "short.weixin.qq.com");
                assert_eq!(payload, b"synthetic-short-req");
                let mut http = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    reply_wire.len()
                )
                .into_bytes();
                http.extend_from_slice(&reply_wire);
                self.reply_bytes = Some(http);
            }
            let data = self.reply_bytes.as_ref().unwrap();
            let outcome = if self.offset >= data.len() {
                ReadOutcome::Eof
            } else {
                let take = (data.len() - self.offset).min(buf.len());
                buf[..take].copy_from_slice(&data[self.offset..self.offset + take]);
                self.offset += take;
                ReadOutcome::Bytes(take)
            };
            Box::pin(async move { Ok(outcome) })
        }
        fn close<'a>(&'a mut self) -> crate::transport::TransportFuture<'a, Result<()>> {
            Box::pin(async { Ok(()) })
        }
    }
    struct ShortLinkServerTransport(ShortSession);
    impl StreamTransport for ShortLinkServerTransport {
        fn connect<'a>(
            &'a self,
            host: &'a str,
            port: u16,
            _timeout: Duration,
        ) -> crate::transport::TransportFuture<'a, Result<Box<dyn AsyncByteStream>>>
        {
            assert_eq!(host, "short.weixin.qq.com");
            assert_eq!(port, 80);
            let stream: Box<dyn AsyncByteStream> = Box::new(ShortLinkServerStream {
                session: self.0.clone(),
                written: Vec::new(),
                reply_bytes: None,
                offset: 0,
            });
            Box::pin(async move { Ok(stream) })
        }
    }

    let clock: Arc<dyn Clock> = Arc::new(ScriptedClock(std::sync::atomic::AtomicU64::new(500)));
    let transport = crate::transport::ProtocolTransport::from_streams(
        Arc::new(ShortLinkServerTransport(session_for_server)),
        clock.clone(),
    );
    let reply = short_exchange_async(
        &session,
        "short.weixin.qq.com",
        "/cgi-bin/micromsg-bin/heartbeat",
        b"synthetic-short-req",
        Duration::from_secs(5),
        &*transport.http,
        &*clock,
    )
    .await
    .unwrap();
    assert_eq!(reply, b"synthetic-short-reply");
}
