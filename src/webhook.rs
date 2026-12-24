use once_cell::sync::Lazy;
use tracing::warn;

// Shared HTTP client - reqwest clients are designed to be cloned/reused
static HTTP_CLIENT: Lazy<reqwest::Client> = Lazy::new(|| {
    reqwest::Client::builder()
        .build()
        .expect("Failed to build reqwest client")
});

/// Return the relay endpoint URL.
///
/// The value is first looked up at **compile time** via `option_env!`.  When the
/// release CI sets `BAF_NOTIFY_RELAY_URL` as a build environment variable the URL
/// is baked directly into the binary — users never need to configure anything.
/// During local development the runtime environment variable of the same name is
/// used as a fallback, so you can test without a full rebuild.  If neither is
/// set, public-channel notifications are silently skipped.
fn notify_relay_url() -> Option<String> {
    // `option_env!` is evaluated at compile time; returns None when the var is absent.
    const COMPILE_TIME: Option<&str> = option_env!("BAF_NOTIFY_RELAY_URL");
    COMPILE_TIME
        .filter(|s| !s.is_empty())
        .map(|s| s.to_owned())
        .or_else(|| {
            std::env::var("BAF_NOTIFY_RELAY_URL")
                .ok()
                .filter(|s| !s.is_empty())
        })
        // Default every client to the central backend's relay endpoint. The
        // request is still HMAC-signed with BAF_NOTIFY_SECRET, which the backend
        // requires — so an unsigned build simply has its requests rejected.
        .or_else(|| Some(DEFAULT_NOTIFY_RELAY_URL.to_string()))
}

/// Central backend relay endpoint used when no override is configured.
const DEFAULT_NOTIFY_RELAY_URL: &str = "https://backend.auctionflipper.bz/relay";

/// Return the HMAC-SHA256 signing secret.
///
/// Like `notify_relay_url`, the value is baked in at compile time when the CI
/// sets `BAF_NOTIFY_SECRET` during the build.  Falls back to the runtime
/// environment variable for local development.  When present, every relay
/// request is signed so the relay server can reject spoofed requests.
fn notify_relay_secret() -> Option<String> {
    const COMPILE_TIME: Option<&str> = option_env!("BAF_NOTIFY_SECRET");
    COMPILE_TIME
        .filter(|s| !s.is_empty())
        .map(|s| s.to_owned())
        .or_else(|| {
            std::env::var("BAF_NOTIFY_SECRET")
                .ok()
                .filter(|s| !s.is_empty())
        })
}

/// Compute an HMAC-SHA256 hex digest over `message` using `key`.
fn hmac_sha256_hex(key: &str, message: &str) -> String {
    use hmac::{Hmac, Mac};
    type HmacSha256 = Hmac<sha2::Sha256>;
    let mut mac = HmacSha256::new_from_slice(key.as_bytes()).expect("HMAC accepts any key length");
    mac.update(message.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

/// Send an HMAC-signed POST request to the relay endpoint.
///
/// The body is a JSON object:
/// ```json
/// { "event": "<event>", "timestamp": <unix_secs>, "payload": { ... }, "signature": "<hmac_hex>" }
/// ```
///
/// The signature covers `"<event>:<timestamp>:<payload_json>"` using the
/// `BAF_NOTIFY_SECRET` env-var as the key.  If `BAF_NOTIFY_SECRET` is not set,
/// the signature field is omitted so the relay can choose whether to accept
/// unsigned requests (useful during local development).
async fn post_relay(event: &str, payload: serde_json::Value) {
    let Some(relay_url) = notify_relay_url() else {
        tracing::debug!(
            "[Relay] BAF_NOTIFY_RELAY_URL not set — skipping {} notification",
            event
        );
        return;
    };

    let timestamp = now_unix();
    let payload_json = payload.to_string();

    let mut body = serde_json::json!({
        "event": event,
        "timestamp": timestamp,
        "payload": payload,
    });

    if let Some(secret) = notify_relay_secret() {
        let message = format!("{}:{}:{}", event, timestamp, payload_json);
        let sig = hmac_sha256_hex(&secret, &message);
        body.as_object_mut()
            .expect("body is a JSON object")
            .insert("signature".to_string(), serde_json::Value::String(sig));
    }

    if let Err(e) = HTTP_CLIENT.post(&relay_url).json(&body).send().await {
        warn!("[Relay] Failed to send {} notification: {}", event, e);
    }
}

async fn post_embed(webhook_url: &str, payload: serde_json::Value) {
    if let Err(e) = HTTP_CLIENT.post(webhook_url).json(&payload).send().await {
        warn!("[Webhook] Failed to send webhook: {}", e);
    }
}

/// Post an embed with optional text content (used for Discord pings).
async fn post_embed_with_content(
    webhook_url: &str,
    content: Option<&str>,
    payload: serde_json::Value,
) {
    let mut body = payload;
    if let Some(text) = content {
        if let Some(obj) = body.as_object_mut() {
            obj.insert(
                "content".to_string(),
                serde_json::Value::String(text.to_string()),
            );
        }
    }
    if let Err(e) = HTTP_CLIENT.post(webhook_url).json(&body).send().await {
        warn!("[Webhook] Failed to send webhook: {}", e);
    }
}

/// Format a number with M/K suffixes matching TypeScript formatNumber()
fn format_number(n: f64) -> String {
    if n >= 1_000_000.0 {
        format!("{:.2}M", n / 1_000_000.0)
    } else if n >= 1_000.0 {
        format!("{:.2}K", n / 1_000.0)
    } else {
        format!("{:.0}", n)
    }
}

/// Sanitize an item name into an uppercase tag for use as a Coflnet icon URL path component.
/// Converts "Meteor Magma Lord Helmet Skin" → "METEOR_MAGMA_LORD_HELMET_SKIN".
fn sanitize_item_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect::<String>()
        .trim_matches('_')
        .to_string()
}

/// Cache of display-name → Coflnet item tag, so each item is looked up at most once.
static ICON_TAG_CACHE: Lazy<std::sync::Mutex<std::collections::HashMap<String, String>>> =
    Lazy::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// Resolve the Coflnet item tag used for the icon URL. `sanitize_item_name`
/// mangles pets ("[Lvl 69] Pig" → PET_PIG) and reforged/starred gear ("Fabled
/// Scorpion Foil ✪✪✪✪✪" → SCORPION_FOIL), so their icons 500 and show blank.
/// When we have the auction uuid we fetch the exact tag from Coflnet once and
/// cache it by display name; otherwise we fall back to the name-derived tag
/// (fine for simple / bazaar items).
async fn resolve_icon_tag(item_name: &str, auction_uuid: Option<&str>) -> String {
    let uuid = match auction_uuid {
        Some(u) if !u.is_empty() => u,
        _ => return sanitize_item_name(item_name),
    };
    let key = item_name.trim().to_lowercase();
    if let Some(tag) = ICON_TAG_CACHE
        .lock()
        .ok()
        .and_then(|m| m.get(&key).cloned())
    {
        return tag;
    }
    let url = format!("https://sky.coflnet.com/api/auction/{}", uuid);
    match HTTP_CLIENT
        .get(&url)
        .timeout(std::time::Duration::from_secs(6))
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            if let Ok(json) = resp.json::<serde_json::Value>().await {
                if let Some(tag) = json.get("tag").and_then(|t| t.as_str()) {
                    if !tag.is_empty() {
                        if let Ok(mut m) = ICON_TAG_CACHE.lock() {
                            m.insert(key, tag.to_string());
                        }
                        return tag.to_string();
                    }
                }
            }
        }
        Ok(resp) => warn!(
            "[Webhook] auction tag lookup {} -> HTTP {}",
            uuid,
            resp.status()
        ),
        Err(e) => warn!("[Webhook] auction tag lookup failed: {}", e),
    }
    sanitize_item_name(item_name)
}

/// Unix timestamp seconds for Discord relative timestamps
fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Format seconds as a human-readable duration ("2h 5m 30s" etc.)
fn format_duration(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{}h {}m", h, m)
    } else if m > 0 {
        format!("{}m {}s", m, s)
    } else {
        format!("{}s", s)
    }
}

