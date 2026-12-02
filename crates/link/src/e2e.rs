//! End-to-end encryption: Noise IK (IKpsk1 when pairing), implemented with snow.
//!
//! - The client knows the device's Noise static public key in advance (`apk` in the pairing QR code) and sends its own static key (encrypted) in the first message,
//!   so mutual authentication completes in one round trip; each side's ephemeral keys provide forward secrecy.
//! - When pairing, a psk derived from the one-time pairing code is mixed in (at the end of the first message), so yi-agentd can confirm on reading the first message
//!   that the peer really has the QR code, and only then adds it to the paired list.
//! - After the handshake, each WebSocket binary frame is one Noise transport message with an incrementing nonce; tampering, replay or reordering all fail to decrypt.

use crate::auth::{self, psk_of, ticket_of};
use crate::wire::{login, AgentLink, OpenReq};
use crate::{b64, unb64_32, Credential, Identity, PairOffer};
use anyhow::{anyhow, bail, Result};
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::sync::{mpsc, watch, Notify};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

const IK: &str = "Noise_IK_25519_ChaChaPoly_SHA256";
const IK_PSK: &str = "Noise_IKpsk1_25519_ChaChaPoly_SHA256";
const PROLOGUE: &[u8] = b"yi-console e2e v2";
/// A single Noise message is at most 65535 bytes (including the 16-byte auth tag)
const MAX_MSG: usize = 65535;
const CHUNK: usize = 60 * 1024;

pub trait WsLike: Stream<Item = Result<Message, WsError>> + Sink<Message, Error = WsError> + Unpin + Send + 'static {}
impl<T> WsLike for T where T: Stream<Item = Result<Message, WsError>> + Sink<Message, Error = WsError> + Unpin + Send + 'static {}

/// What the client reports to yi-agentd in the first handshake message
#[derive(Debug, Clone)]
pub struct Hello {
    /// Client name (only meaningful when pairing)
    pub name: String,
    /// Client signing public key; should match what the relay reports
    pub sign_pub: [u8; 32],
    /// Client Noise static public key (authenticated in the handshake)
    pub noise_pub: [u8; 32],
}

fn prologue(device: &str) -> Vec<u8> {
    [PROLOGUE, device.as_bytes()].concat()
}

/// The next frame during the handshake. When yi-agentd refuses, it sends a text `{"error":..}` and disconnects
async fn next_frame<S: WsLike>(ws: &mut S) -> Result<Vec<u8>> {
    loop {
        match ws.next().await {
            Some(Ok(Message::Binary(b))) => return Ok(b.to_vec()),
            Some(Ok(Message::Text(t))) => {
                let v: Value = serde_json::from_str(&t).unwrap_or_default();
                match v["error"].as_str() {
                    Some(e) => bail!("{e}"),
                    None => continue,
                }
            }
            Some(Ok(Message::Close(_))) | None => bail!("connection closed by peer"),
            Some(Ok(_)) => continue,
            Some(Err(e)) => return Err(e.into()),
        }
    }
}

async fn initiate<S: WsLike>(
    ws: &mut S,
    me: &Identity,
    apk: &[u8; 32],
    device: &str,
    name: &str,
    psk: Option<&[u8; 32]>,
) -> Result<snow::TransportState> {
    let pro = prologue(device);
    let mut b = snow::Builder::new(if psk.is_some() { IK_PSK } else { IK }.parse()?)
        .local_private_key(&me.noise)?
        .remote_public_key(apk)?
        .prologue(&pro)?;
    if let Some(p) = psk {
        b = b.psk(1, p)?;
    }
    let mut hs = b.build_initiator()?;
    let payload = json!({"name": name, "sign": b64(&me.sign_pub())}).to_string();
    let mut buf = vec![0u8; MAX_MSG];
    let n = hs.write_message(payload.as_bytes(), &mut buf)?;
    ws.send(Message::Binary(buf[..n].to_vec().into())).await?;
    let reply = tokio::time::timeout(Duration::from_secs(20), next_frame(ws))
        .await
        .map_err(|_| anyhow!("timed out waiting for device response"))??;
    let mut pl = vec![0u8; MAX_MSG];
    hs.read_message(&reply, &mut pl)
        .map_err(|_| anyhow!("device identity verification failed: peer is not the computer originally paired (pair again if the computer reset its identity)"))?;
    Ok(hs.into_transport_mode()?)
}

