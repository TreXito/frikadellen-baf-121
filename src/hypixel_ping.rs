//! Minecraft Server List Ping (SLP) latency measurement to `mc.hypixel.net`.
//!
//! This measures the **real** round-trip time to Hypixel's backend through the
//! Cloudflare Spectrum proxy (the same number the in-game tab list shows), which
//! is what actually bounds how fast `/viewauction` → window can complete. An
//! ICMP `ping` only reaches Cloudflare's edge, so it reports a much smaller
//! number than the game connection actually experiences.
//!
//! The measured average is published to [`LATEST_PING_MS`] so the bed-timing
//! loop can lead its clicks by the connection latency.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use once_cell::sync::Lazy;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

pub const HYPIXEL_HOST: &str = "mc.hypixel.net";
pub const HYPIXEL_PORT: u16 = 25565;

/// Latest measured average ping to Hypixel, in milliseconds. `0` means "not yet
/// measured". Updated by [`measure`] / the background refresher and read by the
/// bed-timing loop.
pub static LATEST_PING_MS: AtomicU64 = AtomicU64::new(0);

/// Latest RTT measured on the **live game connection** (via the vanilla F3+3
/// ping: `ServerboundPingRequest`/`ClientboundPongResponse`). `0` = not measured.
/// This is strictly more accurate than the SLP figure for bed timing because it
/// travels the exact same path as gameplay packets — including any SOCKS proxy
/// hop the SLP probe skips. Updated from the packet handler in `bot::client`.
pub static LATEST_LIVE_PING_MS: AtomicU64 = AtomicU64::new(0);

/// Opt-in for ping-adaptive bed timing: lead the bed pre-click by the
/// measured live-connection RTT instead of the static `bed_pre_click_ms`
/// config value. Seeded from `adaptive_bed_timing` in config.toml at startup;
/// a backend control command may still override it live. Off by default.
pub static ADAPTIVE_BED_TIMING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Returns the latest SLP-measured ping in ms, or `None` if never measured.
pub fn latest_ping_ms() -> Option<u64> {
    match LATEST_PING_MS.load(Ordering::Relaxed) {
        0 => None,
        v => Some(v),
    }
}

/// Returns the latest live-connection RTT in ms, or `None` if never measured.
pub fn latest_live_ping_ms() -> Option<u64> {
    match LATEST_LIVE_PING_MS.load(Ordering::Relaxed) {
        0 => None,
        v => Some(v),
    }
}

/// Forget the live-connection RTT, so [`best_ping_ms`] falls back to the SLP
/// figure. Called while the in-game ping is off (adaptive bed timing disabled).
pub fn clear_live_ping() {
    LATEST_LIVE_PING_MS.store(0, Ordering::Relaxed);
}

/// Best available RTT for timing decisions: the live-connection figure when we
/// have one, else the SLP fallback. This is what bed timing should lead by.
pub fn best_ping_ms() -> Option<u64> {
    latest_live_ping_ms().or_else(latest_ping_ms)
}

/// Whether ping-adaptive bed timing is currently enabled (backend-controlled).
pub fn adaptive_bed_enabled() -> bool {
    ADAPTIVE_BED_TIMING.load(Ordering::Relaxed)
}

// ── live-connection RTT correlation (F3+3 ping) ──────────────────────────────
// The pinger records a token + send time; the packet handler matches the pong's
// token and publishes the RTT. Lock-free: only the most-recent ping is tracked
// (older pongs are ignored), which is all bed timing needs.
static PROCESS_START: Lazy<Instant> = Lazy::new(Instant::now);
static PING_COUNTER: AtomicU64 = AtomicU64::new(0);
static PING_TOKEN: AtomicU64 = AtomicU64::new(0);
static PING_SENT_MICROS: AtomicU64 = AtomicU64::new(0);

/// Where vanilla's clock would have stood when this process started. Vanilla
/// puts `Util.getMillis()` (`System.nanoTime() / 1e6`) in every ping token,
/// and that clock counts from boot on Linux and Windows.
static CLOCK_ORIGIN_MS: Lazy<u64> = Lazy::new(|| {
    let _ = *PROCESS_START;
    std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|uptime| uptime.split_whitespace().next()?.parse::<f64>().ok())
        .map(|secs| (secs * 1000.0) as u64)
        // no /proc: a machine up between one hour and three days
        .unwrap_or_else(|| rand::random_range(3_600_000..259_200_000))
});

