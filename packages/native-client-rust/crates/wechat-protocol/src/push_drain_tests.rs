use super::*;
use crate::{
    mmtls,
    transport::{AsyncByteStream, Clock, ReadOutcome, TransportFuture},
};
use std::sync::{
    atomic::{AtomicU64, AtomicUsize, Ordering},
    Mutex,
};

struct DrainClock(AtomicU64);

impl Clock for DrainClock {
    fn monotonic_ms(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }

    fn unix_time_ms(&self) -> Result<u64> {
        Ok(1_700_000_000_000 + self.monotonic_ms())
    }
}

enum DrainStep {
    Bytes(Vec<u8>),
    TimedOut,
    Eof,
}

struct DrainStream {
    reads: VecDeque<DrainStep>,
    writes: Arc<Mutex<Vec<Vec<u8>>>>,
    clock: Arc<DrainClock>,
    advance_ms_per_read: u64,
    reads_seen: Arc<AtomicUsize>,
}

impl AsyncByteStream for DrainStream {
    fn read<'a>(
        &'a mut self,
        buf: &'a mut [u8],
        _timeout: Duration,
    ) -> TransportFuture<'a, Result<ReadOutcome>> {
        self.reads_seen.fetch_add(1, Ordering::AcqRel);
        self.clock
            .0
            .fetch_add(self.advance_ms_per_read, Ordering::AcqRel);
        let outcome = match self.reads.pop_front() {
            Some(DrainStep::Bytes(mut chunk)) => {
                let take = chunk.len().min(buf.len());
                buf[..take].copy_from_slice(&chunk[..take]);
                if take < chunk.len() {
                    chunk.drain(..take);
                    self.reads.push_front(DrainStep::Bytes(chunk));
                }
                ReadOutcome::Bytes(take)
            }
            Some(DrainStep::TimedOut) | None => ReadOutcome::TimedOut,
            Some(DrainStep::Eof) => ReadOutcome::Eof,
        };
        Box::pin(async move { Ok(outcome) })
    }

    fn write_all<'a>(
        &'a mut self,
        buf: &'a [u8],
        _timeout: Duration,
    ) -> TransportFuture<'a, Result<()>> {
        self.writes.lock().unwrap().push(buf.to_vec());
        Box::pin(async { Ok(()) })
    }

    fn close<'a>(&'a mut self) -> TransportFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }
}

fn sealed_longlink(command: u32, sequence: u32, payload: &[u8], record_sequence: u64) -> Vec<u8> {
    let frame = mmtls::pack_longlink(command, sequence, payload).unwrap();
    mmtls::seal(0x17, &frame, &[0x11; 16], &[0x22; 12], record_sequence).unwrap()
}

fn notification_step(selector: u32, record_sequence: u64) -> DrainStep {
    DrainStep::Bytes(sealed_longlink(
        SYNC_NOTIFY_COMMAND,
        0,
        &selector.to_be_bytes(),
        record_sequence,
    ))
}

fn noop_reply_step(record_sequence: u64) -> DrainStep {
    DrainStep::Bytes(sealed_longlink(
        REPLY_OFFSET + NOOP,
        NOOP_SEQUENCE,
        &[],
        record_sequence,
    ))
}

type OverdueConnection = (
    AsyncConnection,
    Arc<DrainClock>,
    Arc<Mutex<Vec<Vec<u8>>>>,
    Arc<AtomicUsize>,
);

fn overdue_connection(steps: Vec<DrainStep>, advance_ms_per_read: u64) -> OverdueConnection {
    let clock = Arc::new(DrainClock(AtomicU64::new(20_000)));
    let writes = Arc::new(Mutex::new(Vec::new()));
    let reads_seen = Arc::new(AtomicUsize::new(0));
    let stream = DrainStream {
        reads: steps.into(),
        writes: writes.clone(),
        clock: clock.clone(),
        advance_ms_per_read,
        reads_seen: reads_seen.clone(),
    };
    let session = mmtls::tests::async_session_for_test(
        Box::new(stream),
        clock.clone(),
        vec![0x11; 16],
        vec![0x22; 12],
    );
    let connection = AsyncConnection {
        session,
        clock: clock.clone(),
        timeout: Duration::from_secs(5),
        sequence: 1,
        last_keepalive_ms: 1_000,
        inbox: Inbox {
            pending: VecDeque::new(),
            noop_sent_ms: Some(1_000),
        },
    };
    (connection, clock, writes, reads_seen)
}