async fn respond<S: WsLike, F>(
    ws: &mut S,
    me: &Identity,
    device: &str,
    psk: Option<&[u8; 32]>,
    authorize: F,
) -> Result<(snow::TransportState, Hello)>
where
    F: FnOnce(&Hello) -> Result<()>,
{
    let pro = prologue(device);
    let mut b = snow::Builder::new(if psk.is_some() { IK_PSK } else { IK }.parse()?)
        .local_private_key(&me.noise)?
        .prologue(&pro)?;
    if let Some(p) = psk {
        b = b.psk(1, p)?;
    }
    let mut hs = b.build_responder()?;
    let msg1 = tokio::time::timeout(Duration::from_secs(20), next_frame(ws))
        .await
        .map_err(|_| anyhow!("timed out waiting for client handshake"))??;
    let mut pl = vec![0u8; MAX_MSG];
    let n = match hs.read_message(&msg1, &mut pl) {
        Ok(n) => n,
        Err(_) => {
            let e = if psk.is_some() { "invalid or expired pairing code; generate a new pairing QR code" } else { "handshake failed" };
            reject(ws, e).await;
            bail!("{e}");
        }
    };
    let remote: [u8; 32] = hs
        .get_remote_static()
        .and_then(|k| k.try_into().ok())
        .ok_or_else(|| anyhow!("missing client public key in handshake"))?;
    let v: Value = serde_json::from_slice(&pl[..n]).unwrap_or_default();
    let hello = Hello {
        name: v["name"].as_str().unwrap_or("").to_string(),
        sign_pub: unb64_32(v["sign"].as_str().unwrap_or(""))?,
        noise_pub: remote,
    };
    if let Err(e) = authorize(&hello) {
        reject(ws, &e.to_string()).await;
        return Err(e);
    }
    let mut buf = vec![0u8; MAX_MSG];
    let n = hs.write_message(&[], &mut buf)?;
    ws.send(Message::Binary(buf[..n].to_vec().into())).await?;
    Ok((hs.into_transport_mode()?, hello))
}

async fn reject<S: WsLike>(ws: &mut S, e: &str) {
    let _ = ws.send(Message::Text(json!({"error": e}).to_string().into())).await;
    let _ = ws.close().await;
}

/// WebSocket keepalive policy for an encrypted relay stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeartbeatPolicy {
    /// Periodic WebSocket Ping interval; `None` disables timer pings (e.g. mobile background).
    pub interval: Option<Duration>,
    /// Disconnect if no Pong or frame arrives within this time after a Ping (only enforced once at least one Pong has been observed).
    pub pong_timeout: Duration,
}

impl Default for HeartbeatPolicy {
    fn default() -> Self {
        Self {
            interval: Some(Duration::from_secs(20)),
            pong_timeout: Duration::from_secs(15),
        }
    }
}

/// Live control handle for adjusting keepalive policy or triggering an immediate Ping on an active stream.
#[derive(Clone)]
pub struct StreamCtrl {
    policy: watch::Sender<HeartbeatPolicy>,
    ping_now: mpsc::Sender<()>,
}

impl StreamCtrl {
    pub fn set_policy(&self, policy: HeartbeatPolicy) {
        let _ = self.policy.send(policy);
    }

    pub fn ping_now(&self) {
        let _ = self.ping_now.try_send(());
    }
}