/// vanilla `Util.getMillis()`: the ping token a vanilla client sends, both on
/// the game connection (F3 network chart) and in a server-list status ping.
pub fn vanilla_millis() -> u64 {
    let origin = *CLOCK_ORIGIN_MS;
    origin + PROCESS_START.elapsed().as_millis() as u64
}

/// Allocate a token for a new ping and record its send time. The returned token
/// must be placed in `ServerboundPingRequest.time`.
///
/// The token is [`vanilla_millis`], as vanilla's `PingDebugMonitor` sends;
/// a counter from 1 is a token no vanilla client sends. It is bumped past the
/// last one so two pings in the same millisecond never share it.
pub fn ping_request_started() -> u64 {
    let now = vanilla_millis();
    let mut last = PING_COUNTER.load(Ordering::Relaxed);
    let token = loop {
        let token = now.max(last + 1);
        match PING_COUNTER.compare_exchange_weak(last, token, Ordering::Relaxed, Ordering::Relaxed)
        {
            Ok(_) => break token,
            Err(seen) => last = seen,
        }
    };
    PING_SENT_MICROS.store(
        PROCESS_START.elapsed().as_micros() as u64,
        Ordering::Relaxed,
    );
    // Publish the token last so a matching pong always sees a consistent send time.
    PING_TOKEN.store(token, Ordering::Release);
    token
}

/// Record a pong carrying `token`. Updates [`LATEST_LIVE_PING_MS`] when it
/// matches the outstanding request.
pub fn record_pong(token: u64) {
    if token != PING_TOKEN.load(Ordering::Acquire) {
        return;
    }
    let now = PROCESS_START.elapsed().as_micros() as u64;
    let sent = PING_SENT_MICROS.load(Ordering::Relaxed);
    if now >= sent {
        let rtt_ms = ((now - sent) + 500) / 1000; // round to nearest ms
        LATEST_LIVE_PING_MS.store(rtt_ms.max(1), Ordering::Relaxed);
    }
}

fn write_varint(buf: &mut Vec<u8>, mut value: u32) {
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        buf.push(byte);
        if value == 0 {
            break;
        }
    }
}

fn write_string(buf: &mut Vec<u8>, s: &str) {
    write_varint(buf, s.len() as u32);
    buf.extend_from_slice(s.as_bytes());
}

/// Prefix a packet payload with its length as a varint.
fn frame(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 5);
    write_varint(&mut out, payload.len() as u32);
    out.extend_from_slice(payload);
    out
}

async fn read_varint<R: AsyncReadExt + Unpin>(r: &mut R) -> Result<i32> {
    let mut num: u32 = 0;
    let mut shift = 0u32;
    loop {
        let byte = r.read_u8().await?;
        num |= ((byte & 0x7f) as u32) << shift;
        if byte & 0x80 == 0 {
            break;
        }
        shift += 7;
        if shift >= 35 {
            return Err(anyhow!("varint too long"));
        }
    }
    Ok(num as i32)
}

/// Perform one SLP handshake + status request + ping/pong and return the
/// ping→pong round-trip time. Connection/handshake setup is excluded — only the
/// dedicated ping packet is timed, isolating true RTT.
pub async fn ping_once(host: &str, port: u16, timeout: Duration) -> Result<Duration> {
    let work = async {
        let mut stream = TcpStream::connect((host, port)).await?;
        stream.set_nodelay(true).ok();

        // Handshake → next_state = 1 (status).
        let mut hs = Vec::new();
        write_varint(&mut hs, 0x00); // packet id
        write_varint(&mut hs, azalea_protocol::packets::PROTOCOL_VERSION as u32);
        write_string(&mut hs, host);
        hs.extend_from_slice(&port.to_be_bytes());
        write_varint(&mut hs, 1); // next state
        stream.write_all(&frame(&hs)).await?;

        // Status request (empty body).
        let mut sr = Vec::new();
        write_varint(&mut sr, 0x00);
        stream.write_all(&frame(&sr)).await?;

        // Status response: length, then packet id + JSON. Read and discard.
        let resp_len = read_varint(&mut stream).await?;
        if !(0..=4_000_000).contains(&resp_len) {
            return Err(anyhow!("bad status length {resp_len}"));
        }
        let mut resp = vec![0u8; resp_len as usize];
        stream.read_exact(&mut resp).await?;

        // Ping with vanilla's token, Util.getMillis(); time only the round-trip.
        let token = vanilla_millis() as i64;
        let mut pi = Vec::new();
        write_varint(&mut pi, 0x01);
        pi.extend_from_slice(&token.to_be_bytes());
        let t0 = Instant::now();
        stream.write_all(&frame(&pi)).await?;

        // Pong: length, packet id (0x01), i64 token.
        let _len = read_varint(&mut stream).await?;
        let pid = read_varint(&mut stream).await?;
        let mut payload = [0u8; 8];
        stream.read_exact(&mut payload).await?;
        let rtt = t0.elapsed();
        if pid != 0x01 {
            return Err(anyhow!("unexpected pong packet id {pid}"));
        }
        Ok::<Duration, anyhow::Error>(rtt)
    };

    tokio::time::timeout(timeout, work)
        .await
        .map_err(|_| anyhow!("ping timed out"))?
}

