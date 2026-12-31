<div align="center">

# Frikadellen BAF

### Bazaar & Auction Flipper for Hypixel Skyblock

A high-performance, Rust-powered macro that automates auction house sniping, bazaar trading, and inventory management on Hypixel Skyblock.

[![Discord](https://img.shields.io/badge/Discord-Join%20Server-5865F2?logo=discord&logoColor=white)](https://discord.gg/42DvX6T9jh)
[![Website](https://img.shields.io/badge/Website-auctionflipper.bz-blue)](https://auctionflipper.bz)
[![Releases](https://img.shields.io/github/v/release/TreXito/frikadellen-baf-121?label=Latest%20Release)](../../releases/latest)
[![License](https://img.shields.io/badge/License-AGPLv3-green)](#license)

</div>

---

> **⚠️ Use at your own risk.** This is a macro — using it may result in a ban. If you do get banned, please share your logs in the [Discord server](https://discord.gg/42DvX6T9jh) so we can improve detection evasion.

> **Compatibility:** Minecraft Java Edition **26.3** (protocol **777**), using Azalea **0.16.0+mc26.3**. The exact corrected Azalea revision is pinned in `Cargo.toml` because this Minecraft version has not been published to crates.io.

---

## Table of Contents

- [Features](#features)
- [Installation](#installation)
- [Quick Start — Your First Run](#quick-start--your-first-run)
- [Web Control Panel](#web-control-panel)
- [Discord Webhooks](#discord-webhooks)
- [Discord Integration (central backend)](#discord-integration-central-backend)
- [Multi-Account Support](#multi-account-support)
- [Humanization / Rest Breaks](#humanization--rest-breaks)
- [Stealth Session Pacing](#stealth-session-pacing)
- [Proxy Support](#proxy-support)
- [Configuration Reference](#configuration-reference)
- [Troubleshooting](#troubleshooting)
- [Building from Source](#building-from-source)
- [License](#license)

---

## Features

### ⚡ Fast Auction House Buying
Snipes BIN (Buy It Now) auctions in sub-second time. The bot runs on a patched engine at 300 FPS for ~1.65 ms packet detection latency, making purchases before most other players can react. It reacts to confirmed window state (never clicking a slot or window that isn't there) so each action stays within a server tick. Optional **skip** mode (`skip = true`, alias `fastbuy`) pre-clicks the Confirm Purchase button in the same packet burst as the buy click for even faster execution.

### 💰 Automatic Selling & Relisting
When your inventory is full the bot enters selling mode — it lists items to the auction house, claims sold auctions, and relist items automatically. An idle failsafe triggers every 30 minutes if no auctions have been listed, forcing a sell cycle so nothing sits idle.

### 📊 Bazaar Trading
Automated bazaar flip macro: places buy/sell orders, monitors fill status, collects filled orders, and cancels stale orders based on their age and value. Partially-filled buy orders are auto-cancelled and items relisted. The bot tracks order history and profit persistently across restarts.

### 🔄 Multi-Account Rotation
Provide a comma-separated list of Minecraft usernames and set a rotation interval. The bot automatically switches between accounts on schedule, authenticating each one independently.

### 🌐 Web Control Panel
A full-featured browser dashboard for monitoring and controlling the bot from any device. Includes real-time stats, profit charts, game chat, inventory view, and a configuration editor — all accessible through a single port. *(See [Web Control Panel](#web-control-panel) below for details.)*

### 📢 Discord Webhooks
Get notified about flips, profits, and events directly in your Discord server. Separate webhook URLs for AH and Bazaar events, with optional user pings on legendary or divine flips.

### 🛡️ Humanization
Optional periodic rest breaks that simulate human behavior — the bot disconnects, waits a random duration, and reconnects. Fully configurable intervals and break lengths.

### 🥷 Stealth Session Pacing
Randomised online spans, offline gaps and a per-day online budget, so the join/leave history an admin can pull looks like a person's day instead of a 24/7 macro. Off by default. *(See [Stealth Session Pacing](#stealth-session-pacing) below.)*

### 🔒 Proxy Support
Route the bot through a SOCKS5/HTTP proxy for VPS or network-restricted environments.

### 📝 Logging
All activity is logged to `logs/latest.log`. Old logs are archived with timestamps and automatically deleted after 7 days.

### 🖥️ Cross-Platform
Pre-built binaries for **Linux x86_64**, **macOS Intel**, **macOS Apple Silicon**, and **Windows x86_64**. A self-updating **loader** binary is also available that auto-downloads the latest version on each launch.

---

## Installation

### Download Pre-Built Binaries

Go to the [Releases page](../../releases/latest) and download the binary for your platform.

| Platform | Binary | Loader (auto-updater) |
|---|---|---|
| Linux x86_64 | `frikadellen_baf-linux-x86_64` | `FrikadellenBAF-loader-linux-x86_64` |
| macOS Intel | `frikadellen_baf-macos-x86_64` | `FrikadellenBAF-loader-macos-x86_64` |
| macOS Apple Silicon | `frikadellen_baf-macos-aarch64` | `FrikadellenBAF-loader-macos-aarch64` |
| Windows | `frikadellen_baf-windows-x86_64.exe` | `FrikadellenBAF-loader-windows-x86_64.exe` |

> **Tip:** The **Loader** binary is recommended — it automatically checks for and downloads the latest version every time you run it.

### Renting a VPS (recommended for 24/7 running)

Running on a VPS keeps the bot online when your PC is off **and** — if you pick a
well-located host — gives you lower latency to Hypixel, which is the single
biggest factor in buy speed and bed-flip timing.

**1. Pick a provider and location.** Any cheap Ubuntu VPS works (1 vCPU / 1–2 GB
RAM is plenty). Hypixel's servers are in the **US**, so choose a US datacenter
(US-East/Central are usually best) for the lowest in-game ping. Popular options:
Hetzner (has US locations), DigitalOcean, Vultr, Linode/Akamai, OVH.

> After the bot is running you can check your real latency with the in-terminal
> command **`/hypixel ping`** — it reports the actual Minecraft-protocol round
> trip to `mc.hypixel.net` (an ICMP `ping` only reaches Cloudflare's edge and
> understates it). Aim for well under ~50 ms.

**2. Create an Ubuntu 22.04/24.04 server** in the provider's dashboard. You'll get
an **IP address**, a **username** (usually `root`), and a **password** (or you
add an SSH key).

**3. Connect to it over SSH** from your own machine:

```bash
ssh root@YOUR_SERVER_IP
```

(On Windows, use the built-in `ssh` in PowerShell/Terminal, or [PuTTY](https://www.putty.org/).)

**4. Download and run the bot** (the **loader** auto-updates itself each start):

```bash
wget https://github.com/TreXito/frikadellen-baf-121/releases/latest/download/FrikadellenBAF-loader-linux-x86_64
chmod +x FrikadellenBAF-loader-linux-x86_64
./FrikadellenBAF-loader-linux-x86_64
```

**5. Keep it running after you log out.** An SSH session ends when you close it,
which would stop the bot. Run it inside a **`screen`** (or `tmux`) session so it
keeps going:

```bash
sudo apt update && sudo apt install -y screen   # one-time
screen -S baf                                    # open a persistent session
./FrikadellenBAF-loader-linux-x86_64             # start the bot inside it
# Detach (leave it running):  press Ctrl+A then D
# Reattach later:             screen -r baf
```

That's it — the bot stays online 24/7. Reconnect any time with `ssh` +
`screen -r baf` to see the console.

### Linux (one-liner, local or already on a server)

Using the loader (recommended — auto-updates):

```bash
wget https://github.com/TreXito/frikadellen-baf-121/releases/latest/download/FrikadellenBAF-loader-linux-x86_64 && chmod +x FrikadellenBAF-loader-linux-x86_64
./FrikadellenBAF-loader-linux-x86_64
```

Or the standalone binary (no auto-update):

```bash
wget https://github.com/TreXito/frikadellen-baf-121/releases/latest/download/frikadellen_baf-linux-x86_64 && chmod +x frikadellen_baf-linux-x86_64
./frikadellen_baf-linux-x86_64
```

### Windows

1. Download the `.exe` from [Releases](../../releases/latest)
2. Double-click to run (you may need to allow it through Windows Defender)

### macOS

1. Download the binary for your chip (Intel or Apple Silicon) from [Releases](../../releases/latest)
2. Open Terminal, navigate to the download folder, and run:
   ```bash
   chmod +x frikadellen_baf-macos-*
   ./frikadellen_baf-macos-*
   ```
   If macOS blocks it, go to **System Settings → Privacy & Security** and click **Allow Anyway**.

---

## Quick Start — Your First Run

1. **Run the binary** (or loader) — a terminal window will open.
2. **Enter your Minecraft username** when prompted.
3. **Authenticate with Microsoft** — a browser window will open. Sign in with the Microsoft account linked to your Minecraft: Java Edition license.
4. **Wait for connection** — the bot will connect to Hypixel and automatically travel to Skyblock.
5. **Flipping starts automatically** — the bot connects to [Coflnet](https://sky.coflnet.com) via WebSocket and begins receiving and executing flip recommendations.
6. **Open the Web Panel** — go to `https://localhost:8080` in your browser (or `https://<your-vps-ip>:8080` if on a remote server) to monitor the bot, view profits, and change settings. The password is printed in the console on first run.

A `config.toml` file is created in the same directory as the binary after the first run. You can edit it manually or use the Config tab in the web panel.

---

## Web Control Panel

The bot runs a built-in web server (default port **8080**). Open it in your browser:

```
https://localhost:8080
```

If running on a VPS, replace `localhost` with your server's IP address. Change the port with the `web_gui_port` config option.

### Panel security

The panel can pause the bot, edit every setting and read your game chat, so it protects itself with no setup required:

- **A random password is generated on first run.** It is printed in the console in a box you cannot miss, **that one time only** (later starts never print it, so a streamed console does not leak the panel), and stored as `web_gui_password` in `config.toml`. Change it there or in the Config tab — but it cannot be left empty. Blanking it just generates a new one.
- **HTTPS is always on.** The bot issues and renews its own certificate (kept next to the logs), so your password is never sent over the network in the clear. It is self-signed, so your browser shows a one-time "not private" warning the first time — click through it once and it will not ask again.
- **If you terminate TLS yourself** (nginx, Caddy, a Cloudflare tunnel), set the environment variable `BAF_WEB_PLAIN_HTTP=1` to serve plain HTTP behind your proxy. Do not use this to expose the panel directly.

Even so, do not open the panel port to the whole internet if you can avoid it. Restricting it to your own IP with a firewall rule (or reaching it over an SSH tunnel) is the strongest option:

```bash
ufw allow from <your-ip> to any port 8080
```

### Panel Tabs

| Tab | What It Shows |
|---|---|
| **Controls** | Connection status, uptime, session profit, active account, inventory grid, active auction listings, and a game chat box where you can type commands |
| **AH Profit** | Auction house profit chart and flip history |
| **BZ Profit** | Bazaar profit chart and order history |
| **Total Profit** | Combined AH + Bazaar profit overview |
| **Game View** | Your character's full inventory and guild vault contents |
| **Config** | GUI editor for all `config.toml` settings, organized by category — change settings without restarting the bot |

### Panel Features

- **5 Themes**: Midnight (default), Obsidian, Emerald, Sakura, Ocean — switch from the dropdown in the header
- **Anonymize Mode**: One-click toggle to hide your in-game name in the panel (useful for streaming/screenshots). This is a session-only toggle that always defaults to OFF on page load.
- **Manual Auction Listing**: Click any item in the Inventory grid to open a dialog and list it on the Auction House at a price and duration you choose.
- **Real-Time Updates**: All data updates live via WebSocket — no need to refresh
- **Mobile Friendly**: Works on phones and tablets

---

## Discord Webhooks

Send flip notifications and profit summaries to a Discord channel.

1. In your Discord server, go to **Channel Settings → Integrations → Webhooks** and create a new webhook. Copy the URL.
2. Set `webhook_url` in `config.toml` (or in the web panel Config tab) to the copied URL.
3. *(Optional)* Set `bazaar_webhook_url` to a different webhook URL if you want Bazaar events in a separate channel.
4. *(Optional)* Set `discord_id` to your Discord user ID (right-click your name → Copy User ID) to get **@pinged** when legendary or divine flips occur.

---

## Discord Integration (central backend)

Beyond per-bot webhooks, the bot can connect to the shared **BAF Discord backend**
so you control and monitor it from Discord — no port-forwarding or public web
panel required (the bot dials out, which is NAT/firewall friendly).

**Linking your bot to your Discord account:**

1. On startup the terminal prints a one-time **link code** (e.g. `A1B2C3`).
2. In the Discord server, run **`/link <code>`**. Your bot is now tied to your
   Discord account and the code is consumed.
3. From then on the bot reconnects automatically and only **you** (and anyone you
   allow) can control it.

**What you can do from Discord once linked:**

| Command | What it does |
|---|---|
| `/bots` | List your linked bots and online status |
| `/status` | Connection, accounts, and theoretical profit today |
| `/pause` · `/resume` | Pause/resume flipping |
| `/list` | Pick an inventory item from a dropdown and list it on the AH at a price |
| `/auctions` | View your active auctions (price, BIN/auction, time left) and cancel them |
| `/profit` · `/leaderboard` | Theoretical profit (value if every flip sells at target) |
| `/anonymous` | Hide your IGN on the public leaderboard |

> Profit is measured as **theoretical** — what you'd have if every flip sold at
> its Coflnet target — so it's comparable across bots regardless of how fast
> items actually sell.

---

## Multi-Account Support

To rotate between multiple accounts:

1. Set `ingame_name` to a comma-separated list of usernames:
   ```toml
   ingame_name = "Account1,Account2,Account3"
   ```
2. Set `multi_switch_time` to the number of hours between rotations:
   ```toml
   multi_switch_time = 6.0
   ```
3. Each account will be authenticated via Microsoft login on first use. The bot stores session tokens so you only need to authenticate once per account.

Set `multi_switch_time = 0` or leave it unset to disable the timer.

To keep the other accounts' auctions available between their normal sessions,
set `multi_auction_visit_hours` to an interval shorter than the rotation:

```toml
multi_switch_time = 6.0
multi_auction_visit_hours = 2.0
```

Every two hours of the active session, the bot briefly logs into another
configured account, claims its auctions, and asks Coflnet to relist items from
its inventory. Once the listing queue drains, the bot returns to the original
account and resumes its session. An unsuccessful visit returns within five
minutes. Use accounts that have already signed in to Microsoft and Coflnet.
This option requires a Coflnet primary socket and is off by default (`0`).

---

## Humanization / Rest Breaks

Enable random periodic breaks to simulate a human player stepping away:

```toml
humanization_enabled = true
humanization_min_interval_minutes = 45
humanization_max_interval_minutes = 120
humanization_min_break_minutes = 2
humanization_max_break_minutes = 10
```

When a break triggers, the bot disconnects from the server, waits a random duration within the configured range, and then reconnects. Discord webhook notifications are sent when breaks start and end.

### SkyBlock maintenance

When Hypixel answers a join with "SkyBlock is currently undergoing maintenance", the bot goes offline the same way a rest break does. While offline it polls [status.hypixel.net](https://status.hypixel.net) every 2-3 minutes over plain HTTPS, with no Minecraft connection, and reconnects:

- as soon as the page, having listed SkyBlock as down, lists it as up again;
- 15 minutes after a listed maintenance's scheduled end, if the page is late;
- after 30 minutes if the page never lists the outage or cannot be read;
- every 2 hours during a listed outage with no scheduled end.

Restarting the bot by hand during the wait connects immediately. Webhooks are sent when it goes offline and when it reconnects.

---

## Stealth Session Pacing

A reviewer checking an account for macros can see one thing without any behavioural data at all: the join/leave history. An account that is online around the clock, or that naps for the same few minutes on the same schedule from morning to night, looks machine-made on that evidence alone. Stealth mode randomises exactly those numbers:

```toml
stealth_enabled = true
stealth_min_session_minutes = 60      # online span range
stealth_max_session_minutes = 300
stealth_min_break_minutes = 30        # offline gap range
stealth_max_break_minutes = 180
stealth_daily_online_minutes = 600    # per-day online allowance, 0 = no cap
```

- Every online span and every offline gap is drawn from its range with a triangular distribution, so draws cluster in the middle of the range instead of bouncing between two fixed endpoints.
- The daily allowance is redrawn ±25% every day, so no two days match. Once it is spent the bot does not take another short nap: it logs off for the night, sized at roughly 24 hours minus whatever it actually played (clamped to 4h..16h and jittered ±45 minutes).
- The day is persisted in `stealth_day.json` next to the executable, so a crash or a manual restart mid-day does not hand the account a fresh allowance, and only time spent online counts against it.
- It overrides the humanization ranges above for scheduled breaks while it is on (those still drive the panel's on-demand break button).

Off by default, and it changes WHEN the account is online, not what it does while online: movement, clicking and buy timing are untouched.

---

## Proxy Support

Route the bot's connection through a proxy:

```toml
proxy_enabled = true
proxy_address = "host:port"
proxy_credentials = "username:password"
```

---

## Configuration Reference

The `config.toml` file is created automatically on first run. You can edit it with a text editor or use the **Config** tab in the web panel. All settings are hot-reloadable through the web panel.

### General

| Field | Type | Default | Description |
|---|---|---|---|
| `ingame_name` | string | — | Minecraft username(s), comma-separated for multi-account |
| `multi_switch_time` | float | `0` | Hours between regular account rotations (0 = disabled) |
| `multi_auction_visit_hours` | float | `0` | Active session hours between temporary auction-only visits (0 = disabled, minimum one minute) |
| `web_gui_port` | integer | `8080` | Port for the web control panel |
| `web_gui_password` | string | random | Password for the web panel. Generated on first run; cannot be empty |
| `enable_console_input` | boolean | `true` | Allow typing commands in the terminal |
| `packet_dump` | boolean | `false` | Record the packets `tools/vanilla-oracle` checks (configuration phases, container traffic, clicks, keepalives, pings; never chat) to `logs/packets-<UTC time>.bin` on every start, restarts included. Observes only. Keeps the newest 2 GB of dumps (`BAF_PACKET_DUMP_KEEP_MB`). Read at start |
| `share_legendary_flips` | boolean | `true` | Share legendary/divine flips with the community |
| `websocket_url` | string | `wss://sky.coflnet.com/modsocket` | Coflnet WebSocket URL. Correct for every region — Coflnet redirects you to your nearest server automatically, so never set a regional host (`us-sky.coflnet.com`) here (advanced — don't change unless you know what you're doing) |

### Timing & Delays

| Field | Type | Default | Description |
|---|---|---|---|
| `command_delay_ms` | integer | `500` | Delay in ms between bot commands |
| `bed_spam_click_delay` | integer | `100` | Delay in ms between grace-period (bed) clicks when bedtiming is off |
| `bed_pre_click_ms` | integer | `30` | How many ms before the COFL `purchaseAt` deadline to start clicking (used with bedtiming) |
| `bedtiming` | boolean | `true` | Use COFL `purchaseAt` timing to pre-click grace-period (bed) auctions. Enabled by default. (Formerly `freemoney`.) |
| `skip` | boolean | `false` | Fast-buy: pre-click the Confirm Purchase button in the same packet burst as the buy click (alias: `fastbuy`) |
| `bed_skip` | boolean | `false` | Pre-confirm timed beds at `purchaseAt + 15 ms`. Requires `bedtiming` and local Chrony with estimated error at most 5 ms. The bot checks `chronyc -n -c tracking` at startup and every 30 seconds. A failed check, a reading aged 31 seconds or more, or a clock jump triggers ordinary bed timing. A suspected miss after sending disables the setting. Alias `bedskip`. |

### Auction House

| Field | Type | Default | Description |
|---|---|---|---|
| `auction_duration_hours` | integer | `24` | Duration for new auction listings (hours) |
| `auction_listing_delay_ms` | integer | `1500` | Delay in ms between listing items |
| `only_claim_own_auctions` | boolean | `false` | Co-op profiles: never press "Claim All" and only claim auctions this account listed itself, leaving co-op members' sales for them |
| `max_items_in_inventory` | integer | `12` | Maximum flip items to hold in inventory |

### Bazaar

| Field | Type | Default | Description |
|---|---|---|---|
| `bazaar_order_check_interval_seconds` | integer | `60` | How often to check bazaar order status (seconds) |
| `bazaar_order_cancel_minutes_per_million` | integer | `1` | Minutes to wait per million coins before cancelling stale orders |
| `bazaar_tax_rate` | float | `1.25` | Bazaar sell tax percentage (1.0 if you have the tax perk) |

### Webhooks

| Field | Type | Default | Description |
|---|---|---|---|
| `webhook_url` | string | — | Discord webhook URL for flip notifications |
| `bazaar_webhook_url` | string | — | Separate Discord webhook for bazaar events |
| `discord_id` | string | — | Your Discord user ID for legendary/divine pings |

### Humanization

| Field | Type | Default | Description |
|---|---|---|---|
| `humanization_enabled` | boolean | `false` | Enable random rest breaks |
| `humanization_min_interval_minutes` | integer | `45` | Minimum minutes between breaks |
| `humanization_max_interval_minutes` | integer | `120` | Maximum minutes between breaks |
| `humanization_min_break_minutes` | integer | `2` | Minimum break duration in minutes |
| `humanization_max_break_minutes` | integer | `10` | Maximum break duration in minutes |

### Stealth

| Field | Type | Default | Description |
|---|---|---|---|
| `stealth_enabled` | boolean | `false` | Randomise online spans, offline gaps and daily online time |
| `stealth_min_session_minutes` | integer | `60` | Minimum online span in minutes |
| `stealth_max_session_minutes` | integer | `300` | Maximum online span in minutes |
| `stealth_min_break_minutes` | integer | `30` | Minimum offline gap in minutes |
| `stealth_max_break_minutes` | integer | `180` | Maximum offline gap in minutes |
| `stealth_daily_online_minutes` | integer | `600` | Online allowance per day before logging off for the night (`0` = no cap) |

### Proxy

| Field | Type | Default | Description |
|---|---|---|---|
| `proxy_enabled` | boolean | `false` | Enable proxy connection |
| `proxy_address` | string | — | Proxy address (`host:port`) |
| `proxy_credentials` | string | — | Proxy credentials (`username:password`) |

### Advanced

| Field | Type | Default | Description |
|---|---|---|---|
| `use_cofl_chat` | boolean | `true` | Use Coflnet in-game chat |
| `auto_cookie` | integer | `0` | Auto-purchase booster cookie interval (0 = disabled) |
| `hypixel_api_key` | string | — | Hypixel API key for fetching active auctions |

---

## Troubleshooting

| Problem | Solution |
|---|---|
| **Authentication fails** | Re-run the bot and complete the Microsoft login flow again. Make sure you're using the Microsoft account linked to your Minecraft: Java Edition license. |
| **Bot won't connect to Hypixel** | Check your internet connection. If using a proxy, verify the address and credentials. Hypixel may be down — check [status.hypixel.net](https://status.hypixel.net). |
| **Web panel not loading** | Make sure the port (default 8080) is not blocked by a firewall. On a VPS, you may need to open the port: `sudo ufw allow 8080`. |
| **Bot keeps disconnecting** | The bot automatically reconnects a few seconds after an unexpected disconnect. If it keeps failing, check if your account is banned or the server is under maintenance. (Intentional disconnects, like humanization rest breaks, disable auto-reconnect for the duration of the break.) |
| **Inventory stuck / not selling** | The idle failsafe triggers every 30 minutes. If items are still stuck, restart the bot. |
| **Logs** | Check `logs/latest.log` in the same directory as the binary for detailed error information. |

---

## Building from Source

The repository pins the tested Rust toolchain in `rust-toolchain.toml`:

```bash
# Install Rust (if you don't have it)
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh

# Install the pinned nightly toolchain
rustup toolchain install nightly-2026-08-19 --component rustfmt,clippy

# Clone and build
git clone https://github.com/TreXito/frikadellen-baf-121.git
cd frikadellen-baf-121
cargo build --release
```

The compiled binary will be at `target/release/frikadellen_baf`.

### Launcher Script

A convenience script is included in the repo:

```bash
chmod +x frikadellen-baf-121
./frikadellen-baf-121
```

It checks for an existing binary, builds from source if needed, and runs the bot.

---

## Links

- **Discord**: [discord.gg/42DvX6T9jh](https://discord.gg/42DvX6T9jh)
- **Website**: [auctionflipper.bz](https://auctionflipper.bz)
- **Releases**: [GitHub Releases](../../releases)
- **Coflnet**: [sky.coflnet.com](https://sky.coflnet.com)

## License

This project is licensed under the **GNU Affero General Public License v3.0 (AGPLv3)**.