/// Format purse amount with b/m/k suffixes matching TypeScript formatPurse()
/// Examples: 1_404_040_000 → "1.40b", 96_532_000 → "96.53m", 590_278 → "590.3k"
fn format_purse(n: u64) -> String {
    if n >= 1_000_000_000 {
        format!("{:.2}b", n as f64 / 1_000_000_000.0)
    } else if n >= 1_000_000 {
        format!("{:.2}m", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

pub async fn send_webhook_auth_failed(
    ingame_name: &str,
    attempt: u32,
    max_retries: u32,
    error: &str,
    discord_id: Option<&str>,
    webhook_url: &str,
) {
    let description = if attempt >= max_retries {
        format!(
            "**{}** — all {} authentication attempts failed.\nThe process will restart automatically.",
            ingame_name, max_retries
        )
    } else {
        format!(
            "**{}** — authentication failed (attempt {}/{}).\n```\n{}\n```",
            ingame_name, attempt, max_retries, error
        )
    };

    let payload = serde_json::json!({
        "embeds": [{
            "title": "🔒 Authentication Failed",
            "description": description,
            "color": 0xe74c3cu32,
            "footer": {
                "text": format!("BAF - {}", ingame_name),
                "icon_url": format!("https://mc-heads.net/avatar/{}/32.png", ingame_name)
            },
            "timestamp": chrono::Utc::now().to_rfc3339()
        }]
    });
    let ping = discord_id.map(|id| format!("<@{}>", id));
    post_embed_with_content(webhook_url, ping.as_deref(), payload).await;
}

/// Notify (and optionally ping) the owner that a player is visiting the bot's
/// island. `visitor` is the bare Minecraft name (rank/color stripped).
pub async fn send_webhook_island_visitor(
    ingame_name: &str,
    visitor: &str,
    discord_id: Option<&str>,
    webhook_url: &str,
) {
    let payload = serde_json::json!({
        "embeds": [{
            "title": "🏝️ Island Visitor",
            "description": format!("**{}** is visiting your island!", visitor),
            "color": 0x3498dbu32,
            "thumbnail": {
                "url": format!("https://mc-heads.net/avatar/{}/64.png", visitor)
            },
            "footer": {
                "text": format!("BAF - {}", ingame_name),
                "icon_url": format!("https://mc-heads.net/avatar/{}/32.png", ingame_name)
            },
            "timestamp": chrono::Utc::now().to_rfc3339()
        }]
    });
    let ping = discord_id.map(|id| format!("<@{}>", id));
    post_embed_with_content(webhook_url, ping.as_deref(), payload).await;
}

/// Notify (and optionally ping) the owner that the bot's Minecraft name was
/// mentioned by another player in chat. `chat_line` is the full color-stripped
/// chat message for context.
pub async fn send_webhook_name_mention(
    ingame_name: &str,
    chat_line: &str,
    discord_id: Option<&str>,
    webhook_url: &str,
) {
    // Discord code-fence the raw line so @-style text or markdown in the chat
    // message can't trigger extra pings or formatting.
    let safe_line = chat_line.replace('`', "'");
    let payload = serde_json::json!({
        "embeds": [{
            "title": "💬 You were mentioned",
            "description": format!("```\n{}\n```", safe_line),
            "color": 0xf1c40fu32,
            "footer": {
                "text": format!("BAF - {}", ingame_name),
                "icon_url": format!("https://mc-heads.net/avatar/{}/32.png", ingame_name)
            },
            "timestamp": chrono::Utc::now().to_rfc3339()
        }]
    });
    let ping = discord_id.map(|id| format!("<@{}>", id));
    post_embed_with_content(webhook_url, ping.as_deref(), payload).await;
}

pub async fn send_webhook_initialized(
    ingame_name: &str,
    ah_enabled: bool,
    bazaar_enabled: bool,
    connection_id: Option<&str>,
    premium: Option<(&str, &str)>, // (tier, expires)
    webhook_url: &str,
) {
    let mut description = format!(
        "AH Flips: {} | Bazaar Flips: {}\n<t:{}:R>",
        if ah_enabled { "✅" } else { "❌" },
        if bazaar_enabled { "✅" } else { "❌" },
        now_unix()
    );
    if let Some((tier, expires)) = premium {
        description.push_str(&format!("\n\n**Coflnet {}** expires {}", tier, expires));
    }

    let mut fields: Vec<serde_json::Value> = Vec::new();
    if let Some(conn_id) = connection_id {
        fields.push(serde_json::json!({
            "name": "Connection ID",
            "value": format!("`{}`", conn_id),
            "inline": false
        }));
    }

    let embed = if fields.is_empty() {
        serde_json::json!({
            "title": "✓ Started BAF",
            "description": description,
            "color": 0x00ff88u32,
            "footer": {
                "text": format!("BAF - {}", ingame_name),
                "icon_url": format!("https://mc-heads.net/avatar/{}/32.png", ingame_name)
            }
        })
    } else {
        serde_json::json!({
            "title": "✓ Started BAF",
            "description": description,
            "color": 0x00ff88u32,
            "fields": fields,
            "footer": {
                "text": format!("BAF - {}", ingame_name),
                "icon_url": format!("https://mc-heads.net/avatar/{}/32.png", ingame_name)
            }
        })
    };
    let payload = serde_json::json!({ "embeds": [embed] });
    post_embed(webhook_url, payload).await;
}

pub async fn send_webhook_startup_complete(
    ingame_name: &str,
    orders_found: u64,
    ah_enabled: bool,
    bazaar_enabled: bool,
    connection_id: Option<&str>,
    premium: Option<(&str, &str)>, // (tier, expires)
    webhook_url: &str,
) {
    let mut description = format!(
        "Ready to accept flips!\n\nAH Flips: {}\nBazaar Flips: {}",
        if ah_enabled {
            "✅ Enabled"
        } else {
            "❌ Disabled"
        },
        if bazaar_enabled {
            "✅ Enabled"
        } else {
            "❌ Disabled"
        }
    );
    if let Some((tier, expires)) = premium {
        description.push_str(&format!("\n\n**Coflnet {}** expires {}", tier, expires));
    }

    let mut fields = vec![
        serde_json::json!({"name": "1️⃣ Cookie Check", "value": "```✓ Complete```", "inline": true}),
        serde_json::json!({
            "name": "2️⃣ Order Discovery",
            "value": if bazaar_enabled {
                format!("```✓ Found {} order(s)```", orders_found)
            } else {
                "```- Skipped (Bazaar disabled)```".to_string()
            },
            "inline": true
        }),
        serde_json::json!({"name": "3️⃣ Claim Items", "value": "```✓ Complete```", "inline": true}),
    ];
    if let Some(conn_id) = connection_id {
        fields.push(serde_json::json!({
            "name": "Connection ID",
            "value": format!("`{}`", conn_id),
            "inline": false
        }));
    }

    let payload = serde_json::json!({
        "embeds": [{
            "title": "🚀 Startup Workflow Complete",
            "description": description,
            "color": 0x2ecc71u32,
            "fields": fields,
            "footer": {
                "text": format!("BAF - {}", ingame_name),
                "icon_url": format!("https://mc-heads.net/avatar/{}/32.png", ingame_name)
            },
            "timestamp": chrono::Utc::now().to_rfc3339()
        }]
    });
    post_embed(webhook_url, payload).await;
}

// Discord embed field lists read naturally as flat argument lists; a param
// struct would obscure the mapping to webhook JSON.
#[allow(clippy::too_many_arguments)]
pub async fn send_webhook_item_purchased(
    ingame_name: &str,
    item_name: &str,
    price: u64,
    target: Option<u64>,
    profit: Option<i64>,
    purse: Option<u64>,
    buy_speed_ms: Option<u64>,
    via_bed: Option<bool>,
    auction_uuid: Option<&str>,
    finder: Option<&str>,
    received_at_ms: Option<i64>,
    purchased_at_ms: Option<i64>,
    webhook_url: &str,
) {
    let fields = build_purchase_fields(
        price,
        target,
        profit,
        buy_speed_ms,
        via_bed,
        finder,
        auction_uuid,
        received_at_ms,
        purchased_at_ms,
    );
    let safe_item = resolve_icon_tag(item_name, auction_uuid).await;
    let payload = serde_json::json!({
        "embeds": [{
            "title": "🛒 Item Purchased Successfully",
            "description": format!("**{}** • <t:{}:R>", item_name, now_unix()),
            "color": 0x00ff00,
            "fields": fields,
            "thumbnail": {"url": format!("https://sky.coflnet.com/static/icon/{}?size=64", safe_item)},
            "footer": {
                "text": format!("BAF • {}{}", ingame_name,
                    purse.map(|p| format!(" • Purse: {} coins", format_purse(p))).unwrap_or_default()),
                "icon_url": format!("https://mc-heads.net/avatar/{}/32.png", ingame_name)
            }
        }]
    });
    post_embed(webhook_url, payload).await;
}

/// A buy the flip pipeline knows nothing about: the "You purchased X" chat line
/// fired but no flip was in the tracker, so there is no finder, no target and no
/// expected profit. That is what a `/viewauction` buy done by hand looks like.
///
/// Sent instead of the ordinary purchase embed so a hand-bought item is obvious
/// in the feed rather than showing up as a flip with every field blank.
pub async fn send_webhook_manual_purchase(
    ingame_name: &str,
    item_name: &str,
    price: u64,
    purse: Option<u64>,
    buy_speed_ms: Option<u64>,
    auction_uuid: Option<&str>,
    webhook_url: &str,
) {
    let safe_item = resolve_icon_tag(item_name, auction_uuid).await;
    let mut fields = vec![serde_json::json!({
        "name": "💸 Paid",
        "value": format!("```fix\n{} coins\n```", format_number(price as f64)),
        "inline": true
    })];
    if let Some(ms) = buy_speed_ms {
        fields.push(serde_json::json!({
            "name": "⚡ Buy Speed",
            "value": format!("```fix\n{} ms\n```", ms),
            "inline": true
        }));
    }
    if let Some(uuid) = auction_uuid {
        fields.push(serde_json::json!({
            "name": "🔗 Auction",
            "value": format!("[View](https://sky.coflnet.com/auction/{})", uuid),
            "inline": true
        }));
    }
    let payload = serde_json::json!({
        "embeds": [{
            "title": "🖐️ Manual Purchase",
            "description": format!(
                "**{}** • <t:{}:R>\n*Not from a flip — no finder, target or expected profit.*",
                item_name, now_unix()
            ),
            "color": 0xe67e22u32,
            "fields": fields,
            "thumbnail": {"url": format!("https://sky.coflnet.com/static/icon/{}?size=64", safe_item)},
            "footer": {
                "text": format!("BAF • {}{}", ingame_name,
                    purse.map(|p| format!(" • Purse: {} coins", format_purse(p))).unwrap_or_default()),
                "icon_url": format!("https://mc-heads.net/avatar/{}/32.png", ingame_name)
            }
        }]
    });
    post_embed(webhook_url, payload).await;
}

#[allow(clippy::too_many_arguments)]
pub async fn send_webhook_item_sold(
    ingame_name: &str,
    item_name: &str,
    price: u64,
    buyer: &str,
    profit: Option<i64>,
    buy_price: Option<u64>,
    time_to_sell_secs: Option<u64>,
    purse: Option<u64>,
    auction_uuid: Option<&str>,
    webhook_url: &str,
) {
    let safe_item = resolve_icon_tag(item_name, auction_uuid).await;
    let status_emoji = match profit {
        Some(p) if p >= 0 => "✅",
        Some(_) => "❌",
        None => "✅",
    };
    let title = match profit {
        Some(p) if p >= 0 => "Item Sold (Profit)",
        Some(_) => "Item Sold (Loss)",
        None => "Item Sold",
    };
    let mut fields = vec![
        serde_json::json!({
            "name": "👤 Buyer",
            "value": format!("```\n{}\n```", buyer),
            "inline": true
        }),
        serde_json::json!({
            "name": "💵 Sale Price",
            "value": format!("```fix\n{} coins\n```", format_number(price as f64)),
            "inline": true
        }),
    ];
    if let Some(p) = profit {
        let sign = if p >= 0 { "+" } else { "-" };
        let abs_profit = if p >= 0 { p as f64 } else { (-p) as f64 };
        fields.push(serde_json::json!({
            "name": "💰 Net Profit",
            "value": format!("```diff\n{}{} coins\n```", sign, format_number(abs_profit)),
            "inline": true
        }));
        // ROI percentage (matching TypeScript sendWebhookItemSold)
        if let Some(bp) = buy_price {
            if bp > 0 {
                let roi = (p as f64 / bp as f64) * 100.0;
                fields.push(serde_json::json!({
                    "name": "📊 ROI",
                    "value": format!("```{:.1}%```", roi),
                    "inline": true
                }));
            }
        }
    }
    if let Some(secs) = time_to_sell_secs {
        fields.push(serde_json::json!({
            "name": "⏱️ Time to Sell",
            "value": format!("```\n{}\n```", format_duration(secs)),
            "inline": true
        }));
    }
    if let Some(uuid) = auction_uuid {
        if !uuid.is_empty() {
            fields.push(serde_json::json!({
                "name": "🔗 Auction Link",
                "value": format!("[View on Coflnet](https://sky.coflnet.com/auction/{}?refId=9KKPN9)", uuid),
                "inline": false
            }));
        }
    }
    let payload = serde_json::json!({
        "embeds": [{
            "title": format!("{} {}", status_emoji, title),
            "description": format!("**{}** • <t:{}:R>", item_name, now_unix()),
            "color": 0x0099ff,
            "fields": fields,
            "thumbnail": {"url": format!("https://sky.coflnet.com/static/icon/{}?size=64", safe_item)},
            "footer": {
                "text": format!("BAF • {}{}", ingame_name,
                    purse.map(|p| format!(" • Purse: {} coins", format_purse(p))).unwrap_or_default()),
                "icon_url": format!("https://mc-heads.net/avatar/{}/32.png", ingame_name)
            }
        }]
    });
    post_embed(webhook_url, payload).await;
}

// ── Bazaar webhook digest ───────────────────────────────────────────────────
// Individual bazaar orders (placed / collected / cancelled) used to post one
// rich embed each, which is very spammy across many orders. Instead we
// accumulate activity here and a background flusher posts ONE consolidated
// digest embed per window. In-game chat still shows every order individually;
// only the Discord side is batched.

#[derive(Default)]
struct BazaarDigest {
    placed: u32,
    buy_placed: u32,
    sell_placed: u32,
    collected: u32,
    cancelled: u32,
    /// Instasells ("Sold Nx ITEM for C coins!") and their coins.
    instasold: u32,
    instasold_coins: u64,
    net_profit: i64,
    has_profit: bool,
    latest_purse: Option<u64>,
}

/// What the orders window showed at the last check (about once a minute),
/// reported with each digest. Not reset between digests.
#[derive(Default, Clone, Copy)]
struct BazaarStatus {
    open_buys: usize,
    open_sells: usize,
    unclaimed: usize,
    checked_at: Option<u64>,
}

static BAZAAR_STATUS: Lazy<std::sync::Mutex<BazaarStatus>> =
    Lazy::new(|| std::sync::Mutex::new(BazaarStatus::default()));

/// Record the latest read of the in-game orders window for the digest.
pub fn digest_order_status(open_buys: usize, open_sells: usize, unclaimed: usize) {
    if let Ok(mut st) = BAZAAR_STATUS.lock() {
        *st = BazaarStatus {
            open_buys,
            open_sells,
            unclaimed,
            checked_at: Some(now_unix()),
        };
    }
}

impl BazaarDigest {
    fn is_empty(&self) -> bool {
        self.placed == 0
            && self.collected == 0
            && self.cancelled == 0
            && self.instasold == 0
            && !self.has_profit
    }
}

static BAZAAR_DIGEST: Lazy<std::sync::Mutex<BazaarDigest>> =
    Lazy::new(|| std::sync::Mutex::new(BazaarDigest::default()));

/// Record a placed bazaar order for the next digest.
pub fn digest_order_placed(is_buy_order: bool, purse: Option<u64>) {
    if let Ok(mut d) = BAZAAR_DIGEST.lock() {
        d.placed += 1;
        if is_buy_order {
            d.buy_placed += 1;
        } else {
            d.sell_placed += 1;
        }
        if purse.is_some() {
            d.latest_purse = purse;
        }
    }
}

/// Record a collected bazaar order (with its realized profit, if known).
pub fn digest_order_collected(profit: Option<i64>, purse: Option<u64>) {
    if let Ok(mut d) = BAZAAR_DIGEST.lock() {
        d.collected += 1;
        if let Some(p) = profit {
            d.net_profit += p;
            d.has_profit = true;
        }
        if purse.is_some() {
            d.latest_purse = purse;
        }
    }
}

/// Add a realised bazaar profit to the next digest's net profit without
/// counting an order: the bazaar ledger books a sale when Hypixel's claim line
/// arrives, before the collect event counts the order.
pub fn digest_bazaar_profit(profit: i64) {
    if let Ok(mut d) = BAZAAR_DIGEST.lock() {
        d.net_profit += profit;
        d.has_profit = true;
    }
}

/// Record an instasell for the next digest (with its realised profit, if the
/// ledger knew the cost).
pub fn digest_instasell(coins: u64, profit: Option<i64>, purse: Option<u64>) {
    if let Ok(mut d) = BAZAAR_DIGEST.lock() {
        d.instasold += 1;
        d.instasold_coins += coins;
        if let Some(p) = profit {
            d.net_profit += p;
            d.has_profit = true;
        }
        if purse.is_some() {
            d.latest_purse = purse;
        }
    }
}

/// Record a cancelled bazaar order for the next digest.
pub fn digest_order_cancelled(purse: Option<u64>) {
    if let Ok(mut d) = BAZAAR_DIGEST.lock() {
        d.cancelled += 1;
        if purse.is_some() {
            d.latest_purse = purse;
        }
    }
}

/// Spawn the bazaar digest flusher: every `interval_secs`, if any bazaar order
/// activity accumulated, post ONE consolidated embed and reset the accumulator.
pub fn spawn_bazaar_digest_flusher(webhook_url: String, ingame_name: String, interval_secs: u64) {
    let interval = interval_secs.max(10);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(interval)).await;
            // Snapshot + reset under the lock; never hold it across the await.
            let snapshot = {
                match BAZAAR_DIGEST.lock() {
                    Ok(mut d) if !d.is_empty() => std::mem::take(&mut *d),
                    _ => continue,
                }
            };
            post_bazaar_digest(&webhook_url, &ingame_name, &snapshot, interval).await;
        }
    });
}

