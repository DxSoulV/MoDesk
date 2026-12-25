//! v3 273 (M3-d/e): the controlled side's tunnel usage reporter.
//!
//! Every port-forward/SOCKS channel task feeds its byte counts here; a
//! background task batches the deltas and POSTs them to
//! `POST {api}/api/tunnel/report` every `report_interval` seconds, plus a
//! final report when a session ends. The wire body matches
//! `request.TunnelReportForm` on the api side (nonce-keyed idempotency).
//!
//! Design notes:
//! - Reporting is best-effort (fail-open per T5): a network failure keeps the
//!   deltas locally and retries on the next tick; nothing blocks the data
//!   plane on it.
//! - Quota polling (`GET /api/tunnel/quota`) shares the same task; the cached
//!   decision is what `on_open` consults for the fast local deny, and an
//!   `allow=false` in a report reply closes the tunnel's channels (hard mode).
//! - Sessions are keyed by the mux tunnel's login: one `session_id` per
//!   tunnel (uuid per connection task would multiply rows without adding
//!   information — the api aggregates by user anyway).

use hbb_common::{
    log,
    serde_json::{json, Value},
    tokio::{
        self,
        sync::mpsc,
        time::{interval, Duration},
    },
    ResultType,
};
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex as StdMutex,
    },
    time::{SystemTime, UNIX_EPOCH},
};

/// Fallback report cadence; the server's `report_interval` overrides it once
/// the first quota reply arrives.
const DEFAULT_REPORT_INTERVAL_SECS: u64 = 60;
const MIN_REPORT_INTERVAL_SECS: u64 = 15;
const QUOTA_REFRESH_SECS: u64 = 300;

/// The cached decision the data plane consults. `None` = unknown (never
/// polled, or the api is unreachable): fail-open per T5.
pub struct QuotaDecision {
    pub enabled: bool,
    pub allow_forward: bool,
    pub allow_reverse: bool,
    pub monthly_used: i64,
    pub monthly_limit: i64,
    pub overdrawn: bool,
    pub overdraw_balance: i64,
    pub max_sessions: i32,
    pub rate_limit_kbps: i32,
}

impl QuotaDecision {
    /// Whether new channels may open. Unknown = allowed (fail-open).
    pub fn allows_new_channels(&self) -> bool {
        !self.enabled
            || self.allow_forward
            || self.allow_reverse
    }
}

/// What a channel task reports.
pub enum MeterEvent {
    /// Bytes a channel moved. (up = client->target direction.)
    Delta { up: u64, down: u64 },
    /// The tunnel ended: send a final report now.
    SessionClosed,
}

struct SessionState {
    up: AtomicU64,
    down: AtomicU64,
    /// Set when the api said no: every later `Delta` is still counted (the
    /// usage is real) but `channels_allowed` reads false for closes.
    denied: StdMutex<bool>,
}

/// One tunnel login = one reporter session. `Direct` rides along for the
/// report body (P2P vs relay is the api's billing-source switch).
pub struct TunnelMeter {
    peer_id: String,
    from_peer: String,
    session_id: String,
    direction: i32,
    direct: bool,
    state: Arc<SessionState>,
    tx: mpsc::UnboundedSender<MeterEvent>,
    /// False once the reporter task ended (tunnel closed): further counts are
    /// held nowhere and `finish()` becomes a no-op.
    live: StdMutex<bool>,
}