#[tokio::test]
async fn overdue_keepalive_drain_finds_reply_behind_notifications() {
    let (mut connection, _, writes, _) = overdue_connection(
        vec![
            notification_step(2, 5),
            notification_step(4, 6),
            notification_step(1, 7),
            noop_reply_step(8),
        ],
        0,
    );

    let notification = connection
        .poll(Duration::from_secs(1))
        .await
        .unwrap()
        .unwrap();

    assert_eq!(
        notification,
        Notification {
            command: SYNC_NOTIFY_COMMAND,
            selector: 7,
        }
    );
    assert!(connection.inbox.noop_sent_ms.is_none());
    assert!(connection.inbox.pending.is_empty());
    assert!(writes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn overdue_keepalive_drain_defers_at_frame_limit_without_losing_reply() {
    let mut steps = (0..65)
        .map(|index| {
            notification_step(
                if index % 2 == 0 { 2 } else { 4 },
                5 + u64::try_from(index).unwrap(),
            )
        })
        .collect::<Vec<_>>();
    steps.push(noop_reply_step(70));
    let (mut connection, clock, writes, reads_seen) = overdue_connection(steps, 0);
    // Normal backlog inside the 60-second absolute deadline still drains
    // across calls and finds the reply.
    clock.0.store(59_000, Ordering::Release);

    let first = connection
        .poll(Duration::from_secs(1))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.selector, 6);
    assert_eq!(connection.inbox.noop_sent_ms, Some(1_000));
    assert_eq!(reads_seen.load(Ordering::Acquire), 64);

    let second = connection
        .poll(Duration::from_secs(1))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second.selector, 2);
    // The old NOOP reply was found and cleared; because the 30-second send
    // interval had also elapsed, keepalive immediately sent a fresh NOOP.
    assert_eq!(connection.inbox.noop_sent_ms, Some(59_000));
    assert_eq!(writes.lock().unwrap().len(), 1);
    assert_eq!(reads_seen.load(Ordering::Acquire), 66);
}

#[tokio::test]
async fn overdue_keepalive_drain_is_time_bounded_under_continuous_frames() {
    let steps = (0..10)
        .map(|index| notification_step(2, 5 + u64::try_from(index).unwrap()))
        .collect();
    let (mut connection, clock, _, reads_seen) = overdue_connection(steps, 60);

    for expected_reads in [2, 4] {
        let notification = connection
            .poll(Duration::from_secs(1))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(notification.selector, 2);
        assert_eq!(connection.inbox.noop_sent_ms, Some(1_000));
        assert_eq!(reads_seen.load(Ordering::Acquire), expected_reads);
    }
    assert_eq!(clock.monotonic_ms(), 20_240);
}

#[tokio::test]
async fn overdue_keepalive_drain_waits_for_a_partial_reply() {
    let reply = sealed_longlink(REPLY_OFFSET + NOOP, NOOP_SEQUENCE, &[], 5);
    let (first, rest) = reply.split_at(7);
    let (mut connection, _, _, _) = overdue_connection(
        vec![
            DrainStep::Bytes(first.to_vec()),
            DrainStep::TimedOut,
            DrainStep::TimedOut,
            DrainStep::Bytes(rest.to_vec()),
            DrainStep::TimedOut,
        ],
        0,
    );

    assert!(connection
        .poll(Duration::from_secs(1))
        .await
        .unwrap()
        .is_none());
    assert_eq!(connection.inbox.noop_sent_ms, Some(1_000));

    assert!(connection
        .poll(Duration::from_secs(1))
        .await
        .unwrap()
        .is_none());
    assert!(connection.inbox.noop_sent_ms.is_none());
}

#[tokio::test]
async fn stalled_partial_keepalive_reply_times_out_at_absolute_deadline() {
    let reply = sealed_longlink(REPLY_OFFSET + NOOP, NOOP_SEQUENCE, &[], 5);
    let (first, _) = reply.split_at(7);
    let (mut connection, clock, _, reads_seen) = overdue_connection(
        vec![
            DrainStep::Bytes(first.to_vec()),
            DrainStep::TimedOut,
            DrainStep::TimedOut,
        ],
        0,
    );

    assert!(connection
        .poll(Duration::from_secs(1))
        .await
        .unwrap()
        .is_none());
    assert_eq!(connection.inbox.noop_sent_ms, Some(1_000));
    let reads_before_deadline = reads_seen.load(Ordering::Acquire);

    clock.0.store(61_000, Ordering::Release);
    let error = connection.poll(Duration::from_secs(1)).await.unwrap_err();

    assert!(format!("{error:#}").contains("Native keepalive timed out"));
    assert_eq!(connection.inbox.noop_sent_ms, Some(1_000));
    assert_eq!(reads_seen.load(Ordering::Acquire), reads_before_deadline);
}

#[tokio::test]
async fn continuous_notifications_without_noop_reply_time_out_at_absolute_deadline() {
    let steps = (0..10)
        .map(|index| notification_step(2, 5 + u64::try_from(index).unwrap()))
        .collect();
    let (mut connection, clock, _, reads_seen) = overdue_connection(steps, 10_000);

    for _ in 0..4 {
        let notification = connection
            .poll(Duration::from_secs(1))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(notification.selector, 2);
        assert_eq!(connection.inbox.noop_sent_ms, Some(1_000));
    }
    assert_eq!(clock.monotonic_ms(), 60_000);
    assert_eq!(reads_seen.load(Ordering::Acquire), 4);

    let error = connection.poll(Duration::from_secs(1)).await.unwrap_err();

    assert!(format!("{error:#}").contains("Native keepalive timed out"));
    assert_eq!(connection.inbox.noop_sent_ms, Some(1_000));
    assert_eq!(reads_seen.load(Ordering::Acquire), 5);
}