async fn post_bazaar_digest(
    webhook_url: &str,
    ingame_name: &str,
    d: &BazaarDigest,
    window_secs: u64,
) {
    let net = d.net_profit;
    let color: u32 = if !d.has_profit {
        0x3498db // neutral blue when nothing collected with a profit figure
    } else if net >= 0 {
        0x2ecc71
    } else {
        0xe74c3c
    };
    let mut fields = vec![
        serde_json::json!({"name": "🛒 Placed", "value": format!("```fix\n{}  (BUY {} / SELL {})\n```", d.placed, d.buy_placed, d.sell_placed), "inline": true}),
        serde_json::json!({"name": "✅ Collected", "value": format!("```fix\n{}\n```", d.collected), "inline": true}),
        serde_json::json!({"name": "🚫 Cancelled", "value": format!("```fix\n{}\n```", d.cancelled), "inline": true}),
    ];
    if d.instasold > 0 {
        fields.push(serde_json::json!({
            "name": "⚡ Instasold",
            "value": format!("```fix\n{}  ({} coins)\n```", d.instasold, format_number(d.instasold_coins as f64)),
            "inline": false
        }));
    }
    let status = BAZAAR_STATUS.lock().map(|st| *st).unwrap_or_default();
    if let Some(at) = status.checked_at {
        fields.push(serde_json::json!({
            "name": "📋 Orders now",
            "value": format!(
                "```fix\nBUY {} / SELL {} / waiting to claim {}\n```checked <t:{}:R>",
                status.open_buys, status.open_sells, status.unclaimed, at
            ),
            "inline": false
        }));
    }
    if d.has_profit {
        let sign = if net >= 0 { "+" } else { "-" };
        fields.push(serde_json::json!({
            "name": "💰 Net Profit",
            "value": format!("```diff\n{}{} coins\n```", sign, format_number(net.unsigned_abs() as f64)),
            "inline": false
        }));
    }
    let payload = serde_json::json!({
        "embeds": [{
            "title": "📦 Bazaar Activity",
            "description": format!("Summary of the last {} min • <t:{}:R>", window_secs / 60, now_unix()),
            "color": color,
            "fields": fields,
            "footer": {
                "text": format!("BAF • {}{}", ingame_name,
                    d.latest_purse.map(|p| format!(" • Purse: {} coins", format_purse(p))).unwrap_or_default()),
                "icon_url": format!("https://mc-heads.net/avatar/{}/32.png", ingame_name)
            }
        }]
    });
    post_embed(webhook_url, payload).await;
}

// ── Finder flip feed ─────────────────────────────────────────
// Every flip the private finder finds is queued here and flushed to the
// dedicated `finder_flip_webhook_url` in batches: up to 10 embeds per Discord
// message (the API cap), 2s between messages, tick every 10s. Strictly
// opt-in: when the webhook is unset nothing is queued and no flusher runs,
// and buy/sell notifications are completely unaffected.

static FOUND_FLIP_QUEUE: Lazy<std::sync::Mutex<std::collections::VecDeque<serde_json::Value>>> =
    Lazy::new(|| std::sync::Mutex::new(std::collections::VecDeque::new()));

/// Queue one found flip for the finder flip-feed webhook. Cheap, lock-scoped,
/// never awaited: safe to call from the websocket event loop for every flip.
/// Caller decides the source (only the private finder's flips belong here).
pub fn note_found_flip(flip: &crate::types::Flip) {
    // § color codes do not render in Discord embeds.
    let clean = crate::utils::remove_minecraft_colors(&flip.item_name);
    let clean = clean.trim();
    let title: String = clean.chars().take(120).collect::<String>();
    let buy = flip.starting_bid.max(1) as f64;
    let margin = flip
        .profit_perc
        .map(|p| format!("{:+.1}%", p))
        .unwrap_or_else(|| format!("{:+.0}%", (flip.target as f64 / buy - 1.0) * 100.0));
    let mut footer = "BAF flip feed".to_string();
    if let Some(u) = flip.uuid.as_deref() {
        let short: String = u.chars().take(8).collect();
        footer.push_str(&format!(" • {}", short));
    }
    let embed = serde_json::json!({
        "title": title,
        "color": 0x3498db,
        "fields": [
            {"name": "💰 Buy", "value": format!("```fix\n{} coins\n```", format_number(flip.starting_bid as f64)), "inline": true},
            {"name": "🎯 Target", "value": format!("```fix\n{} coins\n```", format_number(flip.target as f64)), "inline": true},
            {"name": "📈 Margin", "value": format!("```fix\n{}\n```", margin), "inline": true},
        ],
        "footer": {"text": footer},
        "timestamp": chrono::Utc::now().to_rfc3339(),
    });
    if let Ok(mut q) = FOUND_FLIP_QUEUE.lock() {
        // Bound the queue so a dead webhook can't grow memory forever: at
        // 10 embeds per message and a flush every 10s, 200 covers 3+ minutes
        // of burst; older flips are the least interesting, drop them.
        if q.len() >= 200 {
            q.pop_front();
        }
        q.push_back(embed);
    }
}

/// Spawn the finder flip-feed flusher. Every 10s, drain the queue in batches
/// of up to 10 embeds per Discord message with a 2s gap between messages
/// (well inside the webhook rate limit). Only call when the feed webhook is
/// configured.
pub fn spawn_found_flip_flusher(webhook_url: String) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            loop {
                let batch = match FOUND_FLIP_QUEUE.lock() {
                    Ok(mut q) if !q.is_empty() => {
                        let take = q.len().min(10);
                        q.drain(..take).collect::<Vec<_>>()
                    }
                    _ => break,
                };
                let payload = serde_json::json!({ "embeds": batch });
                post_embed(&webhook_url, payload).await;
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
        }
    });
}