impl TunnelMeter {
    /// Spawns the reporter task for one tunnel session. Also owns the quota
    /// cache shared by all tunnel sessions of this process: the cache is
    /// process-global (per-user), so the first session creates it and the
    /// last one drops its ref.
    pub fn start(
        peer_id: String,
        from_peer: String,
        session_id: String,
        direction: i32,
        direct: bool,
    ) -> Arc<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        let meter = Arc::new(Self {
            peer_id,
            from_peer,
            session_id,
            direction,
            direct,
            state: Arc::new(SessionState {
                up: AtomicU64::new(0),
                down: AtomicU64::new(0),
                denied: StdMutex::new(false),
            }),
            tx,
            live: StdMutex::new(true),
        });
        let task_meter = meter.clone();
        tokio::spawn(run_reporter(task_meter, rx));
        meter
    }

    /// A channel task pushes its byte deltas. Cheap: two原子 adds and a
    /// channel send; never blocks the relay loop.
    pub fn record(&self, up: u64, down: u64) {
        self.state.up.fetch_add(up, Ordering::Relaxed);
        self.state.down.fetch_add(down, Ordering::Relaxed);
        let _ = self.tx.send(MeterEvent::Delta { up, down });
    }

    /// The api said no (hard mode): channels close now.
    pub fn mark_denied(&self) {
        *self.state.denied.lock().unwrap() = true;
    }

    pub fn is_denied(&self) -> bool {
        *self.state.denied.lock().unwrap()
    }

    /// Final report; the reporter task resolves the last delta and stops.
    pub fn finish(&self) {
        if *self.live.lock().unwrap() {
            *self.live.lock().unwrap() = false;
            let _ = self.tx.send(MeterEvent::SessionClosed);
        }
    }

    fn snapshot(&self) -> (u64, u64) {
        (
            self.state.up.load(Ordering::Relaxed),
            self.state.down.load(Ordering::Relaxed),
        )
    }
}

impl Drop for TunnelMeter {
    fn drop(&mut self) {
        self.finish();
    }
}

static QUOTA: StdMutex<Option<(QuotaDecision, SystemTime)>> = StdMutex::new(None);
static REPORT_INTERVAL: AtomicU64 = AtomicU64::new(DEFAULT_REPORT_INTERVAL_SECS);

/// Quick local check for `on_open`: unknown quota = fail-open (T5).
pub fn channels_allowed() -> bool {
    let guard = QUOTA.lock().unwrap();
    match guard.as_ref() {
        Some((d, _)) => d.allows_new_channels(),
        None => true,
    }
}

/// Cached rate limit for relayed sessions (KB/s), 0 = unlimited.
pub fn rate_limit_kbps() -> i32 {
    let guard = QUOTA.lock().unwrap();
    guard.as_ref().map(|(d, _)| d.rate_limit_kbps).unwrap_or(0)
}

/// True when the quota says overdrawn and a notify is due (once per state
/// change), used by the UI hook to raise the overdraft toast.
pub fn overdraft_notice_due() -> Option<(i64, i64)> {
    let mut guard = QUOTA.lock().unwrap();
    let (d, refreshed_at) = guard.as_ref()?;
    if !d.overdrawn {
        return None;
    }
    // Re-notify at most every 10 minutes while overdrawn.
    if refreshed_at.elapsed().unwrap_or_default().as_secs() < 600 {
        return None;
    }
    let used = d.monthly_used;
    let balance = d.overdraw_balance;
    let now = SystemTime::now();
    *guard = Some((clone_decision(d), now));
    Some((used, balance))
}

fn clone_decision(d: &QuotaDecision) -> QuotaDecision {
    QuotaDecision {
        enabled: d.enabled,
        allow_forward: d.allow_forward,
        allow_reverse: d.allow_reverse,
        monthly_used: d.monthly_used,
        monthly_limit: d.monthly_limit,
        overdrawn: d.overdrawn,
        overdraw_balance: d.overdraw_balance,
        max_sessions: d.max_sessions,
        rate_limit_kbps: d.rate_limit_kbps,
    }
}

fn api_server() -> String {
    let api = crate::ui_interface::get_api_server();
    if api.is_empty() {
        return api;
    }
    format!(
        "{}/api/tunnel",
        api.trim_end_matches('/')
    )
}

async fn run_reporter(meter: Arc<TunnelMeter>, mut rx: mpsc::UnboundedReceiver<MeterEvent>) {
    // Poll the quota first (it also sets the report cadence), then report on
    // the tick. Failures leave the cache untouched: unknown = fail-open.
    poll_quota().await;
    let mut tick = interval(Duration::from_secs(
        REPORT_INTERVAL.load(Ordering::Relaxed).max(MIN_REPORT_INTERVAL_SECS),
    ));
    let mut quota_tick = interval(Duration::from_secs(QUOTA_REFRESH_SECS));
    let mut last_reported = (0u64, 0u64);
    loop {
        let mut closed = false;
        tokio::select! {
            ev = rx.recv() => match ev {
                Some(MeterEvent::Delta { .. }) => {} // counted in state already
                Some(MeterEvent::SessionClosed) | None => {
                    closed = true;
                }
            },
            _ = tick.tick() => {
                if let Some(denied) = send_report(&meter, &mut last_reported, false).await {
                    if denied {
                        meter.mark_denied();
                    }
                }
            }
            _ = quota_tick.tick() => {
                poll_quota().await;
            }
        }
        if closed {
            let _ = send_report(&meter, &mut last_reported, true).await;
            log::debug!(
                "tunnel meter: session {} closed (up {}, down {})",
                meter.session_id,
                meter.state.up.load(Ordering::Relaxed),
                meter.state.down.load(Ordering::Relaxed)
            );
            return;
        }
    }
}