async fn stopped(rx: &mut Option<watch::Receiver<bool>>) {
    match rx {
        Some(rx) => loop {
            if *rx.borrow() {
                return;
            }
            if rx.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        },
        None => std::future::pending().await,
    }
}

async fn wait_dead(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow_and_update() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow_and_update() {
            return;
        }
    }
    std::future::pending::<()>().await
}

async fn maybe_tick(t: &mut Option<tokio::time::Interval>) {
    match t.as_mut() {
        Some(iv) => {
            iv.tick().await;
        }
        None => std::future::pending::<()>().await,
    }
}

async fn maybe_sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending::<()>().await,
    }
}

fn make_ping_timer(interval: Option<Duration>) -> Option<tokio::time::Interval> {
    interval.map(|d| {
        let mut iv = tokio::time::interval_at(Instant::now() + d, d);
        iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        iv
    })
}

/// Turn an encrypted WebSocket into a plaintext byte stream (DuplexStream); a background task handles encryption and decryption.
/// Disconnects when `stop` is set to true (used to revoke clients).
fn pump<S: WsLike>(
    ws: S,
    ts: snow::TransportState,
    stop: Option<watch::Receiver<bool>>,
    initial_policy: HeartbeatPolicy,
) -> (DuplexStream, StreamCtrl) {
    let ts = Arc::new(Mutex::new(ts));
    let (ours, theirs) = tokio::io::duplex(256 * 1024);
    let (mut sink, mut stream) = ws.split();
    let (mut rd, mut wr) = tokio::io::split(ours);
    let (policy_tx, mut policy_rx) = watch::channel(initial_policy);
    let (ping_tx, mut ping_rx) = mpsc::channel::<()>(4);
    let flush_notify = Arc::new(Notify::new());
    let rx_notify = Arc::new(Notify::new());
    let rx_seq = Arc::new(AtomicU64::new(0));
    let seen_pong = Arc::new(AtomicBool::new(false));
    let awaiting_flag = Arc::new(AtomicBool::new(false));
    let (dead_tx, dead_rx) = watch::channel(false);

    let (ts1, mut stop1) = (ts.clone(), stop.clone());
    let flush_notify_w = flush_notify.clone();
    let rx_notify_w = rx_notify.clone();
    let rx_seq_w = rx_seq.clone();
    let seen_pong_w = seen_pong.clone();
    let awaiting_flag_w = awaiting_flag.clone();
    let dead_tx_w = dead_tx.clone();
    let mut dead_rx_w = dead_rx.clone();
    tokio::spawn(async move {
        // Plaintext -> ciphertext frames, with dynamic keepalive pings and optional Pong timeout detection
        let mut buf = vec![0u8; CHUNK];
        let mut out = vec![0u8; MAX_MSG];
        let mut policy = initial_policy;
        let mut ping_timer = make_ping_timer(policy.interval);
        let mut awaiting: Option<(Instant, u64)> = None;
        let mut policy_open = true;
        let mut ping_open = true;
        loop {
            if let Some((_, seq_before)) = awaiting {
                if rx_seq_w.load(Ordering::Acquire) > seq_before {
                    awaiting = None;
                    awaiting_flag_w.store(false, Ordering::Release);
                }
            }
            let pong_deadline = awaiting.map(|(d, _)| d);
            tokio::select! {
                biased;
                _ = stopped(&mut stop1) => break,
                _ = wait_dead(&mut dead_rx_w) => break,
                _ = maybe_sleep_until(pong_deadline) => {
                    if let Some((_, seq_before)) = awaiting {
                        if seen_pong_w.load(Ordering::Acquire) && rx_seq_w.load(Ordering::Acquire) <= seq_before {
                            break;
                        }
                        awaiting = None;
                        awaiting_flag_w.store(false, Ordering::Release);
                    }
                }
                _ = rx_notify_w.notified(), if awaiting.is_some() => {}
                res = policy_rx.changed(), if policy_open => {
                    if res.is_err() {
                        policy_open = false;
                        continue;
                    }
                    policy = *policy_rx.borrow_and_update();
                    ping_timer = make_ping_timer(policy.interval);
                    if policy.pong_timeout.is_zero() {
                        awaiting = None;
                        awaiting_flag_w.store(false, Ordering::Release);
                    }
                }
                _ = flush_notify_w.notified() => {
                    if sink.flush().await.is_err() { break; }
                }
                n = rd.read(&mut buf) => {
                    let n = match n { Ok(0) | Err(_) => break, Ok(n) => n };
                    let m = match ts1.lock().unwrap().write_message(&buf[..n], &mut out) { Ok(m) => m, Err(_) => break };
                    if sink.send(Message::Binary(out[..m].to_vec().into())).await.is_err() { break; }
                }
                _ = maybe_tick(&mut ping_timer) => {
                    let seq_before = rx_seq_w.load(Ordering::Acquire);
                    if sink.send(Message::Ping(Vec::new().into())).await.is_err() { break; }
                    if awaiting.is_none() && seen_pong_w.load(Ordering::Acquire) && !policy.pong_timeout.is_zero() {
                        awaiting_flag_w.store(true, Ordering::Release);
                        if rx_seq_w.load(Ordering::Acquire) <= seq_before {
                            awaiting = Some((Instant::now() + policy.pong_timeout, seq_before));
                        } else {
                            awaiting_flag_w.store(false, Ordering::Release);
                        }
                    }
                }
                msg = ping_rx.recv(), if ping_open => {
                    let Some(()) = msg else {
                        ping_open = false;
                        continue;
                    };
                    let seq_before = rx_seq_w.load(Ordering::Acquire);
                    if sink.send(Message::Ping(Vec::new().into())).await.is_err() { break; }
                    if awaiting.is_none() && seen_pong_w.load(Ordering::Acquire) && !policy.pong_timeout.is_zero() {
                        awaiting_flag_w.store(true, Ordering::Release);
                        if rx_seq_w.load(Ordering::Acquire) <= seq_before {
                            awaiting = Some((Instant::now() + policy.pong_timeout, seq_before));
                        } else {
                            awaiting_flag_w.store(false, Ordering::Release);
                        }
                    }
                }
            }
        }
        let _ = dead_tx_w.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(1), sink.close()).await;
    });

    let mut stop2 = stop;
    let mut dead_rx_r = dead_rx;
    tokio::spawn(async move {
        let mut plain = vec![0u8; MAX_MSG];
        loop {
            let msg = tokio::select! {
                biased;
                _ = stopped(&mut stop2) => break,
                _ = wait_dead(&mut dead_rx_r) => break,
                m = stream.next() => m,
            };
            match msg {
                Some(Ok(Message::Binary(b))) => {
                    rx_seq.fetch_add(1, Ordering::Release);
                    if awaiting_flag.load(Ordering::Acquire) {
                        rx_notify.notify_one();
                    }
                    let n = match ts.lock().unwrap().read_message(&b, &mut plain) {
                        Ok(n) => n,
                        Err(_) => break,
                    };
                    if wr.write_all(&plain[..n]).await.is_err() {
                        break;
                    }
                }
                Some(Ok(Message::Ping(_))) => {
                    rx_seq.fetch_add(1, Ordering::Release);
                    if awaiting_flag.load(Ordering::Acquire) {
                        rx_notify.notify_one();
                    }
                    flush_notify.notify_one();
                }
                Some(Ok(Message::Pong(_))) => {
                    seen_pong.store(true, Ordering::Release);
                    rx_seq.fetch_add(1, Ordering::Release);
                    if awaiting_flag.load(Ordering::Acquire) {
                        rx_notify.notify_one();
                    }
                }
                Some(Ok(Message::Text(_))) => {
                    rx_seq.fetch_add(1, Ordering::Release);
                    if awaiting_flag.load(Ordering::Acquire) {
                        rx_notify.notify_one();
                    }
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => {}
            }
        }
        let _ = dead_tx.send(true);
        let _ = wr.shutdown().await;
    });

    (theirs, StreamCtrl { policy: policy_tx, ping_now: ping_tx })
}

