# <img src="https://raw.githubusercontent.com/yukimemi/engawa/main/assets/logo.svg" alt="Engawa" width="240" height="64">

Join the public veranda from your editor, shell, or browser and choose a room to chat in. No account or central chat server is required. The desktop dashboard, CLI peer, and Neovim plugin use the `engawa` binary; the standalone browser can participate without it.

![The engawa web dashboard: browse the rooms, enter #Rust, read the conversation, send a message and get a reply](assets/engawa-web-demo.gif)

*The `engawa web` dashboard, recorded on a disposable loopback-only private veranda with synthetic participants. To re-record it, see [scripts/demo](scripts/demo/README.md).*

## Get started

Install `engawa` from the latest [GitHub release](https://github.com/yukimemi/engawa/releases), no Rust toolchain required. You can inspect [`install.sh`](install.sh) or [`install.ps1`](install.ps1) before running them.

**macOS (Apple Silicon) / Linux (x86_64)**

```sh
curl -fsSL https://raw.githubusercontent.com/yukimemi/engawa/main/install.sh | sh
```

Installs to `~/.local/bin/engawa` and prints instructions if the directory is not on `PATH`.

**Windows (x86_64, PowerShell 5.1+)**

```powershell
irm https://raw.githubusercontent.com/yukimemi/engawa/main/install.ps1 | iex
```

Installs to `%LOCALAPPDATA%\engawa\bin\engawa.exe` and adds that directory to the current session and user `PATH`. Reopen Neovim or other running apps to pick up the change.

On other platforms, or to build from source, install with `cargo install --locked engawa-chat`. Once `engawa` is on `PATH`, run `engawa web` to open the dashboard.

Select a room in the dashboard, or create one and choose whether it keeps history. Stop the process with Ctrl-C. `engawa web` serves the same room and chat interface as [the browser client](https://yukimemi.github.io/engawa/), but runs locally and uses your native profile and settings. The hosted client uses a separate browser profile. For Neovim, see [engawa.nvim](https://github.com/yukimemi/engawa.nvim).

Both clients show rooms beside the conversation on wide windows. On narrow windows, use the room-list button to return to the list. Use **Actions** on a post to reply, mention or repost; room invitations, filters and management are in **⋯**.

If the default browser cannot open, `engawa web` prints a private recovery URL when run in a terminal. Open it yourself; never share it. Redirected diagnostics omit the session credential.

Engawa uses [kaishin](https://github.com/yukimemi/kaishin) to check for a binary update in the background when you open the dashboard or start an editor session. Checks are throttled to once per day. Updates do not interrupt chat; the new executable takes effect on the next launch. Run `engawa self-update` to update immediately without a prompt, or `engawa self-update --check` to check only. Set `ENGAWA_NO_AUTOUPDATE=1` to disable background updates. Mobile guests load the deployed web client instead; they do not install a CLI.

### Use Engawa from a shell or an agent

Start `engawa --veranda public peer` in one terminal. This is a **local CLI peer**, not a public server: it keeps the same connection alive between commands, independently of your dashboard or editor. Stop it with Ctrl-C. For a private veranda, use `--veranda private --config path/to/veranda.toml` instead; use the same scope, config and data directory on both sides.

```sh
engawa --veranda public rooms --json
engawa --veranda public read '#engawa-dev' --limit 10 --json
engawa --veranda public watch '#engawa-dev' --jsonl
engawa --veranda public send '#engawa-dev' 'Hello from my editor' --json
```

Room names match exactly; use the room ID from `rooms` if multiple rooms have the same name. Reads show what this peer has received, not a global transcript. A successful send means queued locally, **not** acknowledged by another person. `watch` streams changes; stop it before switching this peer to another room.

### Rich messages

Both dashboards turn HTTP(S) URLs into links. Select a message to reply, repost it in the same room, or mention its posting key. You can also type `@` in the composer and select a suggestion by display name or key prefix; suggestions come from visible posts in that room, not a live membership list. Distinct posters with the same name (including anonymous posters) are distinguished by their posting keys. A mention is highlighted for the addressed peer. A reply or repost references the original message ID, rather than copying its text. If the original is unavailable, withdrawn, or hidden by your local filters, its content is not revealed by the reference.

Attach a PNG, JPEG, GIF or WebP file up to 10 MiB and 4096 pixels per side. Engawa removes EXIF, XMP and common text metadata from new attachments by default without recompressing the image or losing transparency or animation. If metadata cannot be removed safely, the post fails rather than sharing the unmodified file. In either dashboard, uncheck **Remove image metadata** to share that file byte for byte. The box is checked again each time you attach or replace an image. Removing EXIF orientation can change how the full-resolution image and its preview are rotated.

Room gossip carries only the signed image hash, MIME type and size. Both dashboards automatically show a small thumbnail for newly uploaded images as their messages become visible. The thumbnail is a separately signed JPEG preview (up to 256 pixels per side and 16 KiB), retrieved from peers without downloading the full image. Tap the preview to fetch and verify the full-resolution bytes shared when the image was posted, not the pre-removal file. If a preview is unavailable, including for images posted by earlier clients, **Show image** still works. There is no central file storage.

Full-resolution images you upload or explicitly download are cached locally. Retained rooms can serve cached images within the usual history sharing window; live-only images are kept in memory and disappear with the session. The full-resolution image cache is bounded to 256 MiB per retained profile and 64 MiB for live-only rooms, evicting older cached images when full. Previews use separate 16 MiB retained and 4 MiB live caches. A withdrawal or history expiry removes the corresponding local attachment and preview. Local moderation also applies to image access. External images in links are never loaded automatically.

In the CLI, take message IDs and `sender_key` values from `read --json` or `watch --jsonl`:

```sh
engawa send '#engawa-dev' 'Thanks!' --reply-to <message-id>
engawa send '#engawa-dev' 'This is for you' --mention <sender-key>
engawa send '#engawa-dev' '' --repost-of <message-id>
engawa send '#engawa-dev' 'Screenshot' --image screenshot.png
engawa image '#engawa-dev' <message-id> --out screenshot.png
```

Use `--keep-image-metadata` with `--image` to disable metadata removal for that attachment. After upgrading, restart any running `engawa peer` before sending an attachment. An older running peer rejects image sends from the updated CLI rather than sharing the unmodified file.

Plain posts retain their original wire format. Clients without rich-message support cannot receive the new posts; upgrade them to see references and attachments. Do not downgrade a profile after it has saved rich posts: older clients cannot decode those records. Use an independent data directory if you need an older client.

Engawa v0.14 clients can still read new image posts and fetch their full-resolution images: thumbnails use a separate protocol and do not change the signed post format.

### Profile avatars

In either browser dashboard, enter a room and open **Settings → Profile avatar**. Upload a PNG, JPEG, GIF or WebP (up to 10 MiB and 4096 pixels per side), replace the current image, or remove it. Engawa center-crops and corrects orientation, then shares only a 64 × 64 JPEG of at most 2304 bytes. The original is not shared or stored. A silhouette is shown when no avatar is available.

Your choice is saved on this browser profile or native data directory. Changes are shared in the current room and applied to other rooms as you revisit them. In each room the avatar belongs to the same signing key as your posts, not to your display name or trip. Edits also affect existing posts signed by that key. Bear in mind that using the same image can link your posts across rooms.

Retained rooms preserve signed avatars and removals independently of chat history; another upgraded peer can catch up from any peer still holding the latest state, even when you are offline. Live-only profiles and posting keys are held only in memory: past live-session keys cannot be recovered after restarting, so their posts cannot be updated by the new key. If nobody still holds a live room’s profile state, it cannot be recovered.

A device tracks up to 512 avatar senders per room, with space reserved for its own posting key. A sender's removal still counts: discarding it would let a replayed signed image bring back the removed avatar. Once a room reaches this limit on a device, new senders' posts still arrive but show the silhouette there.

The room protocol adds v1 signed profile packets to the existing history exchange; ordinary post packets, room IDs and invitations are unchanged. Upgrade the clients that should display or relay avatars; older clients ignore the new packets. The browser upgrades its history database to IndexedDB schema 5 without deleting posts or retained-room signing keys. The native client adds avatar storage and starts persisting room posting keys for retained rooms. Posts from before the upgrade whose signing key was never saved will continue to show the silhouette. No reset is needed. If a stale browser tab blocks the database upgrade, close it and reload. To run an older browser build, use a separate browser profile rather than deleting your current site data.

### Desktop configuration

The CLI, desktop web dashboard, and Neovim use the same optional TOML configuration. Place `config.toml` in `$XDG_CONFIG_HOME/engawa` if that variable is an absolute path. Otherwise the default is `%APPDATA%/engawa` on Windows, `~/Library/Application Support/engawa` on macOS, or `~/.config/engawa` on Linux. Engawa never searches the current project for a config. Without a file, existing defaults apply.

```toml
auto_update = true
language = "en"  # "ja" for Japanese; English is the default
# data_dir = "profiles/personal"  # relative to the config directory
# invite_base = "https://yukimemi.github.io/engawa/"

[vars]
work_room = "Rust"

[[favorites]]
name = "{{ vars.work_room }}"
history = true

[[favorites]]
name = "もくもく"
history = false
```

Favorites appear first in declaration order, even if no one is online. They do not join or advertise a room. The same name with a different history policy is a separate room; duplicate favorites appear only once. Mobile guests do not receive the host's preferences.

[`teravars`](https://github.com/yukimemi/teravars) loads `config.toml`, then alphabetical `config.*.toml` overlays, then `config.local.toml`. Standard template helpers, `[vars]`, and relative `include = ["common.toml"]` are supported; shell execution is not enabled. `engawa --config <file-or-directory> web` or `ENGAWA_CONFIG` selects a different config. An explicit file loads just that file and its includes.

`--data-dir` takes precedence over `ENGAWA_DATA_DIR`, which takes precedence over `data_dir` in TOML. `ENGAWA_INVITE_BASE` overrides `invite_base`; setting `ENGAWA_NO_AUTOUPDATE` disables background updates regardless of `auto_update`. Explicit `self-update` is independent of the chat configuration.

### Handles and trip marks

Posts are anonymous by default. To use a fixed handle in the desktop dashboard or Neovim, add this to `config.toml` and restart the session:

```toml
[identity]
name = "ゆき"
trip = true  # optional; omit for a name without a mark
```

In the standalone browser, open the name settings in a room and save a handle; clear it to post anonymously. A plain name is not unique. With `◆`, peers verify a signature from a veranda-specific key. By default this key is generated locally: it stays the same across rooms and restarts on that profile. CLI (`engawa peer`) has its own profile, independent of Neovim and `engawa web`. Changes affect future posts only. Reusing a distinctive name can still link you across verandas.

**Use the same ◆ on selected clients.** Generate a recovery code in a private location, outside your dotfiles repository:

```sh
engawa trip new --out my.trip
```

The command creates a new file and will not overwrite an existing one. Set `trip_file` in the same `[identity]` section as `name` and `trip = true`, for example `trip_file = "my.trip"` if the file is beside `config.toml`. Restart the native session (`q`, then `:Engawa` in Neovim). CLI and Neovim will share the mark if they use that config; to keep your AI separate, start its peer and commands with a config that omits `trip_file`.

On the phone, open the name settings in a room, save a handle with the trip mark enabled, and import the code from the file. Alternatively, generate a code in the browser, back it up privately, and import it on the devices you choose. The browser remembers only the derived key for that veranda; repeat the import on other verandas. The same code gives the same ◆ across clients within a veranda, but a different ◆ in another veranda. Forgetting the imported key (or removing `trip_file` and restarting) restores the profile's original mark if it still exists.

Treat the code like a password: anyone who has it can impersonate the mark. Never post it, put it in a URL or command argument, or check it into version control. It does **not** copy message history, room ownership, moderation rules, or the right to withdraw another device's posts. There is no remote revocation.

**Find a memorable mark.** All clients display the fingerprint as 16 lowercase Base32 characters (`a`–`z`, `2`–`7`). To find three new keys whose mark contains `yuki` anywhere:

```sh
engawa --veranda public trip find yuki --count 3 --out-dir ./private-trips
```

The search runs locally without joining a room. Each hit prints its public ◆ and saves a private `<mark>.trip` recovery file; it never selects an identity for you or overwrites an existing file. Point `trip_file` at the candidate you want. For a private veranda use `--veranda private --config <its-config.toml>`: a match in one veranda will generally not match in another. Longer patterns take exponentially more work. Stop with Ctrl-C or set `--max-attempts N`; already saved candidates remain usable. Compare the whole mark, not just the chosen word.

**Desktop upgrade and downgrade (v0.6.0):** Stop all older Engawa processes, including editor sessions, and back up the profile directory before upgrading. v0.6.0 can read existing anonymous history, but once a named post is sent or received in a retained room, v0.5.0 cannot read that room's history database records and may fail to enter or refresh the entire room, including anonymous posts. Even a client with no `[identity]` configured can save named posts from other peers. Do not share a data directory between v0.6.0 and older desktop versions, across either public or private verandas. To downgrade, stop v0.6.0 and use a separate data directory or restore the pre-upgrade backup into a separate directory; also remove `[identity]` from the older client's configuration. Keep the upgraded profile intact for use with v0.6.0 or later. Anonymous wire compatibility does not imply shared-storage compatibility.

### Your own veranda

With no `[veranda]` section, you join the public veranda (**みんなの縁側** in Japanese). To start a separate, invitation-only space, create a **new** config file in a private directory:

```sh
engawa veranda new "yukimemi さん家の縁側" --out my-veranda.toml
engawa --config my-veranda.toml web
```

The file contains a `[veranda]` name and a randomly generated 32-byte key. `--out` refuses to overwrite an existing file; without it the command prints the secret configuration to stdout. Do not commit the file. To use it with Neovim, set `ENGAWA_CONFIG` before starting the editor. Another native peer can use the same configuration. Renaming the veranda does not change its membership; using a different key creates a different veranda and history.

Unlike the public veranda (which starts with the three built-in rooms `雑談`, `もくもく`, and `質問`), **a private veranda starts with zero rooms** on both native and browser clients. Create the first room (which is signed so its creator can rename or close it), or share the veranda invitation link before opening a room.

**Existing private verandas and legacy compatibility:** Updating stops injecting unused legacy default rooms (`雑談`, `もくもく`, `質問`) into private verandas without deleting saved posts, changing room IDs, or forging ownership:

- A legacy private default room is still restored locally if it has unexpired saved posts, unexpired withdrawal receipts/floors, an explicit local room preference (alias, mute, or block), or a configured desktop `[[favorites]]` entry.
- Direct `v2` invitations to legacy private rooms remain valid.
- If an older peer is actively occupying a legacy private default room, newer clients display it temporarily while fresh presence announcements arrive and drop it once presence expires, without pinning or persisting it unless you join and retain history.
- Legacy rooms have no owner key and still cannot be renamed or closed; if you want to hide a retained legacy room locally, mute or block it in room display settings. Creating a new room with the same name (`雑談`, etc.) creates an independent signed room with its own ID.
- Tradeoff: a legacy private default room with no local history, room preference, or favorite is no longer listed while nobody is in it; reaching it again requires an active peer, a direct invitation, or a desktop `[[favorites]]` entry.

Share the dashboard's invitation via a private channel. The **whole link is a bearer key**, even for a direct room invitation: anyone who receives or forwards it can access the entire veranda and its rooms. The veranda name is a sign, not a verified owner identity. Public and private rooms with the same name have separate IDs and history. To stop using a leaked key, generate a new one and redistribute it; there is no per-person revocation, and already received copies cannot be erased.

The invitation's `#` fragment is consumed by the browser, not sent to the static site's HTTP server. It is still visible to anyone with the URL, browser history, clipboard, or access to the hosting page's scripts. Private gossip payloads are authenticated and encrypted with keys derived from the veranda secret. This does not hide the existence or IP addresses of peers from the underlying network, nor encrypt history at rest.

### Create or switch verandas on a phone

Open [Engawa in your browser](https://yukimemi.github.io/engawa/) and choose the public veranda to meet other people. Everyone sees the same public entry at the top, even in a fresh profile. It cannot be renamed or forgotten. Opening the picker alone does not connect you. You can also create a private veranda or change the display language between English and Japanese. This language setting is saved in your browser, not sent to your peers.

Tap the veranda name in the header to browse your saved verandas. Closing the picker or choosing the current veranda returns to the same screen: your chat stays connected, incoming posts continue to arrive, and unsent text stays in the composer. Opening the picker on a hosting phone does not stop friends from joining.

Creating a private veranda saves it; another person's private invitation is saved only when you choose to save it after joining. Choosing a different veranda switches the connection. If this phone is hosting, Engawa asks before closing that host. Renaming changes only a private entry's local label. Forgetting it does not revoke invitations or erase other participants' history. Public invitations lead to the same built-in veranda, not a second saved entry.

On the creating phone, keep the tab open while someone joins. A locked phone, a suspended tab, or switching to another veranda may make that invitation temporarily unreachable. Reopen the original entry in the same browser to host again with the same invitation. Hosting is limited to one tab per veranda. The membership key and a separate private hosting identity are kept in IndexedDB; clearing site data or forgetting the owned entry removes the hosting identity. An invitation grants membership, not a backup of the hosting identity. Use a trusted browser profile, not a shared device.

### Invite someone on a phone

The desktop dashboard offers two links. A **veranda invitation** works even when the desktop has not joined a room. A **room invitation** opens one particular room. Share the link from the dashboard, not the address bar. No CLI, VPN, or shared Wi-Fi is required on the phone.

An invitation shows the destination before it connects. A direct room invitation also shows the room name and history policy. Once inside, use the room-list control to leave just the room and stay on the veranda. Already received live-only messages stay in session memory if you visit another room on that veranda. Disconnecting from the veranda is a separate action that ends the session.

On a wide browser window (48rem or more), the lobby shows the room list alongside the conversation. Select another room or create one from the list; switching out of a live-only room asks for confirmation. On narrower screens, use **部屋一覧** to return to the list. Resizing does not leave the room or discard a draft. Direct room invitations retain the single-room view until you open the lobby.

The phone runs its own iroh endpoint and signs its own posts; it never receives a native peer's local API token. Both link types carry a bootstrap endpoint and relay; private invitations also contain a veranda membership key. Keep the inviter online for a link's initial connection. The permanent public entry, unlike a link, can start with zero other participants and discover arrivals.

The browser transport is iroh over relays, not WebRTC. Switching tabs or hiding the app does not intentionally disconnect it. Returning to the app or regaining connectivity triggers discovery and history reconciliation again. Mobile operating systems and browsers can nevertheless throttle timers, freeze execution, close network connections, or terminate the page without warning. [WebKit explicitly suspends iOS tabs when possible](https://webkit.org/blog/8970/how-web-content-can-affect-power-usage/); [Chrome's Page Lifecycle documentation](https://developer.chrome.com/docs/web-platform/page-lifecycle-api) describes hidden, frozen and discarded pages. Installing Engawa as a PWA does not remove these restrictions, and a service worker cannot guarantee a continuously running peer.

For reliable availability, keep an `engawa --veranda public peer` running on an always-online desktop or server; for a private veranda use the matching private configuration instead. Keep that machine awake and its network reachable. It is another P2P participant, not a central history server. Catch-up requires a reachable peer that still has the records within the synchronization window.

Room listings come from signed gossip announcements, not a central directory. To reach a participant on another relay, the browser can use iroh's public address lookup for an endpoint ID and relay address. Room names, policies, and chat messages are not published to that lookup service.

For invitation-free discovery, the public browser entry and desktop's default public node use [Nostr ephemeral events](https://github.com/nostr-protocol/nips/blob/master/01.md) as a meeting point. Native peers also retain Mainline DHT discovery. The Nostr relays see public session endpoint IDs, iroh relay addresses, freshness timestamps, proofs, and normal connection metadata such as IP addresses. They do **not** carry the list of rooms, chat messages, history, private veranda names, or membership keys. Engawa rejects stale announcements; ephemeral delivery does not guarantee a third party never records them. Joining a private veranda does not use this meeting point. If discovery relays are unreachable, finding new peers may fail; existing invitations still work independently.

In a retained room, the browser stores its room-specific posting key and received signed posts in IndexedDB. Rejoining on the same profile and site restores local history; eligible posts can still be withdrawn. Clearing site data removes local copies and keys. Private browsing or browser storage eviction can remove them sooner. In a live-only room neither posts nor posting keys go to disk. The separate room-management key (for rooms you create) and optional veranda trip key may persist regardless of the history setting.

### Host the static invite page

The `invite-pages.yml` workflow builds the browser guest and deploys it to GitHub Pages on `main` (select **GitHub Actions** under repository Settings → Pages). For another HTTPS static host, build the same bundle:

```sh
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version 0.2.130 --locked
python browser/build.py
```

Serve the contents of `target/invite-site/` with `application/wasm` for `.wasm`. Before starting the desktop peer, set `ENGAWA_INVITE_BASE` to the URL of that page (default: `https://yukimemi.github.io/engawa/`). A loopback HTTP URL is also supported for local development. Only the static client is hosted: room discovery, messages and history do not pass through the static site.

For an end-to-end check, build the native binary and site, install Python Playwright and WebKit, then run `python tests/browser_invite.py target/debug/engawa --private` (`.exe` on Windows). It uses temporary profiles, an actual HTTPS iroh relay, and a phone-sized WebKit browser without posting to the public veranda.

Use `--presence` instead of `--private` to check the observed device counts on both dashboards, including automatic expiry after leaving a room.

Run `python tests/browser_picker.py` for the phone-only path: two isolated WebKit profiles create, share, join and reopen a private veranda over a real relay with no native host. Pass `--site https://yukimemi.github.io/engawa/` to test the deployed site instead of the local build.

## What survives when everyone leaves?

On the public veranda, the three built-in rooms (`雑談`, `もくもく`, `質問`) always appear in the room list. Private verandas start empty and list only rooms you create, discover, retain, configure as favorites/preferences, or join by invitation. Peers can discover other rooms through signed announcements. The room list counts devices observed in each room over P2P, not people or a complete total. This device counts only in the room it has open. Other devices may remain counted after leaving or disconnecting until their signed notices expire (about 90 seconds).

History synchronization follows the selected veranda rather than the displayed room. Retained rooms can be discovered and reconciled without opening each one; devices that only share history are not counted. Switching verandas ends synchronization of the previous veranda. Live-only rooms are not synchronized in the background, and a legacy direct invitation remains room-scoped until the lobby is explicitly opened.

- **Live only:** Switching rooms on the same veranda keeps already received messages in this session's memory (up to 16 recent live rooms, 1,000 posts per room). You don't receive posts while away from the room. Leaving the veranda, closing the session or reloading the page discards these copies. No live-only history is written to disk or replayed to other peers.
- **With history:** A peer shares the latest 1,000 posts it received in that room within 30 days, **across all authors**, plus eligible signed withdrawals. A fresh peer cannot fetch anything if nobody with that history is online. Peers compare short hashes of their histories and exchange only what differs, so a room that is already in sync costs about one small packet per peer each minute. By default the local window is also 30 days and 1,000 posts. To keep more **on this device only**, set the following in `config.toml` (or use the standalone browser's device history settings):

  ```toml
  [history]
  days = 365
  posts = 5000
  ```

  Limits are per retained room (7–365 days, 200–5000 posts). With smaller limits, this device also stores and shares only that much. A larger local archive is never a source of extra history for network requests. Old local copies may therefore outlive what a new peer sees, and a withdrawal cannot be broadcast after the synchronization window expires.

The history policy is part of the room ID. Two rooms can share a display name without sharing messages. Withdrawing your own post sends a signed removal notice; it can't erase screenshots, backups, or copies kept by other clients.

The default profile lives under `engawa` in your OS's local application data directory. Use `engawa --data-dir <directory> web` or set `ENGAWA_DATA_DIR` to choose another profile. Use separate directories for independent peers.

## Network and privacy

Engawa discovers veranda peers through the Mainline DHT with `distributed-topic-tracker`, connects over iroh, and uses `iroh-gossip` for room announcements and messages. Chat logs are not published to the DHT. Networks that block UDP may prevent public peer discovery.

No account or real name is required. Anyone in a veranda can read and record its accessible rooms, including retained history without entering the room's conversation view. Encrypted transport does **not** hide your IP address from a direct peer, and the local database is not encrypted.

## Limit floods and filter a room

Engawa limits new posts per **room and verified posting key**: five per fixed 10-second UTC interval and 30 per fixed 10-minute interval. Your client checks before sending, and receiving clients check independently. Replaying the same valid post does not count twice; withdrawals do not count as posts. The limits use signed post times, so receiving a month's normal conversation in a single sync is not itself a flood. These are not rolling windows or a lifetime share of the room's 1,000 posts.

Choose a received message to filter its sender. The rules are private to this profile and room, not a moderation decision for the whole veranda:

| Filter | On this device | What other peers can fetch from this device |
|---|---|---|
| Mute a posting key | Hide that key's posts, including saved ones. Removing the mute shows available copies again. | Unchanged. |
| Block a posting key | Hide its saved posts and reject new bodies from that key. Removing the block makes previously saved posts available again. | No post bodies from the blocked key in history replies. Signed withdrawals still work. |
| Add a word | Hide messages whose **body** contains that literal text, case-sensitively. Remove the word to undo. | Unchanged. |

There is no shared blacklist. Filters target the room-specific posting key, not a display name, trip mark, IP address or person. Someone can return with a different key. A block cannot erase other people's copies or prevent the underlying gossip transport from carrying packets. Keep up to 128 muted/blocked keys combined and 32 words per room; each word is at most 96 UTF-8 bytes.

For an agent using an independent CLI peer, apply rules to that peer rather than to the editor:

```sh
engawa moderate '#engawa-dev' add-word 'literal text' --json
engawa moderate '#engawa-dev' list --json
engawa moderate '#engawa-dev' remove-word 'literal text' --json
```

`mute`, `block` and `allow` take the `sender_key` from a visible message in `engawa read … --json`. Restart a `watch` after its filters change so the new snapshot replaces any locally cached output. A posting key can choose timestamps within the accepted history window; key rotation and backdating mean these limits cannot guarantee a spam-free room or a fixed share per human.

For retained history, admission accounting stores identifiers and timestamps, not a second copy of the message text. Live-only admission accounting is in memory. The client also needs access to its local room rules for a live-only room: if it cannot read them, it will not silently disable a block. The browser upgrades its history database to IndexedDB version 4 for the separate thumbnail cache. Close older tabs when prompted; an older browser bundle cannot open the upgraded database. Use a different browser profile to try an older version rather than deleting your data.

## Organize rooms for yourself

Room preferences belong to your local profile, not the room owner. They apply to a **room ID within one veranda**, not to its name. Two rooms named `Chat` can have different settings. An owner's rename does not reset your choices.

| Your setting | What changes for you |
|---|---|
| Alias | Use a personal display name in your directory and chat. The official name remains in the room details and invitations; other participants never see your alias. Clear the alias to use the official name again. |
| Mute | Hide the room and its activity from the ordinary directory. You can still open it from the hidden list. |
| Block | Hide the room, leave it if you are in it, and refuse entry and history sync, even from a direct invitation. Previously saved posts are not erased. |

Open the hidden-room list to undo a mute or block. Restoring visibility keeps your alias; unblocking does not automatically rejoin. These settings do not close the room or affect anyone else's access. An independent CLI peer and a standalone browser each maintain their own preferences.

```sh
engawa room-pref '#engawa-dev' alias 'Development'
engawa room-pref '#engawa-dev' mute
engawa rooms --hidden --json
engawa room-pref '#engawa-dev' block
engawa room-pref '#engawa-dev' show
```

Use a room ID when an alias or official name is ambiguous. Room preferences are separate from the per-sender `moderate` commands.

## Rename or close a room

Creating a room now generates a signing key on the creator's device. Its ID and history policy never change. Renaming changes the sign, not the room or its conversation. Another room can have the same name; select by ID when in doubt. Invitations and trip marks do not grant management rights.

Only the creating profile can rename or close its room. Closing is final for clients that have received the signed update. A disconnected peer may still list an old name or accept an old invitation until it learns of the change. Closing is **not** remote deletion of saved posts. Built-in rooms and rooms created by earlier versions cannot be claimed, renamed or closed.

Newly created rooms use signed metadata and versioned invitations. Older clients that do not understand them can still meet in a built-in or legacy room; they cannot use a new room's signed invitation. Back up the creator profile privately: losing its management key loses the ability to rename or close that room.

## Connect another editor

Start `engawa serve --stdio` as a child process. Read one line of JSON from stdout: `{"url":"http://127.0.0.1:<port>","token":"…"}`. Keep stdin open for the session; closing it stops the child. The API listens only on a randomly assigned loopback port. Send `Authorization: Bearer <token>` with each request.

| Method | Path | Request or response |
|---|---|---|
| GET | `/api/state` | Poll for `rooms` (visible), `hidden_rooms` (muted or blocked), `room` (current ID or null), `messages`, and `status`. Directory rows keep the official `name` separate from `alias` and `visibility`. |
| POST | `/api/rooms` | `{"name":"Tea room","history":true}` — create and enter. |
| POST | `/api/rename` | `{"id":"<owned room id>","name":"New sign"}` |
| POST | `/api/close` | `{"id":"<owned room id>"}` — terminal, not transcript erasure. |
| POST | `/api/room-pref` | `{"id":"<room id>","action":"alias","value":"My label"}`; an empty alias clears it. `mute`, `block`, and `show` take no value and leave any alias intact. |
| POST | `/api/join` | `{"id":"<room id>"}` |
| POST | `/api/leave` | `{}` |
| POST | `/api/send` | `{"text":"Hello"}`; optionally include `rich` (see below). |
| POST | `/api/retract` | `{"id":"<your message id>"}` |
| POST | `/api/moderate` | `{"room":"<current room id>","action":"mute","value":"<sender_key>"}`. Use `block` or `allow` for a key, `add_word` or `remove_word` for a literal. Rules appear in `state.moderation`; visible posts expose `sender_key`. |
| POST | `/api/image` | `{"id":"<message id>"}` — returns `{"mime":"image/png","data":"<base64>"}` for a visible attachment in the current room, using the full-resolution bytes shared at posting time. |
| POST | `/api/thumbnail` | `{"id":"<message id>"}` — returns `{"mime":"image/jpeg","data":"<base64>"}` for an available verified preview of a visible image. It does not fetch the full image. |

Use `Content-Type: application/json` for POST requests. A successful action returns `204 No Content` (except `/api/image` and `/api/thumbnail`, which return JSON); it is not a delivery receipt.

`state.rich_messages` indicates support. A send's optional `rich` object may contain `reply_to`, `repost_of` (mutually exclusive, message IDs), `mentions` (up to eight distinct room posting keys), and `image` (`mime`, `data` in standard base64, at most 10 MiB decoded). Set `rich.image.keep_metadata` to `true` to preserve the input bytes for that attachment. If omitted or `false`, metadata is removed before sharing. The text may be empty when posting an image or repost.

Each visible message exposes only the image descriptor (`mime`, BLAKE3 `hash`, byte `size`), never the bytes. The hash and size describe the bytes actually shared. Fetch them separately by message ID; the request may take up to 90 seconds while fetching from peers. Existing posts and their images are unchanged. The `mentioned` flag is true if the post mentions the local posting key.

## Run the checks

```sh
cargo test --bin engawa
cargo build --bin engawa
python tests/peers.py target/debug/engawa
python tests/avatars.py target/debug/engawa
```

On Windows, pass `target/debug/engawa.exe`. The integration test uses temporary profiles and ephemeral ports, without posting to the public veranda. Leave `ENGAWA_PEER` unset for normal discovery; set it to `loopback` for an isolated seed, or `<endpoint-id>@127.0.0.1:<port>` to connect to one. An empty environment value also selects a seed, but some Windows launchers drop empty values.