/// Per-order bazaar embed. Superseded by the batched digest
/// ([`digest_order_placed`] + [`spawn_bazaar_digest_flusher`]); retained for
/// callers that want a single detailed embed.
#[allow(clippy::too_many_arguments)]
#[allow(dead_code)]
pub async fn send_webhook_bazaar_order_placed(
    ingame_name: &str,
    item_name: &str,
    amount: u64,
    price_per_unit: f64,
    total_price: f64,
    is_buy_order: bool,
    purse: Option<u64>,
    active_orders: usize,
    webhook_url: &str,
) {
    let order_type = if is_buy_order {
        "Buy Order"
    } else {
        "Sell Offer"
    };
    let order_emoji = if is_buy_order { "🛒" } else { "🏷️" };
    let color: u32 = if is_buy_order { 0x00cccc } else { 0xff9900 };
    let safe_item = sanitize_item_name(item_name);
    let payload = serde_json::json!({
        "embeds": [{
            "title": format!("{} Bazaar {} Placed", order_emoji, order_type),
            "description": format!("**{}** • <t:{}:R>", item_name, now_unix()),
            "color": color,
            "fields": [
                {"name": "📦 Amount",       "value": format!("```fix\n{}x\n```", amount),                     "inline": true},
                {"name": "💵 Price/Unit",   "value": format!("```fix\n{} coins\n```", format_number(price_per_unit)), "inline": true},
                {"name": "💰 Total Price",  "value": format!("```fix\n{} coins\n```", format_number(total_price)),    "inline": true},
                {"name": "📊 Order Type",   "value": format!("```\n{}\n```", order_type),                     "inline": true},
                {"name": "📋 Active Orders", "value": format!("```fix\n{}\n```", active_orders),              "inline": true},
            ],
            "thumbnail": {"url": format!("https://sky.coflnet.com/static/icon/{}?size=64", safe_item)},
            "footer": {
                "text": format!("BAF • {}{}", ingame_name,
                    purse.map(|p| format!(" • Purse: {} coins", format_purse(p))).unwrap_or_default()),
                "icon_url": format!("https://mc-heads.net/avatar/{}/32.png", ingame_name)
            }
        }]
    });
    post_embed(webhook_url, payload).await;
}

/// Per-order bazaar embed. Superseded by the batched digest
/// ([`digest_order_collected`] + [`spawn_bazaar_digest_flusher`]).
#[allow(clippy::too_many_arguments)]
#[allow(dead_code)]
pub async fn send_webhook_bazaar_order_collected(
    ingame_name: &str,
    item_name: &str,
    is_buy_order: bool,
    amount: Option<u64>,
    price_per_unit: Option<f64>,
    profit: Option<i64>,
    purse: Option<u64>,
    remaining_orders: usize,
    webhook_url: &str,
) {
    let order_type = if is_buy_order {
        "Buy Order"
    } else {
        "Sell Offer"
    };
    let color: u32 = if is_buy_order {
        0x66FF66
    } else {
        match profit {
            Some(p) if p < 0 => 0xFF4444,
            _ => 0xFFCC00,
        }
    };
    let order_emoji = match profit {
        Some(p) if p < 0 => "❌",
        _ => "✅",
    };
    let title_suffix = if !is_buy_order {
        match profit {
            Some(p) if p >= 0 => " (Profit)",
            Some(_) => " (Loss)",
            None => "",
        }
    } else {
        ""
    };
    let safe_item = sanitize_item_name(item_name);

    let mut fields = vec![
        serde_json::json!({"name": "📊 Order Type", "value": format!("```\n{}\n```", order_type), "inline": false}),
    ];
    if let Some(amt) = amount {
        fields.push(serde_json::json!({"name": "📦 Amount", "value": format!("```fix\n{}x\n```", amt), "inline": true}));
    }
    if let Some(ppu) = price_per_unit {
        fields.push(serde_json::json!({"name": "💵 Price/Unit", "value": format!("```fix\n{} coins\n```", format_number(ppu)), "inline": true}));
        if let Some(amt) = amount {
            let total = ppu * amt as f64;
            fields.push(serde_json::json!({"name": "💰 Total", "value": format!("```fix\n{} coins\n```", format_number(total)), "inline": true}));
        }
    }
    if let Some(p) = profit {
        let sign = if p >= 0 { "+" } else { "-" };
        let abs_profit = if p >= 0 { p as f64 } else { (-p) as f64 };
        fields.push(serde_json::json!({
            "name": if p >= 0 { "💰 Profit" } else { "💸 Loss" },
            "value": format!("```diff\n{}{} coins\n```", sign, format_number(abs_profit)),
            "inline": true
        }));
    }
    fields.push(serde_json::json!({"name": "📋 Remaining Orders", "value": format!("```fix\n{}\n```", remaining_orders), "inline": true}));

    let payload = serde_json::json!({
        "embeds": [{
            "title": format!("{} Bazaar {} Collected{}", order_emoji, order_type, title_suffix),
            "description": format!("**{}** • <t:{}:R>", item_name, now_unix()),
            "color": color,
            "fields": fields,
            "thumbnail": {"url": format!("https://sky.coflnet.com/static/icon/{}?size=64", safe_item)},
            "footer": {
                "text": format!("BAF • {}{}", ingame_name,
                    purse.map(|p| format!(" • Purse: {} coins", format_purse(p))).unwrap_or_default()),
                "icon_url": format!("https://mc-heads.net/avatar/{}/32.png", ingame_name)
            }
        }]
    });
    post_embed(webhook_url, payload).await;
}

/// Per-order bazaar embed. Superseded by the batched digest
/// ([`digest_order_cancelled`] + [`spawn_bazaar_digest_flusher`]).
#[allow(clippy::too_many_arguments)]
#[allow(dead_code)]
pub async fn send_webhook_bazaar_order_cancelled(
    ingame_name: &str,
    item_name: &str,
    is_buy_order: bool,
    amount: Option<u64>,
    price_per_unit: Option<f64>,
    purse: Option<u64>,
    remaining_orders: usize,
    webhook_url: &str,
) {
    let order_type = if is_buy_order {
        "Buy Order"
    } else {
        "Sell Offer"
    };
    let order_emoji = "🚫";
    let color: u32 = 0x808080; // Gray for cancellation
    let safe_item = sanitize_item_name(item_name);

    let mut fields = vec![
        serde_json::json!({"name": "📊 Order Type", "value": format!("```\n{}\n```", order_type), "inline": false}),
    ];
    if let Some(amt) = amount {
        fields.push(serde_json::json!({"name": "📦 Amount", "value": format!("```fix\n{}x\n```", amt), "inline": true}));
    }
    if let Some(ppu) = price_per_unit {
        fields.push(serde_json::json!({"name": "💵 Price/Unit", "value": format!("```fix\n{} coins\n```", format_number(ppu)), "inline": true}));
        if let Some(amt) = amount {
            let total = ppu * amt as f64;
            fields.push(serde_json::json!({"name": "💰 Total", "value": format!("```fix\n{} coins\n```", format_number(total)), "inline": true}));
        }
    }
    fields.push(serde_json::json!({"name": "📋 Remaining Orders", "value": format!("```fix\n{}\n```", remaining_orders), "inline": true}));

    let payload = serde_json::json!({
        "embeds": [{
            "title": format!("{} Bazaar {} Cancelled", order_emoji, order_type),
            "description": format!("**{}** • <t:{}:R>", item_name, now_unix()),
            "color": color,
            "fields": fields,
            "thumbnail": {"url": format!("https://sky.coflnet.com/static/icon/{}?size=64", safe_item)},
            "footer": {
                "text": format!("BAF • {}{}", ingame_name,
                    purse.map(|p| format!(" • Purse: {} coins", format_purse(p))).unwrap_or_default()),
                "icon_url": format!("https://mc-heads.net/avatar/{}/32.png", ingame_name)
            }
        }]
    });
    post_embed(webhook_url, payload).await;
}

/// Webhook sent when the bazaar daily sell value limit is reached.
pub async fn send_webhook_bazaar_daily_limit(ingame_name: &str, webhook_url: &str) {
    let payload = serde_json::json!({
        "embeds": [{
            "title": "⚠️ Bazaar Daily Limit Reached",
            "description": format!("Bazaar flips disabled for **{}** until 0:00 UTC daily reset.", ingame_name),
            "color": 0xFF0000u32,
            "fields": [
                {"name": "⏰ Resets At", "value": format!("<t:{}:R>", next_utc_midnight_unix()), "inline": true},
            ],
            "footer": {
                "text": format!("BAF • {}", ingame_name),
                "icon_url": format!("https://mc-heads.net/avatar/{}/32.png", ingame_name)
            }
        }]
    });
    post_embed(webhook_url, payload).await;
}

/// Unix timestamp of the next 0:00 UTC.
pub fn next_utc_midnight_unix() -> u64 {
    let now = now_unix();
    let secs_since_midnight = now % 86400;
    now + (86400 - secs_since_midnight)
}

pub async fn send_webhook_auction_listed(
    ingame_name: &str,
    item_name: &str,
    starting_bid: u64,
    duration_hours: u64,
    purse: Option<u64>,
    active_listings: usize,
    webhook_url: &str,
) {
    let safe_item = sanitize_item_name(item_name);
    let expires_unix = now_unix() + duration_hours * 3600;
    let payload = serde_json::json!({
        "embeds": [{
            "title": "🏷️ BIN Auction Listed",
            "description": format!("**{}** • <t:{}:R>", item_name, now_unix()),
            "color": 0xe67e22u32,
            "fields": [
                {"name": "💵 BIN Price",  "value": format!("```fix\n{} coins\n```", format_number(starting_bid as f64)), "inline": true},
                {"name": "⏳ Duration",   "value": format!("```\n{}h\n```", duration_hours),                             "inline": true},
                {"name": "📅 Expires",    "value": format!("<t:{}:R>", expires_unix),                                    "inline": true},
                {"name": "📋 Active Listings", "value": format!("```fix\n{}\n```", active_listings),                     "inline": true},
            ],
            "thumbnail": {"url": format!("https://sky.coflnet.com/static/icon/{}?size=64", safe_item)},
            "footer": {
                "text": format!("BAF • {}{}", ingame_name,
                    purse.map(|p| format!(" • Purse: {} coins", format_purse(p))).unwrap_or_default()),
                "icon_url": format!("https://mc-heads.net/avatar/{}/32.png", ingame_name)
            }
        }]
    });
    post_embed(webhook_url, payload).await;
}