/// POST the delta since the last accepted report. Returns Some(denied) when
/// the api answered `allow: false`.
async fn send_report(
    meter: &TunnelMeter,
    last_reported: &mut (u64, u64),
    final_report: bool,
) -> Option<bool> {
    let url = {
        let base = api_server();
        if base.is_empty() {
            return None;
        }
        format!("{}/report", base)
    };
    let (up_total, down_total) = meter.snapshot();
    let (dup, ddown) = (
        up_total.saturating_sub(last_reported.0),
        down_total.saturating_sub(last_reported.1),
    );
    if dup == 0 && ddown == 0 && !final_report {
        return None;
    }
    let (rt, auth) = auth_header();
    let body = json!({
        "session_id": meter.session_id,
        "peer_id": meter.peer_id,
        "from_peer": meter.from_peer,
        "direction": meter.direction,
        "direct": meter.direct,
        "delta_up": dup as i64,
        "delta_down": ddown as i64,
        "nonce": format!("{}-{}", meter.session_id, now_millis()),
    });
    let header = if auth.is_empty() {
        String::new()
    } else {
        format!("Authorization: {}", auth)
    };
    match crate::post_request_with_status(url, body.to_string(), &header).await {
        Ok((status, text)) if (200..300).contains(&status) => {
            last_reported.0 = up_total;
            last_reported.1 = down_total;
            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                // api returns the bare result object: {"allow": false, ...}
                if v.get("allow").and_then(Value::as_bool) == Some(false) {
                    return Some(true);
                }
            }
            None
        }
        Ok((status, _)) => {
            log::debug!("tunnel meter: report rejected status {}", status);
            None
        }
        Err(e) => {
            // Fail-open (T5): deltas stay unreported; the next tick retries.
            log::debug!("tunnel meter: report failed: {}", e);
            None
        }
    }
}

async fn poll_quota() {
    let url = {
        let base = api_server();
        if base.is_empty() {
            return;
        }
        format!("{}/quota", base)
    };
    let (_, auth) = auth_header();
    if auth.is_empty() {
        // Not logged in to a MoDesk api: reporting stays on, quota unknown.
        return;
    }
    let header = format!("{{\"Authorization\":\"{}\"}}", auth);
    match crate::http_request(&url, "get", None, &header).await {
        Ok(text) => {
            // Envelope: {"status_code":u16,"headers":{...},"body":"..."}
            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                if v.get("status_code").and_then(Value::as_u64) == Some(200) {
                    if let Some(body) = v.get("body").and_then(Value::as_str) {
                        if let Some(d) = parse_quota(body) {
                            let mut guard = QUOTA.lock().unwrap();
                            *guard = Some((d, SystemTime::now()));
                            if let Some(iv) = parse_report_interval(body) {
                                REPORT_INTERVAL
                                    .store(iv.max(MIN_REPORT_INTERVAL_SECS), Ordering::Relaxed);
                            }
                        }
                    }
                }
            }
        }
        Err(_) => {}
    }
}

fn parse_quota(text: &str) -> Option<QuotaDecision> {
    let v = serde_json::from_str::<Value>(text).ok()?;
    // Unwrap the response envelope if present (api Success payload).
    let v = v.get("data").unwrap_or(&v);
    Some(QuotaDecision {
        enabled: v.get("enabled").and_then(Value::as_bool)?,
        allow_forward: v.get("allow_forward").and_then(Value::as_bool).unwrap_or(false),
        allow_reverse: v.get("allow_reverse").and_then(Value::as_bool).unwrap_or(false),
        monthly_used: v.get("monthly_used").and_then(Value::as_i64).unwrap_or(0),
        monthly_limit: v.get("monthly_limit").and_then(Value::as_i64).unwrap_or(0),
        overdrawn: v.get("overdrawn").and_then(Value::as_bool).unwrap_or(false),
        overdraw_balance: v
            .get("overdraw_balance")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        max_sessions: v.get("max_sessions").and_then(Value::as_i64).unwrap_or(0) as i32,
        rate_limit_kbps: v
            .get("rate_limit_kbps")
            .and_then(Value::as_i64)
            .unwrap_or(0) as i32,
    })
}