/// Aggregate stats from a burst of pings.
pub struct PingStats {
    pub avg: Duration,
    pub min: Duration,
    pub max: Duration,
    pub count: usize,
}

/// Measure `count` pings spaced `gap` apart, update [`LATEST_PING_MS`] with the
/// average, and return the stats. Errors only if **every** ping failed.
pub async fn measure(count: usize, gap: Duration) -> Result<PingStats> {
    let mut samples: Vec<Duration> = Vec::with_capacity(count);
    for i in 0..count {
        if i > 0 {
            tokio::time::sleep(gap).await;
        }
        if let Ok(rtt) = ping_once(HYPIXEL_HOST, HYPIXEL_PORT, Duration::from_secs(5)).await {
            samples.push(rtt);
        }
    }
    if samples.is_empty() {
        return Err(anyhow!("all pings failed"));
    }
    let sum: Duration = samples.iter().copied().sum();
    let avg = sum / samples.len() as u32;
    let min = *samples.iter().min().unwrap();
    let max = *samples.iter().max().unwrap();
    LATEST_PING_MS.store(avg.as_millis() as u64, Ordering::Relaxed);
    Ok(PingStats {
        avg,
        min,
        max,
        count: samples.len(),
    })
}

/// Whether the background refresher should probe now: only bed timing reads
/// the figure, and only while adaptive timing is on and the live connection
/// has no RTT of its own.
fn background_probe_wanted() -> bool {
    adaptive_bed_enabled() && latest_live_ping_ms().is_none()
}

/// Spawn a background task that refreshes [`LATEST_PING_MS`] every `interval`
/// (4 pings each pass), but only while [`background_probe_wanted`].
///
/// A vanilla client status-pings a server while its multiplayer screen is
/// open. Four status pings a minute, around the clock, from the machine's own
/// address (the probe does not go through the bot's proxy) were sent whether
/// or not anything used the figure.
pub fn spawn_background_refresher(interval: Duration) {
    tokio::spawn(async move {
        // Small initial delay so startup isn't competing for the network.
        tokio::time::sleep(Duration::from_secs(10)).await;
        loop {
            if background_probe_wanted() {
                let _ = measure(4, Duration::from_millis(200)).await;
            }
            tokio::time::sleep(interval).await;
        }
    });
}

#[cfg(test)]
mod tests {
    #[test]
    fn targets_minecraft_26_3_protocol() {
        assert_eq!(azalea_protocol::packets::VERSION_NAME, "26.3");
        assert_eq!(azalea_protocol::packets::PROTOCOL_VERSION, 777);
    }

    #[test]
    fn ping_tokens_count_like_vanillas_clock() {
        let first = super::ping_request_started();
        let second = super::ping_request_started();
        assert!(second > first);
        // vanilla's Util.getMillis(), not a counter from 1
        assert!(first + 1_000 >= super::vanilla_millis());
    }

    #[test]
    fn a_cleared_live_ping_falls_back_to_the_slp_figure() {
        use std::sync::atomic::Ordering;
        super::LATEST_PING_MS.store(42, Ordering::Relaxed);
        super::LATEST_LIVE_PING_MS.store(7, Ordering::Relaxed);
        assert_eq!(super::best_ping_ms(), Some(7));
        super::clear_live_ping();
        assert_eq!(super::latest_live_ping_ms(), None);
        assert_eq!(super::best_ping_ms(), Some(42));
    }
}