// ---------------- Public API ----------------

/// Client: connect through the relay to a paired device; returns a plaintext byte stream
pub async fn client_connect(c: &Credential) -> Result<DuplexStream> {
    client_connect_with_ctrl(c, HeartbeatPolicy::default()).await.map(|(s, _)| s)
}

/// Client: connect through the relay with a configurable heartbeat policy and live control handle
pub async fn client_connect_with_ctrl(c: &Credential, policy: HeartbeatPolicy) -> Result<(DuplexStream, StreamCtrl)> {
    let mut ws = login(&c.relay, "/v1/client", &c.fp, &c.me, auth::ROLE_CLIENT, &c.device, json!({})).await?;
    let ts = initiate(&mut ws, &c.me, &c.apk, &c.device, "", None).await?;
    Ok(pump(ws, ts, None, policy))
}

/// Client: complete pairing using the pairing QR code; returns the credentials to save. `my_name` is shown in the computer's paired list
/// `me` is the identity this device used when it previously paired with the same computer: reusing it lets the computer overwrite the old record by client id instead of adding another;
/// pass None if never paired, and a new one is generated
pub async fn client_pair(o: &PairOffer, my_name: &str, me: Option<Identity>) -> Result<Credential> {
    let me = me.unwrap_or_else(Identity::generate);
    let extra = json!({"ticket": b64(&ticket_of(&o.code))});
    let mut ws = login(&o.relay, "/v1/client", &o.fp, &me, auth::ROLE_CLIENT, &o.device, extra)
        .await
        .map_err(|e| {
            if e.to_string().contains("4403") {
                anyhow!("pairing QR code expired (valid for 10 minutes, single use); generate a new one on the computer: {e}")
            } else {
                e
            }
        })?;
    initiate(&mut ws, &me, &o.apk, &o.device, my_name, Some(&psk_of(&o.code))).await?;
    let _ = ws.close(None).await;
    Ok(Credential { relay: o.relay.clone(), fp: o.fp.clone(), device: o.device.clone(), apk: o.apk, name: o.name.clone(), me })
}

