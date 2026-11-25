use arinc429_core::protocol::BinaryFrame;
use pico429::profile::ParsedProfile;
use pico429::telemetry::{CurrentValueTable, TelemetryRingBuffers};
use pico429::transport::scheduler::{ChannelSpeed, StreamScheduler};
use std::path::PathBuf;
use std::sync::Arc;

#[test]
fn test_scheduler_dynamic_credit_ceiling_and_watermarks() {
    let scheduler = StreamScheduler::new();

    // Default HighSpeed (100k)
    let ch0 = scheduler.channel(0).unwrap();
    let (credit, sent, consumed) = ch0.snapshot();
    assert_eq!(credit, 128);
    assert_eq!(sent, 0);
    assert_eq!(consumed, 0);

    // Switch Channel 1 to LowSpeed (12.5k)
    let ch1 = scheduler.channel(1).unwrap();
    ch1.set_speed(ChannelSpeed::Low12k5);
    let (credit1, _, _) = ch1.snapshot();
    assert_eq!(credit1, 32);
}

#[tokio::test]
async fn test_scheduler_sync_and_no_credit_leak() {
    let scheduler = StreamScheduler::new();
    let ch = scheduler.channel(2).unwrap();

    // 1. Explicit handshake baseline when firmware already handled 50,000 words and has 32 queued
    // Wait: simulate 100 free slots out of 128 -> 28 in-flight
    ch.sync_baseline(128, 100, 50_000);
    let (credit, sent, consumed) = ch.snapshot();
    assert_eq!(credit, 100);
    assert_eq!(sent, 28);
    assert_eq!(consumed, 50_000);

    // Firmware drains all 28 queued words
    ch.on_credit_update(128, 50_028);
    let (credit_after_drain, _, _) = ch.snapshot();
    assert_eq!(credit_after_drain, 128);

    // 2. Stale out-of-order STREAM_CREDIT (< 50_028) must be ignored without underflow
    ch.on_credit_update(120, 50_010);
    let (credit_after_stale, _, reported_after_stale) = ch.snapshot();
    assert_eq!(reported_after_stale, 50_028);
    assert_eq!(credit_after_stale, 128);

    // 3. Interleaved stream_words + reserve_raw_tx + rollback_raw_tx across multiple rounds
    for _ in 0..10 {
        ch.acquire_credit().await.unwrap();
    }
    let raw_epoch = ch.reserve_raw_tx();
    // Simulate firmware rejection -> rollback
    ch.rollback_raw_tx(raw_epoch);
    // Simulate successful raw tx
    let _ = ch.reserve_raw_tx();

    // Firmware reports all 11 consumed PLUS 1-word wait_push snapshot skew (12 total)
    ch.on_credit_update(128, 50_040);
    let (credit_healed, _, _) = ch.snapshot();
    assert_eq!(credit_healed, 128, "1-word skew must self-heal, never wrap to u32::MAX");

    // 4. Fill full 128 window and verify repeated rounds never leak credits
    for _ in 0..128 {
        ch.acquire_credit().await.unwrap();
    }
    assert_eq!(ch.snapshot().0, 0);
    ch.on_credit_update(128, 50_040 + 128);
    assert_eq!(ch.snapshot().0, 128);
}

#[tokio::test]
async fn test_scheduler_abort_interrupts_waiter_and_resets() {
    let scheduler = StreamScheduler::new();
    let ch = scheduler.channel(3).unwrap();

    ch.sync_baseline(128, 128, 1000);
    for _ in 0..128 {
        ch.acquire_credit().await.unwrap();
    }
    assert_eq!(ch.snapshot().0, 0);

    let sched_arc = Arc::new(scheduler);
    let sched_waiter = sched_arc.clone();
    let waiter = tokio::spawn(async move { sched_waiter.channel(3).unwrap().acquire_credit().await });

    tokio::task::yield_now().await;
    let new_epoch = sched_arc.abort_channel(3).unwrap();
    assert_eq!(new_epoch, 1);

    let waiter_res = tokio::time::timeout(std::time::Duration::from_millis(100), waiter)
        .await
        .expect("Abort must wake blocked acquire_credit immediately")
        .unwrap();
    assert!(waiter_res.is_err());

    // After firmware ABORT_TX ACK with authoritative total_handled = 1128
    sched_arc.channel(3).unwrap().reset_after_abort(128, 1128);
    let (credit_after, sent_after, consumed_after) = sched_arc.channel(3).unwrap().snapshot();
    assert_eq!(credit_after, 128);
    assert_eq!(sent_after, 0);
    assert_eq!(consumed_after, 1128);
    assert_eq!(sched_arc.channel(3).unwrap().acquire_credit().await.unwrap(), 1);
}

#[tokio::test]
async fn test_multichannel_independent_concurrency() {
    let scheduler = Arc::new(StreamScheduler::new());

    // Starve Channel 0 (available_slots = 0)
    scheduler.channel(0).unwrap().sync_baseline(128, 0, 0);

    // Channel 1 has full credits
    scheduler.channel(1).unwrap().sync_baseline(128, 128, 0);

    // Acquiring credit on Channel 1 must NOT be blocked by Channel 0
    let res = tokio::time::timeout(std::time::Duration::from_millis(50), async {
        scheduler.channel(1).unwrap().acquire_credit().await
    })
    .await;

    assert!(
        res.is_ok(),
        "Channel 1 should acquire credit immediately without cross-channel blocking"
    );
}