#[tokio::test]
async fn overdue_keepalive_drain_propagates_close_and_parse_errors() {
    let (mut closed, _, _, _) = overdue_connection(vec![DrainStep::Eof], 0);
    let error = closed.poll(Duration::from_secs(1)).await.unwrap_err();
    assert!(format!("{error:#}").contains("MMTLS connection closed"));

    let (mut malformed, _, _, _) = overdue_connection(vec![DrainStep::Bytes(vec![0; 6])], 0);
    let error = malformed.poll(Duration::from_secs(1)).await.unwrap_err();
    assert!(format!("{error:#}").contains("Unexpected MMTLS header"));

    let invalid_reply =
        DrainStep::Bytes(sealed_longlink(REPLY_OFFSET + NOOP, NOOP_SEQUENCE, &[1], 5));
    let (mut invalid, _, _, _) = overdue_connection(vec![invalid_reply], 0);
    let error = invalid.poll(Duration::from_secs(1)).await.unwrap_err();
    assert!(format!("{error:#}").contains("Invalid keepalive reply"));
}

#[tokio::test]
async fn overdue_keepalive_without_arrived_data_still_times_out() {
    let (mut connection, _, _, _) = overdue_connection(vec![DrainStep::TimedOut], 0);

    let error = connection.poll(Duration::from_secs(1)).await.unwrap_err();

    assert!(format!("{error:#}").contains("Native keepalive timed out"));
    assert_eq!(connection.inbox.noop_sent_ms, Some(1_000));
}

fn synthetic_push_state() -> AccountState {
    AccountState {
        schema: 1,
        device: crate::DeviceProfile {
            device_id: [b"A".as_slice(), &[1; 15]].concat(),
            device_type: "UnifiedPCLinux x86_64".into(),
            client_version: -227271398,
        },
        uin: 42,
        own_username: "synthetic_push".into(),
        cookie: vec![],
        session_key: vec![0x33; 16],
        request_key: vec![0x44; 24],
        response_key: vec![0x55; 24],
        auto_auth_key: vec![],
        key_info: vec![],
        database_password: vec![],
        auth_snapshot: Default::default(),
        long_host: "long.weixin.qq.com".into(),
        short_host: "short.weixin.qq.com".into(),
    }
}

fn heartbeat_reply_step(state: &AccountState, record_sequence: u64) -> DrainStep {
    use crate::protobuf as p;

    let plain = p::message(&[p::bytes(1, &p::uint(1, 0)), p::uint(2, 60), p::uint(3, 0)]).unwrap();
    let cipher =
        crate::crypto::envelope_seal(&plain, &state.response_key, b"", [0x77; 12]).unwrap();
    let cookie = b"ck";
    let mut tail = Vec::new();
    for value in [518u64, plain.len() as u64, plain.len() as u64, 0, 0] {
        tail.extend(p::varint(value));
    }
    let header_size = 10 + cookie.len() + tail.len();
    let flags = (13u16 << 12) | ((cookie.len() as u16) << 8) | ((header_size as u16) << 2) | 2;
    let mut envelope = flags.to_le_bytes().to_vec();
    envelope.extend(0i32.to_be_bytes());
    envelope.extend(state.uin.to_be_bytes());
    envelope.extend(cookie);
    envelope.extend(tail);
    envelope.extend(cipher);
    DrainStep::Bytes(sealed_longlink(
        REPLY_OFFSET + 238,
        1,
        &envelope,
        record_sequence,
    ))
}

#[tokio::test]
async fn overdue_keepalive_drain_runs_for_rpc_and_send_one_way() {
    let mut state = synthetic_push_state();
    let (mut rpc_connection, _, rpc_writes, _) = overdue_connection(
        vec![
            notification_step(2, 5),
            noop_reply_step(6),
            heartbeat_reply_step(&state, 7),
        ],
        0,
    );
    let heartbeat = rpc_connection
        .heartbeat_guarded(&mut state, &[], || Ok(()))
        .await
        .unwrap();
    assert_eq!(heartbeat.next_interval, 60);
    assert!(rpc_connection.inbox.noop_sent_ms.is_none());
    assert_eq!(rpc_connection.inbox.pending.len(), 1);
    assert_eq!(rpc_writes.lock().unwrap().len(), 1);

    let (mut send_connection, _, send_writes, _) =
        overdue_connection(vec![notification_step(4, 5), noop_reply_step(6)], 0);
    let sequence = send_connection
        .send_one_way_guarded(123, &[1], || Ok(()))
        .await
        .unwrap();
    assert_eq!(sequence, 1);
    assert!(send_connection.inbox.noop_sent_ms.is_none());
    assert_eq!(send_connection.inbox.pending.len(), 1);
    assert_eq!(send_writes.lock().unwrap().len(), 1);
}