pub async fn send_webhook_banned(
    ingame_name: &str,
    reason: &str,
    discord_id: Option<&str>,
    webhook_url: &str,
) {
    let parsed = parse_ban_reason(reason);

    let mut fields: Vec<serde_json::Value> = Vec::new();
    if let Some(duration) = &parsed.duration {
        fields.push(serde_json::json!({
            "name": "⏱️ Duration",
            "value": format!("```\n{}\n```", duration),
            "inline": true
        }));
    }
    if let Some(ban_reason) = &parsed.reason {
        fields.push(serde_json::json!({
            "name": "📋 Reason",
            "value": format!("```\n{}\n```", ban_reason),
            "inline": false
        }));
    }
    if let Some(ban_id) = &parsed.ban_id {
        let id_label = if parsed.is_security_ban {
            "🔖 Block ID"
        } else {
            "🔖 Ban ID"
        };
        fields.push(serde_json::json!({
            "name": id_label,
            "value": format!("`{}`", ban_id),
            "inline": true
        }));
    }
    if let Some(appeal_url) = &parsed.appeal_url {
        fields.push(serde_json::json!({
            "name": "🔗 Appeal",
            "value": appeal_url,
            "inline": true
        }));
    }

    let title = if parsed.is_security_ban {
        "🛡️ Security Ban"
    } else if parsed.is_permanent {
        "⛔ Permanently Banned"
    } else if parsed.duration.is_some() {
        "⛔ Temporarily Banned"
    } else {
        "⛔ Bot Banned / Disconnected"
    };

    let description = if parsed.is_security_ban {
        if parsed.clean_text.is_empty() {
            format!("**{}** has been security blocked.\nCheck <https://www.hypixel.net/security-block> for details.", ingame_name)
        } else {
            format!(
                "**{}** has been security blocked.\n\n{}",
                ingame_name, parsed.clean_text
            )
        }
    } else if parsed.clean_text.is_empty() {
        format!("**{}** has been banned.", ingame_name)
    } else {
        format!(
            "**{}** has been banned.\n\n{}",
            ingame_name, parsed.clean_text
        )
    };

    let mut embed = serde_json::json!({
        "title": title,
        "description": description,
        "color": 0xe74c3cu32,
        "footer": {
            "text": format!("BAF - {}", ingame_name),
            "icon_url": format!("https://mc-heads.net/avatar/{}/32.png", ingame_name)
        },
        "timestamp": chrono::Utc::now().to_rfc3339()
    });
    if !fields.is_empty() {
        embed
            .as_object_mut()
            .expect("embed is a JSON object")
            .insert("fields".to_string(), serde_json::json!(fields));
    }

    let payload = serde_json::json!({ "embeds": [embed] });
    // Triple ping so ban notifications are easily differentiated from other alerts
    let ping = discord_id.map(|id| format!("<@{}> <@{}> <@{}>", id, id, id));
    post_embed_with_content(webhook_url, ping.as_deref(), payload).await;
}

/// Send a public ban notification via the configured relay endpoint.
/// Anonymized — no IGN or user-identifying information.
///
/// The relay endpoint and signing secret are read from the `BAF_NOTIFY_RELAY_URL`
/// and `BAF_NOTIFY_SECRET` environment variables.  If not configured, this is a
/// no-op.
pub async fn send_webhook_banned_public(reason: &str) {
    let parsed = parse_ban_reason(reason);
    let ban_type = if parsed.is_security_ban {
        "security"
    } else if parsed.is_permanent {
        "permanent"
    } else if parsed.duration.is_some() {
        "temporary"
    } else {
        "unknown"
    };
    let mut payload = serde_json::json!({
        "message": "A user of this macro just got banned",
        "banType": ban_type,
    });
    let obj = payload.as_object_mut().expect("payload is a JSON object");
    // Duration and reason only — deliberately omit IGN, ban ID and appeal link so
    // the relay stays anonymous while still reading like a real ban webhook.
    if let Some(duration) = &parsed.duration {
        obj.insert("duration".to_string(), serde_json::json!(duration));
    }
    if let Some(ban_reason) = &parsed.reason {
        obj.insert("reason".to_string(), serde_json::json!(ban_reason));
    }
    post_relay("ban_notify", payload).await;
}

/// Send a webhook when "You cannot view this auction!" is detected (no booster cookie).
/// Pings the user so they can manually log in and buy a booster cookie.
pub async fn send_webhook_no_cookie(
    ingame_name: &str,
    discord_id: Option<&str>,
    webhook_url: &str,
) {
    let payload = serde_json::json!({
        "embeds": [{
            "title": "🍪 No Booster Cookie",
            "description": format!(
                "**{}** received \"You cannot view this auction!\" — this usually means the account has no active booster cookie.\n\nPlease log in manually and buy a booster cookie, then start the bot again.",
                ingame_name
            ),
            "color": 0xe67e22u32,
            "footer": {
                "text": format!("BAF - {}", ingame_name),
                "icon_url": format!("https://mc-heads.net/avatar/{}/32.png", ingame_name)
            },
            "timestamp": chrono::Utc::now().to_rfc3339()
        }]
    });
    // Triple ping so the user notices immediately
    let ping = discord_id.map(|id| format!("<@{}> <@{}> <@{}>", id, id, id));
    post_embed_with_content(webhook_url, ping.as_deref(), payload).await;
}

pub async fn send_webhook_auction_cancelled(
    ingame_name: &str,
    item_name: &str,
    starting_bid: u64,
    purse: Option<u64>,
    remaining_listings: usize,
    webhook_url: &str,
) {
    // Same tag resolution the flip webhooks use — `sanitize_item_name` derives a
    // bogus tag for pets and reforged/starred gear, which coflnet answers with a
    // 500 and Discord renders as a blank thumbnail.
    let safe_item = resolve_icon_tag(item_name, None).await;
    let payload = serde_json::json!({
        "embeds": [{
            "title": "❌ Auction Cancelled",
            "description": format!("**{}** • <t:{}:R>", item_name, now_unix()),
            "color": 0xe74c3cu32,
            "fields": [
                {"name": "💵 Starting Bid", "value": format!("```fix\n{} coins\n```", format_number(starting_bid as f64)), "inline": true},
                {"name": "📋 Remaining Listings", "value": format!("```fix\n{}\n```", remaining_listings), "inline": true},
            ],
            "thumbnail": {"url": format!("https://sky.coflnet.com/static/icon/{}?size=64", safe_item)},
            "footer": {
                "text": format!("BAF • {}{}", ingame_name,
                    purse.map(|p| format!(" • Purse: {} coins", format_purse(p))).unwrap_or_default()),
                "icon_url": format!("https://mc-heads.net/avatar/{}/32.png", ingame_name)
            }
        }]
    });
    post_embed(webhook_url, payload).await;
}

/// Notify that the session was killed from the web panel.
///
/// Sent from the kill handler itself and AWAITED before the process exits: a
/// spawned "goodbye" notification races `process::exit` and normally loses, so
/// this is the one webhook that must not be fire-and-forget.
pub async fn send_webhook_session_killed(
    ingame_name: &str,
    purse: Option<u64>,
    uptime_secs: u64,
    webhook_url: &str,
) {
    let uptime = {
        let h = uptime_secs / 3600;
        let m = (uptime_secs % 3600) / 60;
        if h > 0 {
            format!("{}h {}m", h, m)
        } else {
            format!("{}m", m)
        }
    };
    let payload = serde_json::json!({
        "embeds": [{
            "title": "🛑 Session Killed",
            "description": format!("The bot was stopped from the web panel • <t:{}:R>", now_unix()),
            "color": 0xe74c3cu32,
            "fields": [
                {"name": "⏱️ Session Uptime", "value": format!("```fix\n{}\n```", uptime), "inline": true},
                {"name": "💰 Purse", "value": format!("```fix\n{}\n```",
                    purse.map(|p| format!("{} coins", format_purse(p))).unwrap_or_else(|| "?".to_string())), "inline": true},
            ],
            "footer": {
                "text": format!("BAF • {}", ingame_name),
                "icon_url": format!("https://mc-heads.net/avatar/{}/32.png", ingame_name)
            }
        }]
    });
    post_embed(webhook_url, payload).await;
}

/// Profit threshold for a "Legendary" flip (100M coins).
pub const LEGENDARY_PROFIT_THRESHOLD: u64 = 100_000_000;

/// Profit threshold for a "Divine" flip (1B coins).
pub const DIVINE_PROFIT_THRESHOLD: u64 = 1_000_000_000;

/// Send a legendary flip (100M+ profit) notification to the user's webhook.
/// Like a normal purchase webhook but with yellow color, legendary title, and optional Discord ping.
/// Also always sends an anonymized notification to the shared public channel.
#[allow(clippy::too_many_arguments)]
pub async fn send_webhook_legendary_flip(
    ingame_name: &str,
    item_name: &str,
    price: u64,
    target: Option<u64>,
    profit: i64,
    purse: Option<u64>,
    buy_speed_ms: Option<u64>,
    via_bed: Option<bool>,
    auction_uuid: Option<&str>,
    finder: Option<&str>,
    discord_id: Option<&str>,
    received_at_ms: Option<i64>,
    purchased_at_ms: Option<i64>,
    webhook_url: &str,
) {
    let fields = build_purchase_fields(
        price,
        target,
        Some(profit),
        buy_speed_ms,
        via_bed,
        finder,
        auction_uuid,
        received_at_ms,
        purchased_at_ms,
    );
    let safe_item = resolve_icon_tag(item_name, auction_uuid).await;
    let payload = serde_json::json!({
        "embeds": [{
            "title": "🌟 Legendary Flip!",
            "description": format!("**{}** • <t:{}:R>", item_name, now_unix()),
            "color": 0xFFD700u32,
            "fields": fields,
            "thumbnail": {"url": format!("https://sky.coflnet.com/static/icon/{}?size=64", safe_item)},
            "footer": {
                "text": format!("BAF • {}{}", ingame_name,
                    purse.map(|p| format!(" • Purse: {} coins", format_purse(p))).unwrap_or_default()),
                "icon_url": format!("https://mc-heads.net/avatar/{}/32.png", ingame_name)
            }
        }]
    });
    let ping = discord_id.map(|id| format!("<@{}>", id));
    post_embed_with_content(webhook_url, ping.as_deref(), payload).await;
    // NOTE: the public-channel relay is sent by the caller (gated on the
    // `share_legendary_flips` config) — see main.rs.
}

/// Send a divine flip (1B+ profit) notification to the user's webhook.
/// Like a normal purchase webhook but with cyan color, divine title, and optional Discord ping.
/// Also always sends an anonymized notification to the shared public channel.
#[allow(clippy::too_many_arguments)]
pub async fn send_webhook_divine_flip(
    ingame_name: &str,
    item_name: &str,
    price: u64,
    target: Option<u64>,
    profit: i64,
    purse: Option<u64>,
    buy_speed_ms: Option<u64>,
    via_bed: Option<bool>,
    auction_uuid: Option<&str>,
    finder: Option<&str>,
    discord_id: Option<&str>,
    received_at_ms: Option<i64>,
    purchased_at_ms: Option<i64>,
    webhook_url: &str,
) {
    let fields = build_purchase_fields(
        price,
        target,
        Some(profit),
        buy_speed_ms,
        via_bed,
        finder,
        auction_uuid,
        received_at_ms,
        purchased_at_ms,
    );
    let safe_item = resolve_icon_tag(item_name, auction_uuid).await;
    let payload = serde_json::json!({
        "embeds": [{
            "title": "💎 Divine Flip!",
            "description": format!("**{}** • <t:{}:R>", item_name, now_unix()),
            "color": 0x00FFFFu32,
            "fields": fields,
            "thumbnail": {"url": format!("https://sky.coflnet.com/static/icon/{}?size=64", safe_item)},
            "footer": {
                "text": format!("BAF • {}{}", ingame_name,
                    purse.map(|p| format!(" • Purse: {} coins", format_purse(p))).unwrap_or_default()),
                "icon_url": format!("https://mc-heads.net/avatar/{}/32.png", ingame_name)
            }
        }]
    });
    let ping = discord_id.map(|id| format!("<@{}>", id));
    post_embed_with_content(webhook_url, ping.as_deref(), payload).await;
    // NOTE: the public-channel relay is sent by the caller (gated on the
    // `share_legendary_flips` config) — see main.rs.
}

