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

- [What's New](#whats-new)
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

## What's New

Everything this update changes compared with the previous version. The details are in [Features](#features) and the [Configuration Reference](#configuration-reference).

> **Changed defaults.** Existing configs keep the values they have; these apply when a setting is missing. `auction_duration_hours` is 48 (was 24). The new listing price checks, slot swaps, login bazaar cleanup and bazaar buy rules are on. `bazaar_order_cancel_minutes_per_million` is now only an on/off switch. The stealth daily allowance varies by ±9% (was ±25%). AH profit counts sold items only, so AH totals start again at 0.

**Buying on the AH**
- Buys go ahead of every other queued command, the most profitable first, and wake the queue at once instead of waiting for a poll.
- Less work before `/viewauction`: messages are parsed once, regexes are compiled once, and the console, the tracker and the log no longer hold up the buy.
- The queue no longer spins a CPU core while a buy waits.
- Windows left open by an earlier flow are closed while the bot idles, not when the next buy comes in.
- Listings, claims and auction cancels stay out of the AH flip window and are never cut off halfway. Bazaar orders finish; Manage Orders gives way only at a safe point.
- Bed flips: the wait no longer overshoots, a late window close no longer wipes the timer, and a bed far ahead is no longer given up on.
- Coflnet's deliberately overvalued "challenge" flips are recognised: a corrected flip isn't bought, or is listed at the corrected price.
- The bot's own auctions that Coflnet sends as flips are skipped.
- The panel shows the bot's own reaction time (median and p90).

**Selling on the AH**
- New items are listed 5% under the lowest BIN.
- Other items are raised toward the cheapest comparable BIN and the median of recent sales. Overpriced dyes come down to the market.
- No single item is listed at more than a 5% loss after fees, unless it crashed.
- Flips that were unprofitable from the start are listed instead of staying in the inventory.
- With a full AH, the worst old listing makes room for a good fresh flip.
- Items are found by uuid or exact name right before the click, so a moved item can't go up at another item's price.
- A listing stops when Hypixel refuses the price or the window shows a different one. Items Hypixel refuses to auction are skipped instead of retried forever.
- Stacks are listed as a whole at the price per item times the amount.
- Claims follow sales instead of a 5-minute timer. The "Your Bids" button is found by name, which fixes claims in a co-op Auction House. Auctions already collected are not claimed again.
- The AH-full flag is cleared when a sold auction is claimed; before, listings could stay blocked with free slots.
- Listings from the web panel go before Coflnet's own listing of the same item.
- "Can buy in: Soon!" is read as the last second of the grace period.

**Bazaar**
- Every buy is checked against live prices: margin, turnover, price spikes, expected profit, and what the bot already holds. Order size follows the item's volume.
- Only the item with the exact name is bought ("Protection VI" no longer matches "Blast Protection VI").
- No buying while filled orders sit unclaimed, and two order slots stay free for selling. The order limit is read from chat.
- At most 6 inventory slots of bazaar items; above that the bot sells first.
- Sell offers are put back only when the market really moved. They have a break-even or 5% loss floor, and none once an item crashed.
- Sell offers wait for a free slot, and small lots wait until their buy order has filled.
- Buy orders expire after 30 minutes. Cancels are spaced so Hypixel accepts them, and they count only once Hypixel confirms them.
- The bazaar is tidied after every login and before every break.
- Recommendations that arrive during the AH flip window are held instead of dropped.
- "Sell Inventory Now" is off by default, because it sells every bazaar item in the inventory.
- Sells with nothing left to sell and Manage Orders visits with nothing to do are skipped. A search result click that Hypixel ignored is repeated once.
- Partly claimed orders stay tracked, gemstone orders expire like others, and sell offers no longer show as "0x".
- New item lists: never buy, sell at market price, never sell.
- The bot can log bazaar picks of its own on paper, without placing orders.

**Profit numbers**
- AH profit is booked when the coins are collected, minus the buy price, every listing fee and the claim tax. Profit expected from unsold items is shown on its own.
- Bazaar profit comes from Hypixel's own claim lines, matched first in, first out.
- Rates per hour count only the online time the totals cover.

**Humanization and sessions**
- Pauses between clicks and typing on signs vary like a person's, with rare hesitations. AH buys are not slowed.
- Nights sit at a fixed time of day per account and last 7–9 hours. The last session of a day plays on until then, and bazaar work pauses for a few minutes now and then.
- A day with only seconds of allowance left now ends, instead of logging in and out all night.
- A restart during a break finishes the break.
- Coflnet's automatic `/tip` is limited to one every 45–90 minutes.

**Stability and connection**
- Fixed two deadlocks that could freeze the whole bot.
- A panic in one command drops that command only; repeated panics end the process for a clean restart. Panics are written to the log.
- State files and `config.toml` are written atomically, unknown settings are kept, and an empty config is refused instead of being replaced with defaults.
- A full command queue no longer drops auction cancels, listings, sells or purchase claims.
- A flow that was interrupted can't overwrite the one that replaced it.
- Coflnet reconnects faster, silent connections are replaced, and regional redirects are followed after breaks, with a fallback when the region can't be reached.
- In Limbo only the commands that lead back are sent.
- After a login the bot starts once the sidebar shows SkyBlock instead of waiting out a timeout.
- Release builds keep function names, so a dump of a hang can be read.

**Panel, Discord and logs**
- `web_gui_bind` sets the address the panel listens on.
- Every new setting is in the Config tab, which now says what takes effect right away and what needs a restart.
- The chat is taller on phones, and the price for a stack is clearly the total.
- The Discord bazaar summary comes every 10 minutes and shows the open orders.
- Logs are far smaller (no more full inventory dumps) and are written in the background.

---

## Features

### ⚡ Fast Auction House Buying
Snipes BIN (Buy It Now) auctions in sub-second time. The bot runs on a patched engine at 300 FPS for ~1.65 ms packet detection latency, making purchases before most other players can react. It reacts to confirmed window state (never clicking a slot or window that isn't there) so each action stays within a server tick. Optional **skip** mode (`skip = true`, alias `fastbuy`) pre-clicks the Confirm Purchase button in the same packet burst as the buy click for even faster execution.

AH buys always come first. When Coflnet announces the next flip burst (about 10 seconds ahead), no new bazaar work starts; a bazaar order in progress is finished (8 seconds at most) and Manage Orders stops at a safe point, so the bot is free when the flips arrive. Only an AH buy interrupts a bazaar order, and it does so at once. Bazaar resumes once the burst is over.

**Free for the next flip sooner.**
- A window a flow left open is closed while the bot idles, about half a second after the flow ends. The next buy then doesn't have to close it first, which used to cost it 150 ms.
- Every command still goes out at least one server tick (50 ms) after the bot's last window close.
- `/tip` and plain chat count as done 75 ms after they were sent, instead of 250 ms, while a buy is waiting.
- A claim whose auction window doesn't open within 5 seconds gives way and is retried later, instead of blocking buys for up to a minute. So does a claim Hypixel answers with "This auction has expired!", "wasn't found" or "can't use this when the server is about to restart".
- Listings and claims (several seconds of GUI a buy can't interrupt) also wait out the 5 seconds after any AH flip, since flips come in clusters, and the 20 seconds after Coflnet's countdown even with bazaar flipping off. A listing (7.5-9 s, never cut off) also doesn't start in the last 9 seconds before the next countdown.
- Every kind of Manage Orders visit (the collect pass, the login cleanup's targeted cancels) gives way to a buy, but never between an order click (or its `/bz`) and the window that click opens: the buy waits for that window, at most 0.5 s.
- Queued buys run most profitable first.
- A buy may take 10 seconds plus the time left until its bed lifts (up to 25 seconds more), so a bed flip far ahead is no longer given up before it can be bought.
- An auction cancel is done when Hypixel confirms it in chat, not 2 seconds later.
- In Limbo only the way back (`/lobby`, `/play sb`, `/is`) goes out; other commands are dropped until the SkyBlock sidebar is back.
- After a login the startup work begins once the sidebar shows SkyBlock (about 7 seconds after spawn), not after a 45-second timeout; the timeout stays as a fallback.
- A Coflnet connection that drops after being up for a minute or more retries after about 1 second instead of 5; later retries wait 3, 6, 12 ... 60 seconds. One that goes silent is pinged after 65 seconds and replaced 25 seconds later if nothing comes back.
- Coflnet's redirect to a regional host is also followed when it arrived during a rest break. A regional host that can't be reached or turns the bot away is dropped for the configured one and left alone for 30 minutes. The redirect is never written to the config.
- Coflnet sometimes sends the bot's own auctions as flips. They are recognised by the seller's UUID and skipped.
- An internal error (panic) in one command drops that command only. Three within 10 minutes, or one in the command queue itself, end the process so the service starts it again, never sooner than 10 minutes after the last start.

**Coflnet challenge flips.** Now and then Coflnet sends a flip that is overvalued on purpose and corrects it about 10 seconds later. The bot doesn't buy a flip that was corrected. If one was already bought, its listing is capped at the corrected price, and a warning shows in chat. Listings of freshly bought items wait until 12 seconds after the flip arrived, usually about 5 seconds more than before, so a correction can still come in. Buys are not held up by this.

### 💰 Automatic Selling & Relisting
When your inventory is full the bot enters selling mode — it lists items to the auction house, claims sold auctions, and relist items automatically. An idle failsafe triggers every 30 minutes if no auctions have been listed, forcing a sell cycle so nothing sits idle.

**Originally unprofitable flips are listed too.** When Coflnet's target for a bought flip no longer covers the buy price and fees, the item used to stay unlisted in the inventory. It is now listed at Coflnet's price, but never more than 5% under the buy price after the listing fee and claim tax, unless it crashed (e.g. after an update); then it goes up at Coflnet's price so it can still sell. Crashed means the lowest comparable BIN (same rarity, stars, pet level and skin) is more than 20% under the buy price. The price is still Coflnet's, which counts this item's enchants and upgrades, so a cheap bare copy doesn't drag it down. The same 5% cap covers flips whose price fell after the buy, when the bot has one single copy of the item (with several, the recorded buy price may be another copy's).

**Only the intended item is listed.** Before the click, the bot looks the item up by its uuid (items without one: by exact name) and lists it from wherever it lies in the inventory. If it isn't there, the log says `[Auction] NOT LISTING` and nothing is clicked. Before, the bot listed whatever was in the slot Coflnet had named, so an item could go up at another item's price.

**Panel listings go before Coflnet's.** After a cancel or a listing in the web panel (or by a script using its API), Coflnet's own listing of the same item waits 90 seconds, then goes up if the item is still in the inventory.

**A claimed flip is listed soon.** If Coflnet hasn't asked to list a claimed item after 15 seconds, the bot uploads the inventory and asks for `/cofl sellinventory` once. Otherwise the next inventory read could be 3-7 minutes away.

**New items** (first recorded sale at most `new_item_max_age_days` ago, 30 by default) are listed `new_item_lbin_undercut_percent` (5%) under the current lowest BIN from other sellers, instead of at Coflnet's median-based price. Prices of fresh items fall for weeks as players unlock them, so the median runs ahead of what anyone pays. The price never goes below what the bot paid plus the listing fee and claim tax. Levelled pets and starred items keep Coflnet's price, because their lowest BIN is usually a cheaper variant. The data comes from Coflnet's public API; if a lookup fails, Coflnet's price is used.

**Not under the market** (`comparable_lbin_pricing`). Coflnet prices from median sales, which lag a rising market. Before every other listing the bot looks up the cheapest BIN of the same item from other sellers (same tag, rarity, stars, pet level and pet skin). If that is above Coflnet's price, the item goes up 1% under it, but never more than 10% above Coflnet's price. Coflnet's price is never lowered. Stacks, master-starred items, enchanted books, potions, runes and Midas weapons keep Coflnet's price.

**Checked against recent sales** (`sold_median_pricing`). The lowest BIN is often one odd listing, so the bot also reads the last 72 hours of sales of the same item (same tag, rarity, stars, pet level and pet skin). It takes the lower of the medians of the last 15 and the last 5 sales, needs at least 4, and lists at 2% under that when it is at least 7% above Coflnet's price and above the price from the previous rule, at most 20% above Coflnet's price and always under 100M. A sale whose costly upgrades (ultimate enchant, recombobulator, flawless gems, scrolls, skins and so on) clearly beat this item's can lower the median but never raise it. Dyes are all the same, so one that Coflnet prices more than 10% above the median goes up 2% under the median at once (or 1% under the lowest BIN when that is higher, up to 1.1x the median), but never below the 5% loss floor unless the item crashed; without a known buy price it stays at Coflnet's price. Items from 100M up, stacks, master-starred items and the mixed kinds above are left alone, as are new items, panel listings and flips that were unprofitable from the start. One request per listing at most (3-second limit, reused for 5 minutes); if it fails, the price stays as it was.

**Slot swaps when the AH is full** (`ah_slot_swap_flip_profit`, 5M). When the AH is full, fresh flips wait for a slot while old relists hold them. When a fresh flip (never listed since its buy, estimated profit at least 5M and at least twice the extra listing fee) can't be listed because all slots are taken, the bot cancels the worst listing and lists the flip in its place. The worst listing is one that went up 3+ times since its buy, sits at the 5% loss floor, or is a rune, accessory or armor piece unsold for 12 hours; listings under 2 hours old are kept. The cancelled item goes back to the inventory and is listed again by the normal flow. At most one swap every 5 minutes, only when the bot is idle with nothing queued, and never in the AH flip window.

**Claims follow sales.** The bot opens the AH to claim when Hypixel announces a sale ("[Auction] X bought …"), when Coflnet says something is collectable, when one of its listings has passed its end time, and again if an announced sale wasn't collected within 3 minutes (up to 3 times). The blind sweep runs about every 45 minutes instead of every 5, and the login sweep is unchanged. Before, nearly every claim visit found nothing.

**Listing duration.** Listings run 48 hours by default (`auction_duration_hours`, also sent to Coflnet as `/cofl set listhours`). The 2-day duration fee is about 850 coins more than 24 hours, while every expiry means a new 1–2.5% listing fee when the item goes up again.

### 📊 Bazaar Trading
Automated bazaar flip macro: places buy/sell orders, monitors fill status, collects filled orders, and cancels stale orders based on their age and value. Partially-filled buy orders are auto-cancelled and items relisted. The bot tracks order history and profit persistently across restarts.

Bazaar runs in the gaps between AH flip bursts and is built not to get stuck:

- **No buying past unclaimed orders.** A new buy order is only placed when the orders window was read in the last 5 minutes, no filled order has been waiting to be claimed for more than 2.5 minutes, at least 10 inventory slots are free and the order is worth at least 250k after sizing (see *Order size* below; a small Coflnet amount on a busy item is sized up first, not skipped).
- **AH flips first, bazaar right after.** Bazaar recommendations that arrive during the AH flip window (about 20 seconds after each Coflnet countdown) are held, not dropped: the latest one per item and side. When the window is over and no AH buy is waiting, the ones under 60 seconds old are placed, after every buy check has run again on the prices of that moment. Nothing is placed from the hold while the window is on or a buy is queued. Before, they were thrown away.
- **Order slots for selling.** Buy orders leave 2 order slots free, so bought items can always be listed. The order limit is read from Hypixel's "You reached your maximum of N Bazaar orders!" message, so a Bazaar Flipper upgrade is picked up automatically.
- **Sell offers are cancelled only when that helps.** A sell offer is relisted at the normal age once Coflnet recommends a lower price; otherwise it waits up to two hours. Coflnet's "undercut" messages are only logged: relisting on them mostly put the offer back at the same price. Cancelling and relisting at the same price only loses the place in the queue.
- **No pointless clicks.** A sell is skipped when the item is already listed and none is left in the inventory. Manage Orders is only opened when an order filled or the orders were last checked 2.5 minutes ago or more.
- **Humanized clicks.** Every bazaar click waits a short, randomized pause, and a click is abandoned if the window changed in the meantime.

**Login cleanup.** After every login (end of a rest break or the night), the bot tidies the bazaar before it starts AH flips:

1. Collects every filled order.
2. Cancels sell offers someone has undercut and buy orders someone has outbid. Prices come from Hypixel's public bazaar API at that moment. Orders that still hold the best price stay.
3. Puts the inventory's bazaar items back up as sell offers, one tick under the lowest offer (level with it if that offer is the bot's own). Free order slots go first to the items that would lose most by instaselling.
4. Keeps the rest in the inventory for later sell offers. With `bazaar_instasell_leftovers = true` it instasells them with "Sell Inventory Now" instead.

AH flips are not held back during the cleanup: its clicks give way to every buy, and the cleanup carries on afterwards. Setting `startup_cleanup_huge_flip_profit` above 0 holds back AH flips below that expected profit instead. Coflnet's bazaar recommendations wait until it is done. It ends after 3 minutes at the latest; a typical run takes about a minute.

**Before each break** the bot reads the orders window once more (at most 25 seconds), collecting fills, so the web panel shows the current orders while it is offline. Bazaar lots still waiting for a sell offer are then offered as far as order slots allow (at most 30 seconds), so they sell during the break.

**At most 6 bazaar stacks in the inventory** (`bazaar_max_inventory_stacks`). While 6 or more inventory slots hold bazaar items the bot bought, it places no new buy orders and puts those stacks up for sale after 2 minutes instead of 10, one every 20 seconds. Sell offers already placed and buy orders already open carry on as normal. Only the bot's own purchases count, from the bazaar ledger (the claim lines in chat): your own items and AH flips that happen to be bazaar products don't, and next to a bought lot only as many slots count as the ledger holds units.

With `bazaar_instasell_leftovers = true`, stacks above the cap are instasold with "Sell Inventory Now" instead. That button sells every bazaar-sellable item in the inventory, not only the counted stacks, and at whatever price it gets. That is why it is off by default.

**Leftovers get sell offers, not instasells.** A bazaar stack the bot bought that sits in the inventory for 10 minutes without a sell offer (Coflnet normally recommends the sell within a minute) is offered at the lowest offer − 0.1, one item per minute, while the bot is idle and outside the AH flip window. Items the bot didn't buy are never listed. Neither is an item of which the inventory holds more units than the bot bought: a sell offer takes every unit in the inventory, yours too. Never below the item's floor: break-even after tax while the lot is under 2 hours old, then at most 5% under cost. If the market is below the floor, the offer goes up at the floor and waits there, instead of the stack waiting in the inventory.

**Sell offers wait for a slot instead of being refused** (`src/bazaar_sell_hold.rs`). While all 21 order slots are taken, sell offers are held back; when a slot frees, the most valuable waiting lot goes first. A lot worth under 1M whose buy order is still filling waits up to 10 minutes for the rest, so it takes one slot and one offer. That wait is skipped when inventory room is short (6 bazaar stacks, or fewer than 10 free slots), in the login cleanup and before a break, where held lots go up as far as slots allow. Log lines start with `[BzHold]`.

**Own picks, on paper only** (`src/bazaar_picker.rs`, `bazaar_own_picks`). Every 5 minutes the bot logs which item it would buy on its own under the buy rules below (size, price, expected profit), then follows that order against the minute-by-minute market data and logs whether it would have filled and sold, and at what margin (`[BzPicker]` lines). It places no orders. The log starts once an hour of price history is there.

**Crashed items are sold anyway.** When the lowest offer on the market (a price under 3 minutes old) is more than 20% under what the bot paid, for example after an update made the item worthless, the floor is lifted: the offer goes at the lowest offer − 0.1 like any other, and the log says `[BzPricing] <item> crashed N% under cost — 5% loss limit lifted`. An item that needed this had no exit through Coflnet, so the bot doesn't buy it again for 24 hours.

**Buy rules** (`src/bazaar_gates.rs`). Each Coflnet buy recommendation is checked against live bazaar prices, refreshed once a minute outside the AH flip window:

- **Margin:** net margin after tax, (lowest offer − 0.1) × (1 − tax) ÷ buy price, must be 2–40%. Wider spreads look manipulated.
- **Liquidity and spikes:** the item must turn over at least 20M an hour, and its price must not be more than 10% above its 24-hour median.
- **Outbid recommendations:** if someone already bids above Coflnet's price, the order joins the top bid (+0.1) instead of queueing behind it.
- **One lot per item:** no new buy while a buy order for the same item is open, or while unsold units are still held, unless the new price is within 2% of what they cost.
- **Skipped items:** weak or volatile items (`bazaar_buy_skip_items`: Refined Tungsten/Umber/Diamond/Mithril, Tungsten and Umber Keys, Summoning Eye, Booster Cookie, Recombobulator, Wet Sponge, Ultimate Wise V), plus attribute shards (product ids `SHARD_*`) and essences. Dragon shards (Power, Apex and Komodo Dragon) are bought like other items, and so are plain items such as Glacite or Prismarine Shard.
- **Expected profit:** order value × the lower of the net margin now and its 24-hour median, at least 250k (`bazaar_min_order_profit`). Smaller orders take one of the 21 order slots for little. Without live market data the check is skipped.
- **Order size:** 5% of the item's hourly volume, at least Coflnet's amount, at most 15M and 2 stacks.

  Orders of about 1–2% of hourly volume earn little for a whole buy/claim/sell/claim cycle, so the size is one of the biggest levers for bazaar profit. Raising the share and the cap earns more on deep markets but ties up more coins per order.

**Before a break of 15 minutes or more** the bot also cancels its unfilled buy orders. A buy that fills while the bot is away means the price fell to it, and lots held across an offline gap are the ones that tend to lose. Sell offers stay up and keep filling.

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
| **AH Profit** | Realised auction house profit (collected coins minus buy price, all listing fees and the claim tax), its rate and chart. The profit expected from unsold items is shown separately and is not part of any total |
| **BZ Profit** | Bazaar profit chart and order history |
| **Total Profit** | Combined AH + Bazaar profit overview |
| **Game View** | Your character's full inventory and guild vault contents |
| **Config** | GUI editor for all `config.toml` settings, organized by category. Most changes take effect after the next break or restart |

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

Bazaar activity is posted as one summary every 10 minutes: orders placed, collected and cancelled, net profit, and the orders open right now (buy orders, sell offers and orders waiting to be claimed) as of the latest order check.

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

Set `multi_switch_time = 0` or leave it unset to disable rotation.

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
- The daily allowance is redrawn within ±9% every day (660 minutes gives 10–12 hours), so no two days match. Once it is spent the bot does not take another short nap: it logs off for the night. The night sits at a fixed time of day per account (starting between 02:00 and 04:00 UTC, ±45 minutes each day, lasting 7–9 hours), so days average 24 hours instead of drifting later. When the next nap plus one more session would run into the night, there is no nap: the last session goes on until the night starts (or the allowance runs out), like a player who stays on until bedtime, instead of logging off a mean 20 minutes early. While online, the bot pauses bazaar work for 1–3 minutes every 30–60 minutes; AH flips are still bought and items still listed and claimed.
- The day is persisted in `stealth_day.json` next to the executable, so a crash or a manual restart mid-day does not hand the account a fresh allowance, and only time spent online counts against it. The end of the current online span is kept too, so a restart does not draw a new, longer one. If the bot was off for a whole night, the next start begins a new day.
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

The `config.toml` file is created automatically on first run. You can edit it with a text editor or use the **Config** tab in the web panel. Most settings are read once at startup, so a change takes effect after the next break or restart. Applied right away when saved in the web panel: `enable_ah_flips`, `enable_bazaar_flips`, `only_claim_own_auctions`, `web_gui_password` and `auction_duration_hours` (for the listings Coflnet starts).

The bot rewrites the file only when a setting changes (that drops comments). A setting it does not know, such as a typo or one from a newer version, stays in the file and is named in a warning in the log.

### General

| Field | Type | Default | Description |
|---|---|---|---|
| `ingame_name` | string | — | Minecraft username(s), comma-separated for multi-account |
| `multi_switch_time` | float | `0` | Hours between account switches (0 = disabled) |
| `web_gui_port` | integer | `8080` | Port for the web control panel |
| `web_gui_bind` | string | `"0.0.0.0"` | Address the panel listens on. `0.0.0.0` = reachable from other machines (needed for a VPS). `127.0.0.1` = this machine only; reach it remotely with `ssh -L 8080:127.0.0.1:8080 user@vps` |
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
| `auction_duration_hours` | integer | `48` | Duration for new auction listings (hours); also pushed to Coflnet as `/cofl set listhours` |
| `auction_listing_delay_ms` | integer | `1500` | Delay in ms between listing items |
| `new_item_lbin_relist` | boolean | `true` | List new items under the lowest BIN instead of at Coflnet's price (see Automatic Selling & Relisting) |
| `new_item_max_age_days` | integer | `30` | An item counts as new for this many days after its first recorded sale |
| `new_item_lbin_undercut_percent` | float | `5.0` | How far under the lowest BIN new items are listed (%) |
| `comparable_lbin_pricing` | boolean | `true` | List at max(Coflnet's price, cheapest comparable BIN − 1%), at most 10% above Coflnet's price (see Automatic Selling & Relisting) |
| `sold_median_pricing` | boolean | `true` | Also list 2% under the median of recent sales when that is 7-20% above Coflnet's price; dyes priced over 1.1x the median go down to it (see Automatic Selling & Relisting) |
| `ah_slot_swap_flip_profit` | integer | `5000000` | With a full AH, swap the worst listing out for a waiting fresh flip with at least this estimated profit; `0` = off |
| `only_claim_own_auctions` | boolean | `false` | Co-op profiles: never press "Claim All" and only claim auctions this account listed itself, leaving co-op members' sales for them |
| `max_items_in_inventory` | integer | `12` | Maximum flip items to hold in inventory |

### Bazaar

| Field | Type | Default | Description |
|---|---|---|---|
| `bazaar_order_check_interval_seconds` | integer | `60` | How often to check bazaar order status (seconds) |
| `bazaar_order_cancel_minutes_per_million` | integer | `1` | Legacy: `0` turns every age-based cancel and relist off. Any other value turns them on; the timing comes from the two fields below |
| `bazaar_buy_order_max_minutes` | integer | `30` | Cancel an unfilled buy order after this many minutes (at least 5). Being outbid is no reason to cancel; a partly filled order is collected and the rest stays open until this age. `0` = never |
| `bazaar_sell_relist_minutes` | integer | `30` | Put a sell offer back lower only once it is this old and the market moved: someone offers lower (relist 0.1 under them) or Coflnet recommends at least 0.5% less. Never under break-even after tax while the lot is under 2 h old (then at most 5% under cost; no floor once the best offer is more than 20% under cost), never above the best offer, at most 3 relists per lot, then only the 2 h stale rule. Never instasold. Offer records survive restarts (`bazaar_sell_offers.json`). `0` = only the 2 h stale rule |
| `bazaar_tax_rate` | float | `1.25` | Bazaar sell tax percentage: 1.25, minus 0.125 per Bazaar Flipper level (1.125 with one level). Used for the break-even sell floor |
| `startup_bazaar_cleanup` | bool | `true` | Run the login cleanup (collect, cancel undercut/outbid orders, re-offer, instasell the rest) before AH flips start. Only with bazaar flips on |
| `startup_cleanup_huge_flip_profit` | integer | `0` | During the login cleanup, only AH flips with at least this expected profit are bought. `0` holds none back: the cleanup's clicks give way to buys anyway, and holding flips loses profit |
| `bazaar_max_inventory_stacks` | integer | `6` | Inventory slots of bazaar items the bot bought (per the bazaar ledger) at which buy orders stop and the stacks are put up for sale after 2 minutes. `0` = no cap |
| `bazaar_instasell_leftovers` | bool | `false` | Instasell bazaar leftovers with "Sell Inventory Now" (login cleanup, more bazaar stacks than the cap). It sells every bazaar-sellable item, shards and books included |
| `bazaar_buy_min_margin_percent` | float | `2.0` | Minimum net margin after tax for a buy: (lowest offer − 0.1) × (1 − tax) ÷ buy price − 1 |
| `bazaar_buy_max_margin_percent` | float | `40.0` | Wider margins look manipulated and are skipped |
| `bazaar_buy_min_turnover_per_hour` | integer | `20000000` | Coins per hour the slower side of the item's book must trade |
| `bazaar_buy_max_spike_percent` | float | `10.0` | Skip items more than this % above their 24-hour median price |
| `bazaar_buy_volume_share_percent` | float | `5.0` | Buy-order size as % of the item's hourly instasell volume (at least Coflnet's amount) |
| `bazaar_buy_max_order_value` | integer | `15000000` | Largest single buy order; an item that costs more per unit is not bought |
| `bazaar_min_order_profit` | integer | `250000` | Smallest expected profit of one buy order after tax: order value × the lower of the net margin now and its 24-hour median. `0` = off |
| `bazaar_own_picks` | string | `"log"` | The bot's own bazaar picks: `"log"` logs what it would buy and how that would have gone, `"off"` nothing. `"on"` is refused for now and only logs |
| `bazaar_buy_skip_items` | list | see `src/bazaar_gates.rs` | Product ids or names never bought; attribute shards (`SHARD_*`, except the dragon shards) and essences are always skipped |
| `bazaar_sell_at_market_items` | list | `[]` | Product ids or names sold at the market price whatever they cost (no break-even hold, no 5% loss limit) |
| `bazaar_never_sell_items` | list | `[]` | Product ids or names never offered on the bazaar; they stay in the inventory |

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
| `stealth_min_break_minutes` | integer | `30` | Minimum offline gap in minutes. When the day is so tight that every gap would be this short, gaps vary ±30% around it instead |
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
| `auto_cookie` | integer | `0` | Hours of booster cookie time left: at login the bot buys a cookie when less than this is left (0 = disabled) |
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