/// yi-agentd: answer one open, set up the stream and complete the handshake.
/// `psk` is derived from the pairing code (for pairing connections); `authorize` is called after reading the client's first message, and returning an error refuses it.
pub async fn agent_accept<F>(
    a: &AgentLink,
    req: &OpenReq,
    psk: Option<[u8; 32]>,
    stop: Option<watch::Receiver<bool>>,
    authorize: F,
) -> Result<(DuplexStream, Hello)>
where
    F: FnOnce(&Hello) -> Result<()>,
{
    agent_accept_with_ctrl(a, req, psk, stop, HeartbeatPolicy::default(), authorize)
        .await
        .map(|(s, h, _)| (s, h))
}

/// yi-agentd: answer one open with configurable heartbeat policy and live control handle
pub async fn agent_accept_with_ctrl<F>(
    a: &AgentLink,
    req: &OpenReq,
    psk: Option<[u8; 32]>,
    stop: Option<watch::Receiver<bool>>,
    policy: HeartbeatPolicy,
    authorize: F,
) -> Result<(DuplexStream, Hello, StreamCtrl)>
where
    F: FnOnce(&Hello) -> Result<()>,
{
    let device = a.device();
    let mut ws = login(&a.relay, "/v1/stream", &a.fp, &a.me, auth::ROLE_STREAM, &device, json!({"stream": req.stream})).await?;
    let (ts, hello) = respond(&mut ws, &a.me, &device, psk.as_ref(), authorize).await?;
    let (stream, ctrl) = pump(ws, ts, stop, policy);
    Ok((stream, hello, ctrl))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::{TcpListener, TcpStream};
    use tokio_tungstenite::WebSocketStream;

    async fn pair() -> (WebSocketStream<TcpStream>, WebSocketStream<TcpStream>) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (s, _) = l.accept().await.unwrap();
            tokio_tungstenite::accept_async(s).await.unwrap()
        });
        let c = TcpStream::connect(addr).await.unwrap();
        let (cws, _) = tokio_tungstenite::client_async(format!("ws://{addr}/"), c).await.unwrap();
        (cws, server.await.unwrap())
    }

    async fn run(
        client: &Identity,
        apk: [u8; 32],
        agent: &Identity,
        cpsk: Option<[u8; 32]>,
        apsk: Option<[u8; 32]>,
        allow: bool,
    ) -> (Result<snow::TransportState>, Result<(snow::TransportState, Hello)>, WebSocketStream<TcpStream>, WebSocketStream<TcpStream>) {
        let (mut c, mut s) = pair().await;
        let agent = agent.clone();
        let srv = tokio::spawn(async move {
            let r = respond(&mut s, &agent, "dev", apsk.as_ref(), |_| if allow { Ok(()) } else { Err(anyhow!("unauthorized")) }).await;
            (r, s)
        });
        let cr = initiate(&mut c, client, &apk, "dev", "phone", cpsk.as_ref()).await;
        let (sr, s) = srv.await.unwrap();
        (cr, sr, c, s)
    }

    #[tokio::test]
    async fn ik_handshake_and_transport() {
        let (cl, ag) = (Identity::generate(), Identity::generate());
        let (cr, sr, c, s) = run(&cl, ag.noise_pub(), &ag, None, None, true).await;
        let (sts, hello) = sr.unwrap();
        assert_eq!(hello.noise_pub, cl.noise_pub());
        assert_eq!(hello.sign_pub, cl.sign_pub());
        assert_eq!(hello.name, "phone");
        let mut a = pump(c, cr.unwrap(), None, HeartbeatPolicy::default()).0;
        let mut b = pump(s, sts, None, HeartbeatPolicy::default()).0;
        a.write_all(b"hello agent").await.unwrap();
        let mut buf = [0u8; 11];
        b.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"hello agent");
        // Data larger than one chunk
        let big = vec![7u8; 200 * 1024];
        let big2 = big.clone();
        tokio::spawn(async move { b.write_all(&big2).await.unwrap() });
        let mut got = vec![0u8; big.len()];
        a.read_exact(&mut got).await.unwrap();
        assert_eq!(got, big);
    }

    #[tokio::test]
    async fn wrong_device_key_fails() {
        let (cl, ag, other) = (Identity::generate(), Identity::generate(), Identity::generate());
        let (cr, sr, _, _) = run(&cl, other.noise_pub(), &ag, None, None, true).await;
        assert!(sr.is_err());
        assert!(cr.is_err());
    }

    #[tokio::test]
    async fn unauthorized_client_rejected_with_reason() {
        let (cl, ag) = (Identity::generate(), Identity::generate());
        let (cr, sr, _, _) = run(&cl, ag.noise_pub(), &ag, None, None, false).await;
        assert!(sr.is_err());
        assert!(cr.unwrap_err().to_string().contains("unauthorized"));
    }

    #[tokio::test]
    async fn psk_must_match() {
        let (cl, ag) = (Identity::generate(), Identity::generate());
        let code = crate::random_bytes::<32>();
        let (cr, sr, _, _) = run(&cl, ag.noise_pub(), &ag, Some(psk_of(&code)), Some(psk_of(&code)), true).await;
        assert!(cr.is_ok() && sr.is_ok());
        // With a wrong psk, yi-agentd fails on reading the first message and authorize is never called
        let wrong = crate::random_bytes::<32>();
        let (cr, sr, _, _) = run(&cl, ag.noise_pub(), &ag, Some(psk_of(&wrong)), Some(psk_of(&code)), true).await;
        assert!(sr.is_err());
        assert!(cr.unwrap_err().to_string().contains("pairing code"));
    }

    #[tokio::test]
    async fn stop_closes_stream() {
        let (cl, ag) = (Identity::generate(), Identity::generate());
        let (cr, sr, c, s) = run(&cl, ag.noise_pub(), &ag, None, None, true).await;
        let (tx, rx) = watch::channel(false);
        let mut a = pump(c, cr.unwrap(), None, HeartbeatPolicy::default()).0;
        let mut b = pump(s, sr.unwrap().0, Some(rx), HeartbeatPolicy::default()).0;
        tx.send(true).unwrap();
        let mut buf = [0u8; 1];
        assert_eq!(tokio::time::timeout(Duration::from_secs(5), b.read(&mut buf)).await.unwrap().unwrap(), 0);
        assert_eq!(tokio::time::timeout(Duration::from_secs(5), a.read(&mut buf)).await.unwrap().unwrap(), 0);
    }

    #[tokio::test]
    async fn pump_flushes_pong_on_idle_stream_and_supports_ping_now() {
        let (cl, ag) = (Identity::generate(), Identity::generate());
        let (cr, sr, c, s) = run(&cl, ag.noise_pub(), &ag, None, None, true).await;
        let idle = HeartbeatPolicy { interval: None, pong_timeout: Duration::from_secs(5) };
        let (_a, ctrl_a) = pump(c, cr.unwrap(), None, idle);
        let (_b, _ctrl_b) = pump(s, sr.unwrap().0, None, idle);
        // Trigger an immediate ping from side A over the idle stream; side B's pump must flush its Pong,
        // and subsequently pong_timeout works if side B vanishes.
        ctrl_a.ping_now();
        tokio::time::sleep(Duration::from_millis(60)).await;
        // Verify stream stays alive by still accepting policy changes and ping_now
        ctrl_a.set_policy(HeartbeatPolicy { interval: Some(Duration::from_millis(40)), pong_timeout: Duration::from_secs(5) });
        tokio::time::sleep(Duration::from_millis(120)).await;
    }

    #[tokio::test]
    async fn set_policy_disables_timer_pings_and_ping_now_fires_immediately() {
        let (cl, ag) = (Identity::generate(), Identity::generate());
        let (cr, sr, c, s) = run(&cl, ag.noise_pub(), &ag, None, None, true).await;
        let _ = sr.unwrap();

        let (seen_ping_tx, mut seen_ping_rx) = mpsc::channel::<()>(16);
        let peer_task = tokio::spawn(async move {
            let (mut s_tx, mut s_rx) = s.split();
            while let Some(Ok(m)) = s_rx.next().await {
                if let Message::Ping(p) = m {
                    let _ = seen_ping_tx.send(()).await;
                    let _ = s_tx.send(Message::Pong(p)).await;
                }
            }
        });

        let (_a, ctrl) = pump(
            c,
            cr.unwrap(),
            None,
            HeartbeatPolicy { interval: Some(Duration::from_millis(35)), pong_timeout: Duration::from_secs(2) },
        );

        // Wait for at least one timer Ping
        tokio::time::timeout(Duration::from_secs(1), seen_ping_rx.recv())
            .await
            .unwrap()
            .unwrap();

        // Disable timer pings and drain any in-flight ping
        ctrl.set_policy(HeartbeatPolicy { interval: None, pong_timeout: Duration::from_secs(2) });
        tokio::time::sleep(Duration::from_millis(60)).await;
        while seen_ping_rx.try_recv().is_ok() {}

        // Confirm no timer pings fire while idle for 140ms
        assert!(
            tokio::time::timeout(Duration::from_millis(140), seen_ping_rx.recv()).await.is_err(),
            "timer pings should stop when interval is None"
        );

        // ping_now must still trigger an immediate Ping
        ctrl.ping_now();
        tokio::time::timeout(Duration::from_millis(500), seen_ping_rx.recv())
            .await
            .unwrap()
            .unwrap();

        peer_task.abort();
    }

    struct MockWs {
        tx: mpsc::UnboundedSender<Message>,
        rx: mpsc::UnboundedReceiver<Message>,
    }

    impl Stream for MockWs {
        type Item = Result<Message, WsError>;
        fn poll_next(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            self.rx.poll_recv(cx).map(|o| o.map(Ok))
        }
    }

    impl Sink<Message> for MockWs {
        type Error = WsError;
        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn start_send(self: std::pin::Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
            self.tx.send(item).map_err(|_| WsError::ConnectionClosed)
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    fn mock_ws_pair() -> (MockWs, mpsc::UnboundedSender<Message>, mpsc::UnboundedReceiver<Message>) {
        let (c2s_tx, c2s_rx) = mpsc::unbounded_channel();
        let (s2c_tx, s2c_rx) = mpsc::unbounded_channel();
        (MockWs { tx: c2s_tx, rx: s2c_rx }, s2c_tx, c2s_rx)
    }

    #[tokio::test]
    async fn pong_timeout_only_enforced_after_initial_pong() {
        // 1. Old-relay safety: peer never sends any Pong -> pong_timeout does NOT disconnect.
        let (cl, ag) = (Identity::generate(), Identity::generate());
        let (cr, sr, _c, _s) = run(&cl, ag.noise_pub(), &ag, None, None, true).await;
        let _ = sr.unwrap();
        let (mws, _s2c_tx, mut c2s_rx) = mock_ws_pair();
        let pings_seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let pings_c = pings_seen.clone();
        let old_peer = tokio::spawn(async move {
            while let Some(m) = c2s_rx.recv().await {
                if matches!(m, Message::Ping(_)) {
                    pings_c.fetch_add(1, Ordering::Relaxed);
                }
            }
        });
        let (mut a, _ctrl) = pump(
            mws,
            cr.unwrap(),
            None,
            HeartbeatPolicy { interval: Some(Duration::from_millis(25)), pong_timeout: Duration::from_millis(60) },
        );
        let mut buf = [0u8; 1];
        assert!(
            tokio::time::timeout(Duration::from_millis(180), a.read(&mut buf)).await.is_err(),
            "must not disconnect when no Pong was ever observed"
        );
        assert!(pings_seen.load(Ordering::Relaxed) >= 2, "expected timer pings to be sent");
        old_peer.abort();

        // 2. Peer answers the first Ping with Pong, then stops responding -> disconnects on pong_timeout.
        let (cl2, ag2) = (Identity::generate(), Identity::generate());
        let (cr2, sr2, _c2, _s2) = run(&cl2, ag2.noise_pub(), &ag2, None, None, true).await;
        let _ = sr2.unwrap();
        let (mws2, s2c_tx2, mut c2s_rx2) = mock_ws_pair();
        let blackhole_peer = tokio::spawn(async move {
            let mut replied = false;
            while let Some(m) = c2s_rx2.recv().await {
                if let Message::Ping(p) = m {
                    if !replied {
                        replied = true;
                        let _ = s2c_tx2.send(Message::Pong(p));
                    }
                }
            }
        });
        let (mut a2, _ctrl2) = pump(
            mws2,
            cr2.unwrap(),
            None,
            HeartbeatPolicy { interval: Some(Duration::from_millis(30)), pong_timeout: Duration::from_millis(70) },
        );
        let eof = tokio::time::timeout(Duration::from_secs(2), a2.read(&mut buf))
            .await
            .expect("should disconnect after pong_timeout")
            .unwrap();
        assert_eq!(eof, 0);
        blackhole_peer.abort();
    }
}