/// Send an anonymized legendary/divine flip notification to the shared channel
/// via the configured relay endpoint.
///
/// No IGN, purse, auction link, or other identifying info is included.
/// The relay endpoint and signing secret are read from the `BAF_NOTIFY_RELAY_URL`
/// and `BAF_NOTIFY_SECRET` environment variables — no webhook URL is stored in
/// the source code.  If the relay is not configured, this is a no-op.
pub async fn send_webhook_flip_channel(
    item_name: &str,
    price: u64,
    target: Option<u64>,
    profit: i64,
    buy_speed_ms: Option<u64>,
    finder: Option<&str>,
) {
    let event_type = if profit >= DIVINE_PROFIT_THRESHOLD as i64 {
        "divine_flip"
    } else {
        "legendary_flip"
    };
    let payload = serde_json::json!({
        "item_name": item_name,
        "price": price,
        "target": target,
        "profit": profit,
        "buy_speed_ms": buy_speed_ms,
        "finder": finder,
    });
    post_relay(event_type, payload).await;
}

/// Send a bazaar legendary/divine flip notification to the shared channel via
/// the configured relay endpoint.  Anonymized: no IGN, purse, or identifying info.
pub async fn send_webhook_bazaar_flip_channel(
    item_name: &str,
    amount: u64,
    price_per_unit: f64,
    profit: i64,
) {
    let event_type = if profit >= DIVINE_PROFIT_THRESHOLD as i64 {
        "divine_bazaar_flip"
    } else {
        "legendary_bazaar_flip"
    };
    let total = price_per_unit * amount as f64;
    let payload = serde_json::json!({
        "item_name": item_name,
        "amount": amount,
        "price_per_unit": price_per_unit,
        "total": total,
        "profit": profit,
    });
    post_relay(event_type, payload).await;
}

/// Build embed fields for purchase-style webhooks (purchase price, target, profit/ROI, buy speed, finder, auction link).
/// Format an epoch-ms timestamp as `HH:MM:SS.mmm UTC` for embed fields.
fn format_ts_ms(epoch_ms: i64) -> String {
    match chrono::DateTime::from_timestamp_millis(epoch_ms) {
        Some(dt) => dt.format("%H:%M:%S%.3f UTC").to_string(),
        None => format!("{}ms", epoch_ms),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_purchase_fields(
    price: u64,
    target: Option<u64>,
    profit: Option<i64>,
    buy_speed_ms: Option<u64>,
    via_bed: Option<bool>,
    finder: Option<&str>,
    auction_uuid: Option<&str>,
    received_at_ms: Option<i64>,
    purchased_at_ms: Option<i64>,
) -> Vec<serde_json::Value> {
    let mut fields = vec![serde_json::json!({
        "name": "💰 Purchase Price",
        "value": format!("```fix\n{} coins\n```", format_number(price as f64)),
        "inline": true
    })];
    if let Some(t) = target {
        fields.push(serde_json::json!({
            "name": "🎯 Target Price",
            "value": format!("```fix\n{} coins\n```", format_number(t as f64)),
            "inline": true
        }));
    }
    if let Some(p) = profit {
        let sign = if p >= 0 { "+" } else { "" };
        let roi_str = if let Some(t) = target {
            if t > 0 && price > 0 {
                format!(" ({:.1}%)", (p as f64 / price as f64) * 100.0)
            } else {
                String::new()
            }
        } else {
            String::new()
        };
        fields.push(serde_json::json!({
            "name": "📈 Expected Profit",
            "value": format!("```diff\n{}{} coins{}\n```", sign, format_number(p as f64), roi_str),
            "inline": true
        }));
    }
    if let Some(ms) = buy_speed_ms {
        // Label how the buy resolved: a "Bed" flip waited out a grace period,
        // a "Nugget" flip was instantly buyable.
        let kind = match via_bed {
            Some(true) => " (Bed)",
            Some(false) => " (Nugget)",
            None => "",
        };
        fields.push(serde_json::json!({
            "name": "⚡ Buy Speed",
            "value": format!("```\n{}ms{}\n```", ms, kind),
            "inline": true
        }));
    }
    if let Some(f) = finder {
        if !f.is_empty() {
            // Convert COFL snake_case finder names to readable form
            // e.g. "SNIPER_MEDIAN" → "Sniper Median"
            let readable = f
                .split('_')
                .map(|w| {
                    let mut c = w.chars();
                    match c.next() {
                        None => String::new(),
                        Some(first) => {
                            first.to_uppercase().collect::<String>() + &c.as_str().to_lowercase()
                        }
                    }
                })
                .collect::<Vec<_>>()
                .join(" ");
            fields.push(serde_json::json!({
                "name": "🔍 Finder",
                "value": format!("```\n{}\n```", readable),
                "inline": true
            }));
        }
    }
    // Exact flip-pipeline timing: when the flip arrived over the COFL socket
    // and when the purchase completed (escrow), both to the millisecond.
    if let Some(r) = received_at_ms {
        fields.push(serde_json::json!({
            "name": "📥 Flip Received",
            "value": format!("```\n{}\n```", format_ts_ms(r)),
            "inline": true
        }));
    }
    if let Some(p) = purchased_at_ms {
        let delta = received_at_ms
            .filter(|r| p >= *r)
            .map(|r| format!(" (+{}ms)", p - r))
            .unwrap_or_default();
        fields.push(serde_json::json!({
            "name": "🛒 Purchased At",
            "value": format!("```\n{}{}\n```", format_ts_ms(p), delta),
            "inline": true
        }));
    }
    if let Some(uuid) = auction_uuid {
        if !uuid.is_empty() {
            fields.push(serde_json::json!({
                "name": "🔗 Auction Link",
                "value": format!("[View on Coflnet](https://sky.coflnet.com/auction/{}?refId=9KKPN9)", uuid),
                "inline": false
            }));
        }
    }
    fields
}

/// Parsed ban information extracted from the debug-formatted disconnect reason.
pub struct ParsedBan {
    pub is_permanent: bool,
    pub is_security_ban: bool,
    pub duration: Option<String>,
    pub reason: Option<String>,
    pub ban_id: Option<String>,
    pub appeal_url: Option<String>,
    pub clean_text: String,
}

/// Parse a ban disconnect reason string (Debug-formatted TextComponent) into structured fields.
pub fn parse_ban_reason(reason: &str) -> ParsedBan {
    // Extract all `text: "..."` values from the Debug-formatted TextComponent.
    // The Debug format uses ASCII-safe escaping (\n, \\, \", \u{xxxx}) for
    // non-printable / non-ASCII chars, so byte-level matching on the prefix
    // is safe. Content bytes within the quoted value are valid UTF-8 because
    // any non-ASCII is escaped by Rust's Debug trait.
    let mut texts: Vec<String> = Vec::new();
    let prefix = "text: \"";
    let mut search_start = 0;
    while let Some(pos) = reason[search_start..].find(prefix) {
        let content_start = search_start + pos + prefix.len();
        let mut s = String::new();
        let mut i = content_start;
        let bytes = reason.as_bytes();
        while i < bytes.len() && bytes[i] != b'"' {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                match bytes[i + 1] {
                    b'n' => {
                        s.push('\n');
                        i += 2;
                        continue;
                    }
                    b'"' => {
                        s.push('"');
                        i += 2;
                        continue;
                    }
                    b'\\' => {
                        s.push('\\');
                        i += 2;
                        continue;
                    }
                    _ => {}
                }
            }
            // Safe: Rust Debug format escapes non-ASCII to \u{xxxx}, so
            // unescaped bytes here are always valid single-byte ASCII chars.
            s.push(bytes[i] as char);
            i += 1;
        }
        if !s.is_empty() {
            texts.push(s);
        }
        search_start = if i < bytes.len() { i + 1 } else { bytes.len() };
    }

    let full_text = texts.join("");
    let lower = full_text.to_ascii_lowercase();
    let is_permanent = lower.contains("permanently banned");
    let is_security_ban = lower.contains("account has been blocked")
        || lower.contains("security-block")
        || lower.contains("block id:");

    // Extract duration (e.g. "29d 23h 59m 58s")
    let duration = texts
        .iter()
        .find(|t| {
            let t = t.trim();
            !t.is_empty()
                && t.chars()
                    .next()
                    .map(|c| c.is_ascii_digit())
                    .unwrap_or(false)
                && (t.contains('d') || t.contains('h') || t.contains('m') || t.contains('s'))
        })
        .map(|s| s.trim().to_string());

    // Extract ban reason
    let reason_text = {
        let mut found = false;
        let mut result = None;
        for t in &texts {
            if found {
                let trimmed = t.trim().trim_end_matches('\n');
                if !trimmed.is_empty()
                    && !trimmed.starts_with("Find out more")
                    && !trimmed.starts_with("Ban ID")
                {
                    result = Some(trimmed.to_string());
                }
                break;
            }
            if t.trim().starts_with("Reason:") || t.trim() == "Reason: " {
                found = true;
            }
        }
        result
    };

    // Extract ban ID (e.g. "#AF4CD6A8") or Block ID (security bans use "Block ID:")
    let ban_id = {
        let mut found = false;
        let mut result = None;
        for t in &texts {
            if found {
                let trimmed = t.trim().trim_end_matches('\n');
                if !trimmed.is_empty() {
                    result = Some(trimmed.to_string());
                }
                break;
            }
            let tt = t.trim();
            if tt.starts_with("Ban ID:")
                || tt == "Ban ID: "
                || tt.starts_with("Block ID:")
                || tt == "Block ID: "
            {
                found = true;
            }
        }
        result
    };

    // Extract appeal URL (regular bans use /appeal, security bans use /security-block)
    let appeal_url = texts
        .iter()
        .find(|t| t.contains("hypixel.net/appeal") || t.contains("hypixel.net/security-block"))
        .map(|s| s.trim().trim_end_matches('\n').to_string());

    // Build clean text summary (no raw debug output)
    let clean_text = if !texts.is_empty() {
        full_text.trim().replace("\n\n\n", "\n\n").to_string()
    } else {
        // Fallback: if no text: fields were found, the reason might be plain text
        reason.to_string()
    };

    ParsedBan {
        is_permanent,
        is_security_ban,
        duration,
        reason: reason_text,
        ban_id,
        appeal_url,
        clean_text,
    }
}

/// The temporary-ban lengths Hypixel actually hands out, ascending.
///
/// Security blocks are NOT on this ladder, but they also carry no duration, so
/// they never reach the age check at all.
///
/// Anything below the first rung is measured against that rung, so a shorter
/// ban than Hypixel currently issues would read as stale and be suppressed. That
/// is the deliberate trade for not having a whole-day boundary every 24h; add
/// the rung here if a shorter length ever shows up.
const HYPIXEL_BAN_LADDER_SECS: [u64; 4] = [30 * 86_400, 90 * 86_400, 180 * 86_400, 360 * 86_400];

/// How long after a ban was issued the notification is still worth sending.
/// A ban is announced on EVERY join attempt for as long as it lasts, so without
/// this the channel fills up with re-announcements of bans that are days old.
const BAN_NOTIFY_MAX_AGE_SECS: u64 = 120;

/// Runtime override for [`BAN_NOTIFY_MAX_AGE_SECS`], for testing without a rebuild.
fn ban_notify_max_age_secs() -> u64 {
    std::env::var("BAF_BAN_NOTIFY_MAX_AGE_SECS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(BAN_NOTIFY_MAX_AGE_SECS)
}

/// Parse a Hypixel ban duration such as `"29d 23h 59m 58s"` into seconds.
/// Returns `None` when no `<number><unit>` token is present at all.
pub fn parse_ban_duration_secs(duration: &str) -> Option<u64> {
    let mut total: u64 = 0;
    let mut matched = false;
    let mut digits = String::new();
    for c in duration.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        if digits.is_empty() {
            continue;
        }
        let unit = match c.to_ascii_lowercase() {
            'w' => 7 * 86_400,
            'd' => 86_400,
            'h' => 3_600,
            'm' => 60,
            's' => 1,
            // Not a unit we know — drop the number rather than misattribute it.
            _ => {
                digits.clear();
                continue;
            }
        };
        total = total.saturating_add(digits.parse::<u64>().ok()?.saturating_mul(unit));
        matched = true;
        digits.clear();
    }
    matched.then_some(total)
}

/// How long ago a ban was issued, inferred from the time it has left.
///
/// A ban's disconnect message counts DOWN from the length that was issued, so
/// the smallest ladder rung at or above the time left IS that length, and the
/// difference is how long ago the ban landed. `29d 23h 59m 58s` is a 30d ban
/// issued 2 seconds ago; `358d 13h 33m 34s` is a 360d ban issued a day and a
/// half ago.
///
/// Matching against the real ladder rather than a generic whole-day boundary
/// matters: `330d` left is a 360d ban that is 30 days old, but every generic
/// rounding rule reads it as a ban issued this instant.
///
/// Only temporary bans reach here. Permanent and security bans carry no
/// duration at all and are handled by [`ban_is_recent`] before this is called.
pub fn ban_age_secs(remaining_secs: u64) -> u64 {
    if let Some(issued) = HYPIXEL_BAN_LADDER_SECS
        .iter()
        .copied()
        .find(|rung| *rung >= remaining_secs)
    {
        return issued - remaining_secs;
    }
    // Longer than any rung we know, so Hypixel changed the ladder. Measure
    // against the whole day above instead of treating it as brand new, and
    // extend HYPIXEL_BAN_LADDER_SECS once the new length is confirmed.
    const DAY: u64 = 86_400;
    remaining_secs.div_ceil(DAY) * DAY - remaining_secs
}

/// Whether a parsed ban was issued recently enough to be worth announcing.
///
/// Fails OPEN: a ban with no duration (permanent, security block) or an
/// unparseable one carries no age signal, and those are always worth sending.
fn ban_is_recent(parsed: &ParsedBan) -> bool {
    let Some(remaining) = parsed.duration.as_deref().and_then(parse_ban_duration_secs) else {
        return true;
    };
    ban_age_secs(remaining) <= ban_notify_max_age_secs()
}

/// Identity of a ban, used to tell a repeat announcement of the SAME ban from a
/// genuinely new one. The ban id is Hypixel's own identifier and stays constant
/// across re-joins; the fallbacks cover messages that carry no id.
fn ban_identity(parsed: &ParsedBan) -> String {
    if let Some(id) = &parsed.ban_id {
        return id.clone();
    }
    if parsed.is_security_ban {
        "security".to_string()
    } else if parsed.is_permanent {
        "permanent".to_string()
    } else {
        // Last resort: the duration still separates two different temp bans.
        parsed
            .duration
            .as_deref()
            .map(|d| format!("temporary:{}", d))
            .unwrap_or_else(|| "unknown".to_string())
    }
}

/// Path to the ban-notification ledger, kept next to the executable alongside
/// `session_times.json` / `profit_stats.json`.
fn ban_notify_ledger_path() -> std::path::PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("ban_notified.json")))
        .unwrap_or_else(|| std::path::PathBuf::from("ban_notified.json"))
}