/// The quota decision also carries the report cadence the admin set.
fn parse_report_interval(text: &str) -> Option<u64> {
    let v = serde_json::from_str::<Value>(text).ok()?;
    let v = v.get("data").unwrap_or(&v);
    v.get("report_interval").and_then(Value::as_u64)
}

/// (logged in, header value). Reporting and quota use the logged-in user's
/// token — the controlled side owns the usage.
fn auth_header() -> (bool, String) {
    let token = crate::ui_interface::get_option("access_token");
    if token.is_empty() {
        (false, "".to_owned())
    } else {
        (true, format!("Bearer {}", token))
    }
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Token bucket for relayed channels (M3-d4). Shared per process: the plan's
// per-channel figure `max(global, plan)` applies session-wide here, which is
// the stricter of the two granularities for enforcement and the simpler one
// to reason about on the wire.
// ---------------------------------------------------------------------------

/// Inner state under one lock; the split-lock version could interleave a
/// rate change between the token refill and the capacity clamp.
#[derive(Clone, Copy)]
struct BucketState {
    /// Bytes per second; `f64::INFINITY` = unconstrained.
    rate: f64,
    capacity: f64,
    tokens: f64,
    last: std::time::Instant,
}

pub struct TokenBucket {
    state: StdMutex<BucketState>,
}

impl TokenBucket {
    pub fn new(kbps: i32) -> Self {
        let rate = kbps_to_bps(kbps);
        Self {
            state: StdMutex::new(BucketState {
                rate,
                capacity: rate.max(1.0),
                tokens: rate.max(1.0),
                last: std::time::Instant::now(),
            }),
        }
    }

    /// Apply the plan rate (0 = unconstrained).
    pub fn update_rate(&self, kbps: i32) {
        let rate = kbps_to_bps(kbps);
        let mut s = self.state.lock().unwrap();
        s.rate = rate;
        // Refill under the new rate first so a rate change cannot zero out
        // tokens that the old rate had already granted.
        let now = std::time::Instant::now();
        s.tokens = (s.tokens + now.duration_since(s.last).as_secs_f64() * s.rate)
            .min(s.capacity.max(s.tokens));
        s.last = now;
        if rate.is_infinite() {
            s.capacity = f64::INFINITY;
        } else {
            s.capacity = rate;
        }
        s.tokens = s.tokens.min(s.capacity);
    }

    /// Consume `n` bytes, parking until affordable. Zero rate returns at
    /// once; a frame larger than the whole bucket drains it rather than
    /// waiting forever. The wait happens outside the lock.
    pub async fn consume(&self, n: usize) {
        loop {
            // How long to sleep before the next attempt, if any.
            let wait = {
                let mut s = self.state.lock().unwrap();
                let now = std::time::Instant::now();
                s.tokens = (s.tokens + now.duration_since(s.last).as_secs_f64() * s.rate)
                    .min(s.capacity);
                s.last = now;
                if s.rate.is_infinite() {
                    return;
                }
                if s.tokens >= n as f64 {
                    s.tokens -= n as f64;
                    return;
                }
                // A frame bigger than the bucket can never be "affordable":
                // charge the full bucket and take the rest as credit debt the
                // next refills repay, bounding the wait to n/rate overall.
                if n as f64 > s.capacity {
                    let debt = n as f64 - s.tokens;
                    s.tokens = -debt;
                    // Debt repays at the token rate; don't wait the full span
                    // again or the effective rate halves.
                    return;
                }
                ((n as f64 - s.tokens) / s.rate).max(0.001)
            };
            tokio::time::sleep(Duration::from_secs_f64(wait)).await;
        }
    }
}

fn kbps_to_bps(kbps: i32) -> f64 {
    if kbps <= 0 {
        f64::INFINITY
    } else {
        (kbps as f64) * 1024.0 / 8.0
    }
}

lazy_static::lazy_static! {
    static ref RELAY_BUCKET: TokenBucket = TokenBucket::new(0);
}

/// Apply the cached rate limit to one relayed frame. Called by the channel
/// pump when direct=false.
pub async fn relay_limit(n: usize) {
    RELAY_BUCKET.update_rate(rate_limit_kbps());
    RELAY_BUCKET.consume(n).await;
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_decision_fail_open_when_disabled() {
        let d = QuotaDecision {
            enabled: false,
            allow_forward: false,
            allow_reverse: false,
            monthly_used: 0,
            monthly_limit: 0,
            overdrawn: false,
            overdraw_balance: 0,
            max_sessions: 0,
            rate_limit_kbps: 0,
        };
        assert!(d.allows_new_channels(), "disabled feature must fail open");
        let d2 = QuotaDecision {
            enabled: true,
            allow_forward: true,
            ..d
        };
        assert!(d2.allows_new_channels());
        let d3 = QuotaDecision {
            enabled: true,
            allow_forward: false,
            allow_reverse: false,
            ..d2
        };
        assert!(!d3.allows_new_channels());
    }

    #[test]
    fn quota_parsing_handles_envelope_and_bare() {
        let bare = r#"{"enabled":true,"allow_forward":true,"allow_reverse":false,
            "monthly_used":10,"monthly_limit":100,"overdrawn":false,
            "overdraw_balance":90,"max_sessions":2,"rate_limit_kbps":4096}"#;
        let d = parse_quota(bare).unwrap();
        assert!(d.enabled && d.allow_forward && !d.allow_reverse);
        assert_eq!(d.rate_limit_kbps, 4096);
        let enveloped = format!(r#"{{"code":0,"data":{}}}"#, bare);
        let d2 = parse_quota(&enveloped).unwrap();
        assert!(d2.enabled);
        assert_eq!(parse_report_interval(&enveloped), None);
        let with_interval = format!(
            r#"{{"code":0,"data":{{"report_interval":45,"enabled":false}}}}"#
        );
        assert_eq!(parse_report_interval(&with_interval), Some(45));
    }

    #[tokio::test]
    async fn token_bucket_unlimited_without_rate() {
        let b = TokenBucket::new(0);
        b.update_rate(0);
        let t0 = std::time::Instant::now();
        // Infinite rate returns without parking, so any runtime drives it.
        b.consume(1 << 20).await;
        assert!(t0.elapsed().as_millis() < 50, "unlimited must not wait");
    }

    #[test]
    fn token_bucket_throttles() {
        // hbb_common's tokio is a pinned build: a plain `#[tokio::test]`
        // runtime from the dev tokio cannot drive its sleep. The mux tests
        // build the runtime the same way.
        let rt = hbb_common::tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let b = TokenBucket::new(8); // 8 KB/s => capacity 1024 B
            // Frame 1: within capacity, instant (bucket starts full).
            let t0 = std::time::Instant::now();
            b.consume(1000).await;
            assert!(t0.elapsed().as_millis() < 800, "full bucket must not wait");
            // Frame 2: 1000 B against the 24 B left must wait ~1s at 1 KiB/s.
            let t1 = std::time::Instant::now();
            match hbb_common::tokio::time::timeout(Duration::from_secs(10), b.consume(1000)).await
            {
                Ok(()) => {}
                Err(_) => panic!("consume did not finish in 10s"),
            }
            assert!(
                t1.elapsed().as_millis() >= 800,
                "throttled frame must take about a second, took {}ms",
                t1.elapsed().as_millis()
            );
            // A frame larger than the whole bucket returns without hanging
            // (drain-and-debt), which is the regression this pins.
            let t2 = std::time::Instant::now();
            b.consume(4096).await;
            assert!(
                t2.elapsed().as_millis() < 1500,
                "oversized frame must not wait for a full bucket"
            );
        });
    }

    #[test]
    fn meter_counts_and_reports_closed_session() {
        // Same pinned-tokio runtime as the mux tests: the reporter task's
        // interval comes from hbb_common's tokio build.
        let rt = hbb_common::tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let m = TunnelMeter::start("peer".into(), "from".into(), "sess-1".into(), 1, true);
            m.record(100, 200);
            m.record(50, 0);
            hbb_common::tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(m.snapshot(), (150, 200));
            m.finish();
            // finish is idempotent.
            m.finish();
        });
    }
}
