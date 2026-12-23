//! Deterministic byte-fuzzing and async transport chaos tests for `adapters` (`LossyLines`,
//! `read_lossy_capped_line`, bounded stdin framing, and `JsonProc`).

use super::{
    read_lossy_capped_line, JsonProc, LossyLines, MAX_STDERR_LINE_BYTES, STDIN_QUEUE_CAPACITY,
};
use serde_json::{json, Value};
use std::io::ErrorKind;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWriteExt, BufReader, ReadBuf};
use tokio::sync::mpsc;

/// Deterministic SplitMix64 PRNG (zero external crates).
struct ChaosRng(u64);

impl ChaosRng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn gen_range(&mut self, upper: usize) -> usize {
        debug_assert!(upper > 0);
        (self.next_u64() % (upper as u64)) as usize
    }

    fn gen_bool(&mut self, num: u64, den: u64) -> bool {
        (self.next_u64() % den) < num
    }
}

/// Cross-platform in-memory `AsyncRead` that slices bytes into deterministic `1..=17`-byte chunks
/// and optionally yields `Poll::Pending` between chunks to exercise async boundary reassembly.
struct ChunkedReader {
    data: Vec<u8>,
    pos: usize,
    chunk_sizes: Vec<usize>,
    chunk_idx: usize,
    yield_every: usize,
    polls: usize,
}

impl ChunkedReader {
    fn new(data: Vec<u8>, chunk_sizes: Vec<usize>, yield_every: usize) -> Self {
        Self {
            data,
            pos: 0,
            chunk_sizes,
            chunk_idx: 0,
            yield_every,
            polls: 0,
        }
    }
}