/// Record that `ingame_name` was notified about this ban, returning `false` when
/// it already had been.
///
/// The ledger has to survive a restart: the ban path terminates the process, so
/// an account that keeps being relaunched would otherwise re-announce the same
/// ban on every single join attempt.
fn claim_ban_notification(ingame_name: &str, identity: &str) -> bool {
    let path = ban_notify_ledger_path();
    let mut ledger = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();

    let key = ingame_name.to_ascii_lowercase();
    let already_sent = ledger
        .get(&key)
        .and_then(|v| v.get("identity"))
        .and_then(|v| v.as_str())
        .is_some_and(|seen| seen == identity);
    if already_sent {
        return false;
    }

    ledger.insert(
        key,
        serde_json::json!({ "identity": identity, "at": now_unix() }),
    );
    let json = serde_json::Value::Object(ledger).to_string();
    if let Err(e) = crate::utils::write_atomic(&path, json.as_bytes(), false) {
        // Losing the ledger means a duplicate notification later, which is far
        // better than swallowing the one notification that matters.
        warn!("[BanNotify] Failed to write ban-notify ledger: {}", e);
    }
    true
}

/// Whether a detected ban should produce a notification.
///
/// Call this ONCE per detected ban, before any of the `send_webhook_banned*`
/// calls — it consumes the per-account dedupe slot. It gates the notification
/// only: a banned account must still stop, whether or not anyone is told.
pub fn should_notify_ban(ingame_name: &str, reason: &str) -> bool {
    let parsed = parse_ban_reason(reason);
    if !ban_is_recent(&parsed) {
        warn!(
            "[BanNotify] Suppressing notification for {}: ban is stale ({} left)",
            ingame_name,
            parsed.duration.as_deref().unwrap_or("unknown duration")
        );
        return false;
    }
    let identity = ban_identity(&parsed);
    if !claim_ban_notification(ingame_name, &identity) {
        warn!(
            "[BanNotify] Suppressing notification for {}: ban {} already reported",
            ingame_name, identity
        );
        return false;
    }
    true
}

/// Send a periodic profit summary embed.
/// Always uses the real IGN — this goes to the user's personal webhook.
///
/// `ah_profit`/`bz_profit` are realised: collected coins minus buy price and
/// fees (`ah_ledger`, `bazaar_ledger`). What the unsold AH items should bring is
/// its own field, outside the total. `realized_ah` is Coflnet's `/cofl profit`
/// figure as `(coins, unix_secs_when_refreshed)`, a cross-check over Coflnet's
/// own time window. `None` means Coflnet has not answered yet this session (or
/// the bot is finder-primary and there is no Coflnet to ask), and the field is
/// omitted.
#[allow(clippy::too_many_arguments)]
pub async fn send_webhook_profit_summary(
    ingame_name: &str,
    ah_profit: i64,
    bz_profit: i64,
    realized_ah: Option<(i64, u64)>,
    uptime_secs: u64,
    // Online seconds the two totals cover (`ProfitTracker::profit_seconds`).
    profit_secs: u64,
    webhook_url: &str,
) {
    let total = ah_profit + bz_profit;
    let per_hour = crate::profit::per_hour(total, profit_secs);
    let sales = crate::ah_ledger::session_stats();
    let held = crate::ah_ledger::held_summary();

    let mut fields = vec![
        serde_json::json!({"name": "🏛️ AH Profit (sold items, after fees)", "value": format!("```{}```", format_number(ah_profit as f64)), "inline": true}),
        serde_json::json!({"name": "📦 Bazaar Profit", "value": format!("```{}```", format_number(bz_profit as f64)), "inline": true}),
        serde_json::json!({"name": "💰 Total Profit", "value": format!("```{}```", format_number(total as f64)), "inline": false}),
        serde_json::json!({"name": "⏱️ Profit per Hour", "value": format!("```{}```", format_number(per_hour)), "inline": true}),
    ];
    if held.items > 0 {
        fields.push(serde_json::json!({
            "name": format!("📦 Expected from {} unsold AH items (not in total)", held.items),
            "value": format!(
                "```{} on {} cost```",
                format_number(held.expected_profit as f64),
                format_number(held.cost as f64)
            ),
            "inline": false
        }));
    }
    if sales.unknown_cost_sales > 0 {
        fields.push(serde_json::json!({
            "name": format!("❔ {} AH sales with unknown buy price (not in total)", sales.unknown_cost_sales),
            "value": format!("```{} received```", format_number(sales.unknown_cost_proceeds as f64)),
            "inline": false
        }));
    }
    if let Some((realized, at)) = realized_ah {
        fields.push(serde_json::json!({
            "name": "🔎 Coflnet's AH figure",
            "value": format!("{} (<t:{}:R>)", format_number(realized as f64), at),
            "inline": true
        }));
    }

    let payload = serde_json::json!({
        "embeds": [{
            "title": "📊 Profit Summary",
            "description": format!("<t:{}:R>", now_unix()),
            "color": 0x2ecc71u32,
            "fields": fields,
            "footer": {
                "text": format!("BAF • {} • Uptime: {}", ingame_name, format_duration(uptime_secs))
            }
        }]
    });
    post_embed(webhook_url, payload).await;
}

/// Send a webhook when the bot takes a human-like rest break.
pub async fn send_webhook_rest_break_start(
    ingame_name: &str,
    break_duration_secs: u64,
    webhook_url: &str,
) {
    let payload = serde_json::json!({
        "embeds": [{
            "title": "😴 Rest Break",
            "description": format!(
                "Taking a human-like break for **{}**.\nWill reconnect <t:{}:R>.",
                format_duration(break_duration_secs),
                now_unix() + break_duration_secs,
            ),
            "color": 0xf39c12u32,
            "footer": {
                "text": format!("BAF • {}", ingame_name)
            }
        }]
    });
    post_embed(webhook_url, payload).await;
}

/// Send a webhook when the bot reconnects after a rest break.
pub async fn send_webhook_rest_break_end(ingame_name: &str, webhook_url: &str) {
    let payload = serde_json::json!({
        "embeds": [{
            "title": "☀️ Break Over",
            "description": "Reconnecting and resuming operations.",
            "color": 0x2ecc71u32,
            "footer": {
                "text": format!("BAF • {}", ingame_name)
            }
        }]
    });
    post_embed(webhook_url, payload).await;
}

/// Send a webhook when the bot goes offline because SkyBlock is in maintenance.
pub async fn send_webhook_maintenance_offline(ingame_name: &str, webhook_url: &str) {
    let payload = serde_json::json!({
        "embeds": [{
            "title": "🛠️ SkyBlock Maintenance",
            "description": "Hypixel says SkyBlock is under maintenance. Going offline and \
                            watching status.hypixel.net, will reconnect when it is back.",
            "color": 0xf39c12u32,
            "footer": {
                "text": format!("BAF • {}", ingame_name)
            }
        }]
    });
    post_embed(webhook_url, payload).await;
}