#[test]
fn test_current_value_table_o1_lookup() {
    let cvt = CurrentValueTable::new();

    // Create ARINC word: Label 0o310, data 0x12345
    let raw = arinc429_core::word::encode_word(0o310, 0x12345, 1, 2, "odd").unwrap();
    let frame = BinaryFrame::new_full(1, 0, 0, 100, 500_000, raw);

    cvt.update_from_frame(&frame);

    let val = cvt
        .get_label(0, 0o310)
        .expect("Label 0o310 should exist in CVT");
    assert_eq!(val.channel, 0);
    assert_eq!(val.label_octal, 0o310);
    assert_eq!(val.label_str, "310");
    assert_eq!(val.raw_word, raw);
    assert_eq!(val.data, 0x12345);
    assert_eq!(val.sdi, 1);
    assert_eq!(val.ssm, 2);
    assert!(val.parity_ok);
    assert_eq!(val.timestamp_us, 500_000);

    // Unreceived label returns None
    assert!(cvt.get_label(0, 0o270).is_none());
}

#[test]
fn test_cvt_atomic_u64_no_torn_read() {
    let cvt = Arc::new(CurrentValueTable::new());
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let cvt_w = cvt.clone();
    let stop_w = stop.clone();
    let writer = std::thread::spawn(move || {
        let mut i = 1u32;
        while !stop_w.load(std::sync::atomic::Ordering::Relaxed) {
            // Encode raw_word with label 0o310 in low byte and counter `i` in upper 24 bits,
            // and set timestamp_us = i so any torn read between word and ts is detected immediately.
            let raw = (i << 8) | 0x8C; // 0x8C = bit-reversed 0o310
            let frame = BinaryFrame::new_full(1, 0, 0, 0, i, raw);
            cvt_w.update_from_frame(&frame);
            i = i.wrapping_add(1).max(1);
        }
    });

    for _ in 0..50_000 {
        if let Some(val) = cvt.get_label(0, 0o310) {
            assert_eq!(
                val.raw_word >> 8,
                val.timestamp_us & 0x00FF_FFFF,
                "Torn read detected between raw_word and timestamp_us!"
            );
        }
    }

    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    writer.join().unwrap();
}

#[test]
fn test_invalid_channel_rejected_not_aliased() {
    let scheduler = StreamScheduler::new();
    assert!(scheduler.channel(12).is_none());
    assert!(scheduler.abort_channel(12).is_none());

    let cvt = CurrentValueTable::new();
    let raw = arinc429_core::word::encode_word(0o310, 0x12345, 0, 0, "odd").unwrap();
    let bad_frame = BinaryFrame::new_full(1, 12, 0, 1, 1234, raw);
    cvt.update_from_frame(&bad_frame);
    assert!(cvt.get_label(0, 0o310).is_none(), "ch=12 must not alias ch=0");
    assert!(cvt.get_label(12, 0o310).is_none());
    assert!(cvt.get_labels(12, None).is_empty());

    let buffers = TelemetryRingBuffers::new(16);
    buffers.push(bad_frame);
    assert_eq!(buffers.stats(0).total_received, 0, "ch=12 must not alias ch=0");
    assert_eq!(buffers.stats(12).total_received, 0);
    assert!(buffers.fetch(12, 10, None).is_empty());
}

#[test]
fn test_profile_accepts_shipped_global_and_rejects_legacy_filter() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let profiles_dir = manifest_dir.join("..").join("..").join("profiles");

    for name in [
        "avionics_bench.toml",
        "bit_loopback.toml",
        "default_silent.toml",
        "loopback_ch0_ch1.toml",
    ] {
        let p = profiles_dir.join(name);
        let parsed = ParsedProfile::from_file(&p)
            .unwrap_or_else(|e| panic!("Shipped profile {:?} failed to parse: {}", p, e));
        assert!(!parsed.name.is_empty());
    }

    let legacy_toml = r#"
[profile]
name = "Legacy"

[channel.0]
direction = "RX"
speed = "high"
filter = ["ALLOW 310"]
"#;
    let err = legacy_toml.parse::<ParsedProfile>().unwrap_err();
    let msg = format!("{:#}", err);
    assert!(
        msg.contains("unknown field"),
        "Expected unknown field error for legacy filter syntax, got: {}",
        msg
    );
}

#[test]
fn test_telemetry_ring_buffer_overwrites() {
    let buffers = TelemetryRingBuffers::new(10);

    for i in 0..25 {
        let frame = BinaryFrame::new_full(1, 0, 0, i as u16, i * 100, 0x12345678);
        buffers.push(frame);
    }

    let stats = buffers.stats(0);
    assert_eq!(stats.total_received, 25);
    assert_eq!(stats.dropped_overwrites, 15);

    let fetched = buffers.fetch(0, 10, None);
    assert_eq!(fetched.len(), 10);
    // Most recent frame should be seq 24
    assert_eq!(fetched[0].seq_num, 24);
}