impl AsyncRead for ChunkedReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if this.pos >= this.data.len() {
            return Poll::Ready(Ok(()));
        }
        this.polls += 1;
        if this.yield_every > 0 && this.polls % this.yield_every == 0 {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        let want = if this.chunk_sizes.is_empty() {
            1
        } else {
            let sz = this.chunk_sizes[this.chunk_idx % this.chunk_sizes.len()].max(1);
            this.chunk_idx += 1;
            sz
        };
        let avail = (this.data.len() - this.pos).min(want).min(buf.remaining());
        buf.put_slice(&this.data[this.pos..this.pos + avail]);
        this.pos += avail;
        Poll::Ready(Ok(()))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LineDelim {
    Lf,
    CrLf,
    Eof,
}

struct FuzzRecord {
    /// Bytes of the line body excluding the terminating `\n` (and excluding the `\r` of `CrLf`).
    body: Vec<u8>,
    delim: LineDelim,
    /// When `Some((seq, tag))`, this record is a valid JSON frame that must parse intact.
    json_sentinel: Option<(usize, String)>,
    /// True when `body` deliberately contains at least one invalid UTF-8 byte sequence.
    has_invalid_utf8: bool,
}

/// Curated hostile UTF-8 byte sequences: invalid raw bytes, overlong encodings, UTF-16 surrogates,
/// out-of-range codepoints, and truncated 2/3/4-byte sequences.
const INVALID_UTF8_FRAGMENTS: &[&[u8]] = &[
    &[0x80],                         // stray continuation
    &[0xBF],                         // stray continuation
    &[0xFE],                         // never valid in UTF-8
    &[0xFF],                         // never valid in UTF-8
    &[0xFF, 0xFE, 0x80],             // burst of invalid bytes
    &[0xC0, 0xAF],                   // overlong '/'
    &[0xC1, 0xBF],                   // overlong 2-byte
    &[0xE0, 0x80, 0xAF],             // overlong 3-byte '/'
    &[0xF0, 0x80, 0x80, 0xAF],       // overlong 4-byte '/'
    &[0xED, 0xA0, 0x80],             // lone high surrogate U+D800
    &[0xED, 0xBF, 0xBF],             // lone low surrogate U+DFFF
    &[0xED, 0xA0, 0xBD, 0xED, 0xB8, 0x80], // surrogate pair in CESU-8
    &[0xF4, 0x90, 0x80, 0x80],       // > U+10FFFF
    &[0xF5, 0x80, 0x80, 0x80],       // invalid 4-byte lead
    &[0xC2],                         // truncated 2-byte
    &[0xE2, 0x82],                   // truncated 3-byte
    &[0xF0, 0x9F, 0x92],             // truncated 4-byte
];

/// Valid multi-byte UTF-8 fragments (2-byte, 3-byte, 4-byte) to test chunk-boundary reassembly.
const VALID_UTF8_FRAGMENTS: &[&[u8]] = &[
    b"ascii",
    "\u{00E9}".as_bytes(), // 2-byte UTF-8
    "\u{20AC}".as_bytes(), // 3-byte UTF-8
    "\u{1F680}".as_bytes(), // 4-byte UTF-8
];

fn random_garbage_body(rng: &mut ChaosRng, max_parts: usize) -> Vec<u8> {
    let parts = 1 + rng.gen_range(max_parts.max(1));
    let mut body = Vec::new();
    for _ in 0..parts {
        match rng.gen_range(6) {
            0 | 1 => {
                let frag = INVALID_UTF8_FRAGMENTS[rng.gen_range(INVALID_UTF8_FRAGMENTS.len())];
                body.extend_from_slice(frag);
            }
            2 => {
                let frag = VALID_UTF8_FRAGMENTS[rng.gen_range(VALID_UTF8_FRAGMENTS.len())];
                body.extend_from_slice(frag);
            }
            3 => {
                // Embedded NULs and control bytes (never '\n').
                body.push(0x00);
                body.extend_from_slice(b"nul");
                body.push(0x00);
            }
            4 => {
                // Bare CR mid-line or repeated CRs.
                body.push(b'\r');
                if rng.gen_bool(1, 2) {
                    body.extend_from_slice(b"mid");
                }
            }
            _ => {
                // Raw high byte 0x80..=0xFF.
                let b = 0x80u8.wrapping_add(rng.gen_range(128) as u8);
                body.push(b);
            }
        }
    }
    body
}

fn build_fuzz_stream(rng: &mut ChaosRng, allow_overlong_lines: bool) -> (Vec<u8>, Vec<FuzzRecord>) {
    let count = 16 + rng.gen_range(25);
    let mut records: Vec<FuzzRecord> = Vec::with_capacity(count);
    let mut json_seq = 0usize;
    let mut force_json_next = false;

    for idx in 0..count {
        let is_last = idx + 1 == count;
        let pick = if force_json_next {
            force_json_next = false;
            0
        } else {
            rng.gen_range(if allow_overlong_lines { 6 } else { 5 })
        };

        let (body, json_sentinel) = match pick {
            0 => {
                // Valid JSON line (also forced right after garbage to verify framing recovery).
                json_seq += 1;
                let tag = format!("frame-{json_seq}-\u{00E9}\u{20AC}\u{1F680}");
                let line = json!({"seq": json_seq, "ok": true, "tag": &tag}).to_string();
                (line.into_bytes(), Some((json_seq, tag)))
            }
            1 | 2 => {
                let b = random_garbage_body(rng, 8);
                force_json_next = true;
                (b, None)
            }
            3 => {
                // Empty line (skipped as Eof on the last record because empty EOF yields None).
                if is_last {
                    (b"tail\r".to_vec(), None)
                } else {
                    (Vec::new(), None)
                }
            }
            4 => {
                // Mixed valid JSON prefix interrupted by invalid UTF-8 and NULs.
                let mut b = br#"{"broken":"#.to_vec();
                b.extend_from_slice(&random_garbage_body(rng, 5));
                force_json_next = true;
                (b, None)
            }
            _ => {
                // Deliberately overlong line (100..=420 bytes) with mixed UTF-8 and invalid bytes.
                let mut b = Vec::new();
                let target_len = 100 + rng.gen_range(320);
                while b.len() < target_len {
                    b.extend_from_slice(&random_garbage_body(rng, 4));
                }
                force_json_next = true;
                (b, None)
            }
        };

        let has_invalid_utf8 = std::str::from_utf8(&body).is_err();

        let delim = if is_last {
            match rng.gen_range(3) {
                0 => LineDelim::Lf,
                1 => LineDelim::CrLf,
                _ if !body.is_empty() => LineDelim::Eof,
                _ => LineDelim::Lf,
            }
        } else if rng.gen_bool(1, 2) {
            LineDelim::CrLf
        } else {
            LineDelim::Lf
        };

        records.push(FuzzRecord {
            body,
            delim,
            json_sentinel,
            has_invalid_utf8,
        });
    }

    let mut raw = Vec::new();
    for rec in &records {
        raw.extend_from_slice(&rec.body);
        match rec.delim {
            LineDelim::Lf => raw.push(b'\n'),
            LineDelim::CrLf => raw.extend_from_slice(b"\r\n"),
            LineDelim::Eof => {}
        }
    }
    (raw, records)
}

fn expected_lossy_line(rec: &FuzzRecord) -> String {
    let mut wire = rec.body.clone();
    match rec.delim {
        LineDelim::Lf => {
            if wire.last() == Some(&b'\r') {
                wire.pop();
            }
        }
        LineDelim::CrLf => {
            // `\r\n` strips the `\n` and the `\r` we appended; any preceding `\r` in `body` stays.
        }
        LineDelim::Eof => {
            // No trailing `\n` on the wire, so trailing `\r` in `body` is preserved.
        }
    }
    String::from_utf8_lossy(&wire).into_owned()
}

fn expected_capped_line(rec: &FuzzRecord, max_bytes: usize) -> String {
    let mut wire = rec.body.clone();
    if rec.delim == LineDelim::CrLf {
        wire.push(b'\r');
    }
    wire.truncate(wire.len().min(max_bytes));
    if wire.last() == Some(&b'\r') {
        wire.pop();
    }
    String::from_utf8_lossy(&wire).into_owned()
}

#[tokio::test]
async fn chaos_lossy_lines_non_utf8_and_framing_fuzz_128_seeds() {
    let mut total_lines = 0usize;
    let mut total_json_sentinels = 0usize;
    let mut total_invalid_utf8_lines = 0usize;

    for seed in 0..128u64 {
        let mut rng = ChaosRng::new(seed ^ 0xA11C_E001_5EED_0001);
        let (raw, records) = build_fuzz_stream(&mut rng, false);
        let chunk_sizes: Vec<usize> = (0..19).map(|_| 1 + rng.gen_range(17)).collect();
        let buf_cap = 4 + rng.gen_range(61);
        let yield_every = if rng.gen_bool(2, 3) {
            2 + rng.gen_range(6)
        } else {
            0
        };

        let reader = ChunkedReader::new(raw, chunk_sizes, yield_every);
        let mut lines = LossyLines::new(BufReader::with_capacity(buf_cap, reader));

        let mut actual = Vec::new();
        while let Some(line) = lines
            .next_line()
            .await
            .unwrap_or_else(|e| panic!("seed={seed}: LossyLines::next_line failed: {e}"))
        {
            actual.push(line);
        }
        // Repeated poll after EOF must stay clean None.
        assert_eq!(
            lines
                .next_line()
                .await
                .unwrap_or_else(|e| panic!("seed={seed}: post-EOF poll failed: {e}")),
            None,
            "seed={seed}: post-EOF poll must return None"
        );

        assert_eq!(
            actual.len(),
            records.len(),
            "seed={seed}: line count mismatch"
        );

        for (i, (got, rec)) in actual.iter().zip(records.iter()).enumerate() {
            let expected = expected_lossy_line(rec);
            assert_eq!(
                got, &expected,
                "seed={seed}, line={i}: decoded line mismatch"
            );
            if rec.has_invalid_utf8 {
                assert!(
                    got.contains('\u{FFFD}'),
                    "seed={seed}, line={i}: invalid UTF-8 line must contain replacement char, got={got:?}"
                );
                total_invalid_utf8_lines += 1;
            }
            if let Some((seq, tag)) = rec.json_sentinel.as_ref() {
                let parsed: Value = serde_json::from_str(got).unwrap_or_else(|e| {
                    panic!("seed={seed}, line={i}: JSON sentinel failed to parse ({e}): {got:?}")
                });
                assert_eq!(
                    parsed["seq"].as_u64(),
                    Some(*seq as u64),
                    "seed={seed}, line={i}: JSON seq mismatch"
                );
                assert_eq!(
                    parsed["ok"].as_bool(),
                    Some(true),
                    "seed={seed}, line={i}: JSON ok mismatch"
                );
                assert_eq!(
                    parsed["tag"].as_str(),
                    Some(tag.as_str()),
                    "seed={seed}, line={i}: JSON tag mismatch"
                );
                total_json_sentinels += 1;
            }
            total_lines += 1;
        }
    }

    assert!(total_lines >= 2000);
    assert!(total_json_sentinels >= 500);
    assert!(total_invalid_utf8_lines >= 500);
}

#[tokio::test]
async fn chaos_read_lossy_capped_line_stderr_fuzz_128_seeds() {
    let mut total_overlong = 0usize;
    let mut total_sentinels = 0usize;

    for seed in 0..128u64 {
        let mut rng = ChaosRng::new(seed ^ 0x57DE_0002_CAFE_BEEF);
        let (raw, records) = build_fuzz_stream(&mut rng, true);
        let max_bytes = 8 + rng.gen_range(57);
        let chunk_sizes: Vec<usize> = (0..17).map(|_| 1 + rng.gen_range(17)).collect();
        let buf_cap = 4 + rng.gen_range(45);
        let yield_every = if rng.gen_bool(2, 3) {
            2 + rng.gen_range(5)
        } else {
            0
        };

        let mut reader = BufReader::with_capacity(
            buf_cap,
            ChunkedReader::new(raw, chunk_sizes, yield_every),
        );
        let mut scratch = Vec::new();
        let mut actual = Vec::new();
        while let Some(line) = read_lossy_capped_line(&mut reader, &mut scratch, max_bytes)
            .await
            .unwrap_or_else(|e| panic!("seed={seed}: read_lossy_capped_line failed: {e}"))
        {
            assert!(
                scratch.len() <= max_bytes,
                "seed={seed}: retained raw bytes {} exceeded cap {max_bytes}",
                scratch.len()
            );
            actual.push(line);
        }
        assert_eq!(
            read_lossy_capped_line(&mut reader, &mut scratch, max_bytes)
                .await
                .unwrap_or_else(|e| panic!("seed={seed}: post-EOF capped read failed: {e}")),
            None
        );

        assert_eq!(
            actual.len(),
            records.len(),
            "seed={seed}: capped stderr line count mismatch (overlong line must not split)"
        );

        for (i, (got, rec)) in actual.iter().zip(records.iter()).enumerate() {
            let expected = expected_capped_line(rec, max_bytes);
            assert_eq!(
                got, &expected,
                "seed={seed}, line={i}, max_bytes={max_bytes}: capped line mismatch"
            );
            if rec.body.len() > max_bytes {
                total_overlong += 1;
            }
            if let Some((seq, _)) = &rec.json_sentinel {
                if rec.body.len() <= max_bytes {
                    let parsed: Value = serde_json::from_str(got).unwrap_or_else(|e| {
                        panic!("seed={seed}, line={i}: sentinel lost after capped garbage ({e}): {got:?}")
                    });
                    assert_eq!(parsed["seq"].as_u64(), Some(*seq as u64));
                    total_sentinels += 1;
                }
            }
        }
    }

    assert!(total_overlong >= 100);
    assert!(total_sentinels >= 50);

    // Explicitly verify the production MAX_STDERR_LINE_BYTES (16 KiB) cap drains oversized
    // invalid-UTF-8 stderr lines cleanly without losing the subsequent sentinel line.
    let mut big = vec![0xFFu8; MAX_STDERR_LINE_BYTES + 4096];
    big.push(b'\n');
    big.extend_from_slice(b"sentinel-after-oversized-stderr\r\n");
    let mut reader = BufReader::with_capacity(
        256,
        ChunkedReader::new(big, vec![13, 17, 7, 11], 0),
    );
    let mut buf = Vec::new();
    let first = read_lossy_capped_line(&mut reader, &mut buf, MAX_STDERR_LINE_BYTES)
        .await
        .unwrap()
        .expect("oversized line must be returned");
    assert_eq!(buf.len(), MAX_STDERR_LINE_BYTES);
    assert_eq!(first.chars().count(), MAX_STDERR_LINE_BYTES);
    assert!(first.chars().all(|c| c == '\u{FFFD}'));

    let second = read_lossy_capped_line(&mut reader, &mut buf, MAX_STDERR_LINE_BYTES)
        .await
        .unwrap();
    assert_eq!(second.as_deref(), Some("sentinel-after-oversized-stderr"));
    assert_eq!(
        read_lossy_capped_line(&mut reader, &mut buf, MAX_STDERR_LINE_BYTES)
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn chaos_lossy_lines_duplex_cancel_safety_64_seeds() {
    let mut total_cancellations = 0usize;

    for seed in 0..64u64 {
        let mut rng = ChaosRng::new(seed ^ 0xC4CE_1003_9999_AAAA);
        let (raw, records) = build_fuzz_stream(&mut rng, false);
        let chunk_sizes: Vec<usize> = (0..13).map(|_| 1 + rng.gen_range(13)).collect();
        let buf_cap = 4 + rng.gen_range(29);
        let expected: Vec<String> = records.iter().map(expected_lossy_line).collect();

        let (mut writer, reader) = tokio::io::duplex(64);
        let (step_tx, mut step_rx) = mpsc::unbounded_channel::<()>();
        let (ack_tx, mut ack_rx) = mpsc::unbounded_channel::<()>();

        let writer_task = tokio::spawn(async move {
            let mut pos = 0usize;
            let mut ci = 0usize;
            while pos < raw.len() {
                if step_rx.recv().await.is_none() {
                    break;
                }
                let sz = chunk_sizes[ci % chunk_sizes.len()].max(1);
                ci += 1;
                let end = (pos + sz).min(raw.len());
                writer.write_all(&raw[pos..end]).await.unwrap();
                pos = end;
                let _ = ack_tx.send(());
            }
            drop(writer);
        });

        let mut lines = LossyLines::new(BufReader::with_capacity(buf_cap, reader));
        let mut actual = Vec::new();
        let mut cancellations = 0usize;
        let mut writer_done = false;

        loop {
            let mut cancelled = false;
            tokio::select! {
                biased;
                res = lines.next_line() => {
                    match res.unwrap_or_else(|e| panic!("seed={seed}: duplex next_line error: {e}")) {
                        Some(line) => actual.push(line),
                        None => break,
                    }
                }
                _ = tokio::task::yield_now(), if !writer_done => {
                    cancelled = true;
                    cancellations += 1;
                }
            }
            if cancelled {
                let _ = step_tx.send(());
                if ack_rx.recv().await.is_none() {
                    writer_done = true;
                }
            }
        }

        writer_task.await.unwrap();
        assert!(
            cancellations > 0,
            "seed={seed}: expected mid-line cancellation to exercise cancellation safety"
        );
        assert_eq!(
            actual, expected,
            "seed={seed}: cancellation-safe duplex stream mismatch"
        );
        total_cancellations += cancellations;
    }

    assert!(total_cancellations >= 500);
}

/// Mirror `JsonProc`'s async bounded stdin writer loop over any `AsyncWrite` (e.g. `tokio::io::duplex`).
fn spawn_bounded_stdin_pump<W>(
    mut writer: W,
    capacity: usize,
) -> (mpsc::Sender<Vec<u8>>, tokio::task::JoinHandle<()>)
where
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(capacity);
    let task = tokio::spawn(async move {
        while let Some(bytes) = rx.recv().await {
            if writer.write_all(&bytes).await.is_err() {
                break;
            }
            if writer.flush().await.is_err() {
                break;
            }
        }
        let _ = writer.shutdown().await;
        drop(writer);
    });
    (tx, task)
}

async fn send_json_frame(tx: &mpsc::Sender<Vec<u8>>, value: &Value) -> std::io::Result<()> {
    let mut s = serde_json::to_string(value)?;
    s.push('\n');
    tx.send(s.into_bytes())
        .await
        .map_err(|_| std::io::Error::new(ErrorKind::BrokenPipe, "stdin closed"))
}

#[tokio::test]
async fn chaos_stdin_pump_bounded_timeout_broken_pipe_and_shutdown_cancellation() {
    assert_eq!(STDIN_QUEUE_CAPACITY, 64);

    // 1) Backpressure timeout + cancelled send must not corrupt previously accepted frames.
    {
        let (writer, reader) = tokio::io::duplex(32);
        let (tx, pump_task) = spawn_bounded_stdin_pump(writer, 4);
        let mut accepted = Vec::new();
        let mut timed_out = false;
        let payload = "x".repeat(48);

        for i in 0..32usize {
            let frame = json!({"idx": i, "pad": &payload});
            match tokio::time::timeout(Duration::from_millis(25), send_json_frame(&tx, &frame))
                .await
            {
                Ok(Ok(())) => accepted.push(i),
                Ok(Err(e)) => panic!("unexpected send error while reader still alive: {e}"),
                Err(_) => {
                    timed_out = true;
                    break;
                }
            }
        }
        assert!(
            timed_out,
            "stalled reader must trigger bounded timeout once duplex + channel fill"
        );
        assert!(
            !accepted.is_empty(),
            "at least one frame must be accepted before channel saturates"
        );

        // Close sender (async shutdown) and drain reader concurrently: every accepted frame must arrive intact.
        drop(tx);
        let mut lines = LossyLines::new(BufReader::new(reader));
        let mut received = Vec::new();
        while let Some(line) = lines.next_line().await.unwrap() {
            let v: Value = serde_json::from_str(&line).expect("accepted frame must be valid JSON");
            received.push(v["idx"].as_u64().unwrap() as usize);
        }
        pump_task.await.unwrap();
        assert_eq!(received, accepted);
    }

    // 2) Broken pipe: dropping reader terminates writer task promptly and surfaces BrokenPipe.
    {
        let (writer, reader) = tokio::io::duplex(64);
        let (tx, pump_task) = spawn_bounded_stdin_pump(writer, 4);
        drop(reader);

        let broken = tokio::time::timeout(Duration::from_secs(2), async {
            for i in 0..32usize {
                match send_json_frame(&tx, &json!({"probe": i})).await {
                    Ok(()) => tokio::task::yield_now().await,
                    Err(e) => return e.kind(),
                }
            }
            panic!("writer failed to surface BrokenPipe after reader drop");
        })
        .await
        .expect("broken pipe detection must complete promptly");
        assert_eq!(broken, ErrorKind::BrokenPipe);
        drop(tx);
        tokio::time::timeout(Duration::from_secs(2), pump_task)
            .await
            .expect("pump task must exit promptly on broken pipe")
            .unwrap();
    }

    // 3) 32-seed randomized shutdown & early-drop fuzzing over duplex pipes.
    for seed in 0..32u64 {
        let mut rng = ChaosRng::new(seed ^ 0xD00D_F00D_0004_1234);
        let duplex_cap = 32 + rng.gen_range(97);
        let frame_count = 1 + rng.gen_range(20);
        let early_drop_at = if rng.gen_bool(1, 2) {
            Some(rng.gen_range(frame_count))
        } else {
            None
        };

        let (writer, reader) = tokio::io::duplex(duplex_cap);
        let (tx, pump_task) = spawn_bounded_stdin_pump(writer, STDIN_QUEUE_CAPACITY);

        let reader_task = tokio::spawn(async move {
            let mut lines = LossyLines::new(BufReader::new(reader));
            let mut got = Vec::new();
            while let Some(line) = lines.next_line().await.unwrap() {
                if let Some(limit) = early_drop_at {
                    if got.len() >= limit {
                        break;
                    }
                }
                let v: Value = serde_json::from_str(&line).unwrap();
                got.push(v["seq"].as_u64().unwrap() as usize);
            }
            got
        });

        let mut saw_broken_pipe = false;
        for seq in 0..frame_count {
            let frame = json!({"seq": seq, "seed": seed});
            match tokio::time::timeout(Duration::from_secs(2), send_json_frame(&tx, &frame)).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    assert_eq!(e.kind(), ErrorKind::BrokenPipe, "seed={seed}");
                    saw_broken_pipe = true;
                    break;
                }
                Err(_) => panic!("seed={seed}: send timed out unexpectedly"),
            }
        }
        drop(tx);

        let got = tokio::time::timeout(Duration::from_secs(2), reader_task)
            .await
            .unwrap_or_else(|_| panic!("seed={seed}: reader timed out"))
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), pump_task)
            .await
            .unwrap_or_else(|_| panic!("seed={seed}: pump task timed out"))
            .unwrap();

        if let Some(limit) = early_drop_at {
            assert!(got.len() <= limit, "seed={seed}: read past early drop");
            for (idx, val) in got.iter().enumerate() {
                assert_eq!(*val, idx, "seed={seed}: FIFO mismatch before early drop");
            }
        } else {
            assert!(!saw_broken_pipe, "seed={seed}: unexpected broken pipe");
            let expected: Vec<usize> = (0..frame_count).collect();
            assert_eq!(got, expected, "seed={seed}: clean shutdown dropped frames");
        }
    }

    // 4) Cross-platform real `JsonProc` broken-pipe and clean/killed `finish` check using the
    // test runner executable itself (`--help` exits 0 immediately on Unix and Windows without
    // depending on any OS shell).
    let exe = std::env::current_exe().expect("current_exe");
    let help_args = vec!["--help".to_string()];
    let mut proc1 = JsonProc::spawn(&exe, &help_args, &std::env::temp_dir()).unwrap();
    let mut out_lines = 0usize;
    while proc1.stdout.next_line().await.unwrap().is_some() {
        out_lines += 1;
    }
    assert!(out_lines > 0, "expected --help output from test binary");

    let send_err = tokio::time::timeout(Duration::from_secs(3), async {
        for i in 0..(STDIN_QUEUE_CAPACITY + 16) {
            match proc1.send(&json!({"probe": i})).await {
                Ok(()) => tokio::time::sleep(Duration::from_millis(2)).await,
                Err(e) => return e.kind(),
            }
        }
        panic!("JsonProc::send must return BrokenPipe after child exits");
    })
    .await
    .expect("JsonProc broken pipe detection timed out");
    assert_eq!(send_err, ErrorKind::BrokenPipe);
    assert_eq!(proc1.finish(false).await, None);

    // Killed shutdown (`finish(true)`) and closed `stdin_tx` must also behave deterministically.
    let mut proc2 = JsonProc::spawn(&exe, &help_args, &std::env::temp_dir()).unwrap();
    proc2.stdin_tx = None;
    let closed_err = proc2
        .send(&json!({"closed": true}))
        .await
        .expect_err("send with stdin_tx=None must fail with BrokenPipe");
    assert_eq!(closed_err.kind(), ErrorKind::BrokenPipe);
    assert_eq!(proc2.finish(true).await, None);
}