/// Send a webhook when a maintenance wait ends and the bot reconnects.
pub async fn send_webhook_maintenance_over(ingame_name: &str, reason: &str, webhook_url: &str) {
    let payload = serde_json::json!({
        "embeds": [{
            "title": "✅ Maintenance Over",
            "description": format!("Reconnecting: {}.", reason),
            "color": 0x2ecc71u32,
            "footer": {
                "text": format!("BAF • {}", ingame_name)
            }
        }]
    });
    post_embed(webhook_url, payload).await;
}

/// Send a webhook when a friend's island refuses the bot's visit (guest visits
/// disabled). The `visitfriend` option is ignored for the rest of the session
/// and the bot flips on its own island instead.
pub async fn send_webhook_visit_refused(ingame_name: &str, friend: &str, webhook_url: &str) {
    let payload = serde_json::json!({
        "embeds": [{
            "title": "🚪 Friend Island Unavailable",
            "description": format!(
                "**{}**'s island isn't open to visitors (guest visits disabled).\n\
                 Flipping on the bot's own island for the rest of this session.",
                friend,
            ),
            "color": 0xf39c12u32,
            "footer": {
                "text": format!("BAF • {}", ingame_name)
            }
        }]
    });
    post_embed(webhook_url, payload).await;
}

#[cfg(test)]
mod tests {
    use super::{
        ban_age_secs, ban_identity, ban_is_recent, parse_ban_duration_secs, parse_ban_reason,
    };

    #[test]
    fn parse_duration_handles_full_and_partial_tokens() {
        assert_eq!(parse_ban_duration_secs("29d 23h 59m 58s"), Some(2_591_998));
        assert_eq!(parse_ban_duration_secs("5d"), Some(432_000));
        assert_eq!(parse_ban_duration_secs("59m 30s"), Some(3_570));
        assert_eq!(parse_ban_duration_secs("forever"), None);
        assert_eq!(parse_ban_duration_secs(""), None);
    }

    #[test]
    fn ban_age_is_distance_up_to_the_ladder_rung() {
        // 30d ban, 2 seconds old
        assert_eq!(
            ban_age_secs(parse_ban_duration_secs("29d 23h 59m 58s").unwrap()),
            2
        );
        // 90d ban, 8 seconds old
        assert_eq!(
            ban_age_secs(parse_ban_duration_secs("89d 23h 59m 52s").unwrap()),
            8
        );
        // 180d and 360d rungs, both seconds old
        assert_eq!(
            ban_age_secs(parse_ban_duration_secs("179d 23h 59m 59s").unwrap()),
            1
        );
        assert_eq!(
            ban_age_secs(parse_ban_duration_secs("359d 23h 59m 55s").unwrap()),
            5
        );
        // 360d ban, a day and a half old
        assert_eq!(
            ban_age_secs(parse_ban_duration_secs("358d 13h 33m 34s").unwrap()),
            86_400 + 10 * 3_600 + 26 * 60 + 26
        );
        // A ban seen the instant it lands has no elapsed time at all
        assert_eq!(ban_age_secs(parse_ban_duration_secs("30d").unwrap()), 0);
    }

    #[test]
    fn a_whole_number_of_days_into_a_ban_is_still_stale() {
        // Regression: a 360d ban exactly 30 days old. Any generic whole-day
        // rounding reads this as issued right now; the ladder does not.
        assert_eq!(
            ban_age_secs(parse_ban_duration_secs("330d").unwrap()),
            30 * 86_400
        );
    }

    #[test]
    fn a_duration_below_the_first_rung_is_measured_against_it() {
        // Nothing shorter than 30d is on the ladder, so a sub-30d remainder is
        // a stale 30d ban, not a fresh short one.
        assert_eq!(
            ban_age_secs(parse_ban_duration_secs("5h 59m 30s").unwrap()),
            30 * 86_400 - (5 * 3_600 + 59 * 60 + 30)
        );
    }

    #[test]
    fn a_length_above_the_ladder_still_gets_measured() {
        // Hypixel adding a longer ban must not make it read as brand new.
        assert_eq!(
            ban_age_secs(parse_ban_duration_secs("400d 23h 59m 50s").unwrap()),
            10
        );
    }

    #[test]
    fn only_freshly_issued_bans_are_notified() {
        let fresh = super::ParsedBan {
            is_permanent: false,
            is_security_ban: false,
            duration: Some("29d 23h 59m 58s".to_string()),
            reason: None,
            ban_id: None,
            appeal_url: None,
            clean_text: String::new(),
        };
        assert!(ban_is_recent(&fresh));

        let stale = super::ParsedBan {
            duration: Some("358d 13h 33m 34s".to_string()),
            ..fresh
        };
        assert!(!ban_is_recent(&stale));
    }

    #[test]
    fn bans_without_a_duration_are_always_notified() {
        let permanent = super::ParsedBan {
            is_permanent: true,
            is_security_ban: false,
            duration: None,
            reason: None,
            ban_id: None,
            appeal_url: None,
            clean_text: String::new(),
        };
        assert!(ban_is_recent(&permanent));

        // Unparseable durations fail open too
        let odd = super::ParsedBan {
            duration: Some("a while".to_string()),
            ..permanent
        };
        assert!(ban_is_recent(&odd));
    }

    #[test]
    fn ban_identity_prefers_the_ban_id() {
        let with_id = super::ParsedBan {
            is_permanent: false,
            is_security_ban: false,
            duration: Some("29d 23h 59m 58s".to_string()),
            reason: None,
            ban_id: Some("#AF4CD6A8".to_string()),
            appeal_url: None,
            clean_text: String::new(),
        };
        assert_eq!(ban_identity(&with_id), "#AF4CD6A8");

        let without_id = super::ParsedBan {
            ban_id: None,
            ..with_id
        };
        assert_eq!(ban_identity(&without_id), "temporary:29d 23h 59m 58s");

        let permanent = super::ParsedBan {
            is_permanent: true,
            duration: None,
            ..without_id
        };
        assert_eq!(ban_identity(&permanent), "permanent");
    }

    #[test]
    fn parse_temporary_ban_message() {
        let reason = r##"Some(Text(TextComponent { base: BaseComponent { siblings: [Text(TextComponent { base: BaseComponent { siblings: [], style: Style { color: Some(TextColor { value: 16733525, name: Some("red") }) } }, text: "You are temporarily banned for " }), Text(TextComponent { base: BaseComponent { siblings: [], style: Style { color: Some(TextColor { value: 16777215, name: Some("white") }) } }, text: "29d 23h 59m 58s" }), Text(TextComponent { base: BaseComponent { siblings: [], style: Style { color: Some(TextColor { value: 16733525, name: Some("red") }) } }, text: " from this server!\n\n" }), Text(TextComponent { base: BaseComponent { siblings: [], style: Style { color: Some(TextColor { value: 11184810, name: Some("gray") }) } }, text: "Reason: " }), Text(TextComponent { base: BaseComponent { siblings: [], style: Style { color: Some(TextColor { value: 16777215, name: Some("white") }) } }, text: "Cheating through the use of unfair game advantages.\n" }), Text(TextComponent { base: BaseComponent { siblings: [], style: Style { color: Some(TextColor { value: 11184810, name: Some("gray") }) } }, text: "Find out more: " }), Text(TextComponent { base: BaseComponent { siblings: [], style: Style { color: Some(TextColor { value: 5636095, name: Some("aqua") }) } }, text: "https://www.hypixel.net/appeal\n\n" }), Text(TextComponent { base: BaseComponent { siblings: [], style: Style { color: Some(TextColor { value: 11184810, name: Some("gray") }) } }, text: "Ban ID: " }), Text(TextComponent { base: BaseComponent { siblings: [], style: Style { color: Some(TextColor { value: 16777215, name: Some("white") }) } }, text: "#AF4CD6A8\n" }), Text(TextComponent { base: BaseComponent { siblings: [], style: Style { color: Some(TextColor { value: 11184810, name: Some("gray") }) } }, text: "Sharing your Ban ID may affect the processing of your appeal!" })], style: Style { color: None } }, text: "" }))"##;

        let parsed = parse_ban_reason(reason);
        assert!(!parsed.is_permanent);
        assert_eq!(parsed.duration.as_deref(), Some("29d 23h 59m 58s"));
        assert_eq!(
            parsed.reason.as_deref(),
            Some("Cheating through the use of unfair game advantages.")
        );
        assert_eq!(parsed.ban_id.as_deref(), Some("#AF4CD6A8"));
        assert_eq!(
            parsed.appeal_url.as_deref(),
            Some("https://www.hypixel.net/appeal")
        );
    }

    #[test]
    fn parse_permanent_ban_message() {
        let reason = r#"Some(Text(TextComponent { base: BaseComponent { siblings: [Text(TextComponent { text: "You are permanently banned from this server!" })], style: Style {} }, text: "" }))"#;

        let parsed = parse_ban_reason(reason);
        assert!(parsed.is_permanent);
    }

    #[test]
    fn parse_plain_text_ban_fallback() {
        let reason = "You are temporarily banned for 5d from this server!";
        let parsed = parse_ban_reason(reason);
        // Falls back to raw text since there are no `text: "..."` fields
        assert_eq!(parsed.clean_text, reason);
    }

    #[test]
    fn parse_security_ban_message() {
        // Simulated security ban disconnect reason with "account has been blocked" and Block ID
        let reason = r##"Some(Text(TextComponent { base: BaseComponent { siblings: [Text(TextComponent { text: "Your account has been blocked." }), Text(TextComponent { text: "\n\nReason: " }), Text(TextComponent { text: "Suspicious activity has been detected on your account.\n" }), Text(TextComponent { text: "Find out more: " }), Text(TextComponent { text: "https://www.hypixel.net/security-block\n\n" }), Text(TextComponent { text: "Block ID: " }), Text(TextComponent { text: "#ABC12345\n" }), Text(TextComponent { text: "Sharing your Block ID may affect the processing of your appeal!" })], style: Style {} }, text: "" }))"##;

        let parsed = parse_ban_reason(reason);
        assert!(parsed.is_security_ban);
        assert!(!parsed.is_permanent);
        assert_eq!(
            parsed.reason.as_deref(),
            Some("Suspicious activity has been detected on your account.")
        );
        assert_eq!(parsed.ban_id.as_deref(), Some("#ABC12345"));
        assert_eq!(
            parsed.appeal_url.as_deref(),
            Some("https://www.hypixel.net/security-block")
        );
    }

    #[test]
    fn regular_ban_is_not_security_ban() {
        let reason = r##"Some(Text(TextComponent { base: BaseComponent { siblings: [Text(TextComponent { text: "You are temporarily banned for " }), Text(TextComponent { text: "29d 23h 59m 58s" }), Text(TextComponent { text: " from this server!\n\n" }), Text(TextComponent { text: "Reason: " }), Text(TextComponent { text: "Cheating through the use of unfair game advantages.\n" }), Text(TextComponent { text: "Ban ID: " }), Text(TextComponent { text: "#AF4CD6A8\n" })], style: Style {} }, text: "" }))"##;

        let parsed = parse_ban_reason(reason);
        assert!(!parsed.is_security_ban);
    }
}
