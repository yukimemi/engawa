# README demo recording

`assets/engawa-web-demo.gif` is recorded from the dashboard built into the `engawa` binary: the page that `engawa web` serves on loopback, not the standalone browser client. `capture.py` re-records it from your checkout.

## Requirements

- An `engawa` binary built from this checkout (`cargo build`)
- [uv](https://docs.astral.sh/uv/). It installs the pinned Playwright version from the script's inline metadata.
- `ffmpeg` on `PATH`
- Playwright WebKit, one-time: `uv run --with playwright==1.65.2 playwright install webkit`

## Record

```sh
cargo build
uv run scripts/demo/capture.py target/debug/engawa      # target\debug\engawa.exe on Windows
```

This overwrites `assets/engawa-web-demo.gif`. Pass `--out <file>` to write somewhere else, or `--width <px>` to scale the GIF down. A run takes about a minute and prints the file size and duration.

## GitHub Actions

[Record dashboard demo](../../.github/workflows/demo.yml) records on relevant pushes to `main`, on pull requests changing the recorder or workflow, and on manual dispatch. Successful runs upload the verified `engawa-web-demo-<attempt>` artifact.

Only runs on `main` can publish. If the GIF changed and `KATA_APPLY_TOKEN` is configured, the workflow opens or updates a PR with the GIF and its source commit, run URL and checksum. Review and merge the PR to update the README image; auto-merge is not enabled.

## What the script does

1. Creates a temporary directory and a fresh private veranda in it with `engawa veranda new --out`.
2. Starts three synthetic peers (Mika, Ren and Aoi), each with its own config and data directory, using `--veranda private` and `serve --stdio`. `serve --stdio` returns the same router and dashboard as `engawa web`. The difference is that it prints the URL and session token to the script instead of opening a browser.
3. Seeds the conversation through the peers' local APIs. Mika opens `#Rust` with history and Ren opens `#Coffee break` without history. Aoi reads `#Rust` once and then leaves it.
4. Loads Aoi's dashboard in a headless, ephemeral Playwright WebKit context and records the viewport. In the recording, Aoi browses the rooms, enters `#Rust`, reads, types and sends a message, and gets Mika's reply. Then Aoi leaves, so the GIF loops back to the room list.
5. Converts the recording to an optimized looping GIF with ffmpeg (palette generation, duplicate frames dropped), then runs `gifsicle -O3 --lossy=40` over it when `gifsicle` is on `PATH` (optional).
6. Stops the peers and deletes the temporary directory, which removes the veranda key, profiles and raw video.

The pointer circle is drawn by the script so that clicks are visible, and a one-line CSS override hides the header status line (a long throwaway peer address) in the recording only. All clicks, typing and scrolling are real Playwright input events on the otherwise unmodified dashboard.

## Isolation and privacy

- **Loopback only.** Each peer runs with `ENGAWA_PEER` set: `loopback` for the seed (Mika), and the seed's `<endpoint-id>@127.0.0.1:<port>` address for the others. iroh binds only to `127.0.0.1`, with no DHT discovery, relay, port mapping or public veranda. `ENGAWA_INVITE_RELAY` is removed from the environment. The header status, which would show Aoi's throwaway `local peer <endpoint-id>@127.0.0.1:<port>`, is hidden in the recording.
- **No updates.** `ENGAWA_NO_AUTOUPDATE=1` is set and each config has `auto_update = false`.
- **No real data.** Fresh profiles, a fresh veranda key and synthetic handles. Your own config and data directory are never read, because `ENGAWA_CONFIG`, `ENGAWA_DATA_DIR`, `ENGAWA_LANGUAGE` and `ENGAWA_INVITE_BASE` are removed from the environment and every peer gets an explicit `--config` and `--data-dir`.
- **No browser profile.** The script uses Playwright's bundled WebKit in a new, in-memory context. It never launches or reuses Chrome or Chromium, so no personal browser profile is involved and no fresh Chrome profile is created. On Linux, the same command runs headless as well.
- **No credentials in the output.** Only the viewport is recorded, so there is no address bar. The dashboard drops `#token=` from the address on load, and the script fails if it remains. The display-settings dialog and invitation sections are never opened. Loopback mode has no relay invitation link to show anyway. Before closing the page, the script checks that neither the session token nor the veranda key appears in the page's URL, markup or form values. After encoding, it checks that the GIF bytes contain no token, no veranda key and no temporary path, and deletes the output if any of them is found. The token and key are never printed or written outside the temporary directory.
