# /// script
# requires-python = ">=3.11"
# dependencies = ["playwright==1.65.2"]
# ///
"""Record the README demo GIF from the dashboard that `engawa web` serves.

Usage: uv run scripts/demo/capture.py <engawa executable> [--out assets/engawa-web-demo.gif]

Everything runs in a throwaway directory: a fresh private veranda, three synthetic
loopback-only peers and an ephemeral Playwright WebKit context. No browser profile,
public peer, relay or update check is involved. See scripts/demo/README.md.
"""
import argparse
import asyncio
import json
import os
import shutil
import subprocess
import tempfile
import time
from pathlib import Path
from urllib.request import ProxyHandler, Request, build_opener

from playwright.async_api import async_playwright, expect

VIEWPORT = {"width": 1100, "height": 860}
FPS = 10
TYPE_DELAY_MS = 35
HTTP = build_opener(ProxyHandler({}))

# Drawn by this script so clicks are visible in the recording; it never handles events.
CURSOR = """
addEventListener('DOMContentLoaded', () => {
  const dot = document.createElement('div');
  dot.setAttribute('aria-hidden', 'true');
  dot.style.cssText = 'position:fixed;left:-13px;top:-13px;width:26px;height:26px;border-radius:50%;'
    + 'background:rgb(49 93 70 / .28);border:2px solid #315d46;pointer-events:none;z-index:2147483647;'
    + 'transform:translate(-200px,-200px)';
  document.body.append(dot);
  const at = e => { dot.style.transform = `translate(${e.clientX}px,${e.clientY}px)`; };
  addEventListener('mousemove', at, true);
  addEventListener('mousedown', () => { dot.style.background = 'rgb(49 93 70 / .65)'; }, true);
  addEventListener('mouseup', () => { dot.style.background = 'rgb(49 93 70 / .28)'; }, true);
});
"""


# Capture-only polish: the detailed status contains a long local peer address.
HIDE_STATUS = """
addEventListener('DOMContentLoaded', () => document.head.append(
  Object.assign(document.createElement('style'), {textContent: '#status { visibility: hidden }'})));
"""


class Peer:
    """`engawa serve --stdio`: the same router and dashboard as `engawa web`, minus opening a browser."""

    def __init__(self, binary, root, name, veranda, env, seed):
        directory = root / name.lower()
        directory.mkdir()
        config = directory / "config.toml"
        config.write_text(
            f'auto_update = false\nlanguage = "en"\n\n{veranda}\n[identity]\nname = "{name}"\n',
            encoding="utf-8",
        )
        self.proc = subprocess.Popen(
            [binary, "--veranda", "private", "--config", config, "--data-dir", directory / "data", "serve", "--stdio"],
            env={**env, "ENGAWA_PEER": seed},
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
        )
        info = json.loads(self.proc.stdout.readline())
        self.url, self.token = info["url"], info["token"]

    def __call__(self, op="state", data=None):
        body = None if data is None else json.dumps(data).encode()
        headers = {"Content-Type": "application/json", "Authorization": "Bearer " + self.token}
        with HTTP.open(Request(f"{self.url}/api/{op}", body, headers), timeout=5) as res:
            return json.load(res) if data is None else None

    def close(self):
        self.proc.stdin.close()
        try:
            self.proc.wait(timeout=8)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait()
        self.proc.stdout.close()


def until(check, description, timeout=45):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if result := check():
            return result
        time.sleep(0.15)
    raise TimeoutError(f"timed out waiting for {description}")


def received(peer, text):
    return any(m["text"] == text for m in peer()["messages"])


def isolated_env():
    env = dict(os.environ, ENGAWA_NO_AUTOUPDATE="1")
    for name in ("ENGAWA_INVITE_RELAY", "ENGAWA_LANGUAGE", "ENGAWA_CONFIG", "ENGAWA_DATA_DIR", "ENGAWA_INVITE_BASE"):
        env.pop(name, None)
    return env


def enter(peer, room, text, name, attempts=4):
    """Join and wait for history; rejoin when the loopback mesh missed the first sync."""
    for attempt in range(1, attempts + 1):
        peer("join", {"id": room})
        try:
            return until(lambda: received(peer, text), f"history sync to {name}", timeout=10)
        except TimeoutError:
            if attempt == attempts:
                raise
            peer("leave", {})
            time.sleep(1)


def seed_rooms(mika, ren, aoi):
    mika("rooms", {"name": "Rust", "history": True})
    rust = mika()["room"]
    opener = "Morning! Is anyone else trying let chains in edition 2024?"
    mika("send", {"text": opener})
    # Aoi was in #Rust earlier, so the conversation is already on this profile when the recording enters.
    for peer, name in ((ren, "Ren"), (aoi, "Aoi")):
        until(lambda: any(r["id"] == rust for r in peer()["rooms"]), f"Rust room on {name}'s dashboard")
        enter(peer, rust, opener, name)
    answer = "Yes, they flattened half of my nested if-lets."
    ren("send", {"text": answer})
    until(lambda: received(mika, answer) and received(aoi, answer), "Ren's message")
    closing = "Same here. I'm porting the config loader to them today."
    mika("send", {"text": closing})
    until(lambda: received(ren, closing) and received(aoi, closing), "Mika's reply")
    aoi("leave", {})
    ren("rooms", {"name": "Coffee break", "history": False})
    coffee = ren()["room"]
    until(lambda: {rust, coffee} <= {r["id"] for r in aoi()["rooms"]}, "both rooms on Aoi's dashboard")


class Stage:
    """Moves a visible pointer and scrolls with real input events, at a pace a viewer can follow."""

    def __init__(self, page):
        self.page = page
        self.home = (VIEWPORT["width"] * 0.66, VIEWPORT["height"] * 0.72)
        self.cursor = self.home

    async def glide(self, locator):
        await locator.scroll_into_view_if_needed()
        box = await locator.bounding_box()
        await self.glide_to(box["x"] + min(box["width"] / 2, 120), box["y"] + box["height"] / 2)

    async def glide_to(self, x, y, steps=11):
        (x0, y0) = self.cursor
        for i in range(1, steps + 1):
            t = i / steps
            t = t * t * (3 - 2 * t)
            await self.page.mouse.move(x0 + (x - x0) * t, y0 + (y - y0) * t)
            await asyncio.sleep(0.02)
        self.cursor = (x, y)

    async def scroll(self, to_bottom, steps=12):
        messages = self.page.locator("#messages")
        await self.glide(messages)
        script = "el => el.scrollHeight - el.clientHeight - el.scrollTop" if to_bottom else "el => -el.scrollTop"
        distance = await messages.evaluate(script)
        for _ in range(steps):
            await self.page.mouse.wheel(0, distance / steps)
            await asyncio.sleep(0.03)


async def scenario(stage, mika, rust, coffee):
    page = stage.page
    await asyncio.sleep(1.0)
    await stage.glide(coffee)
    await asyncio.sleep(0.6)
    await stage.glide(rust)
    await asyncio.sleep(0.5)
    await rust.click()
    await expect(page.locator("#room-name")).to_have_text("#Rust")
    await expect(page.locator("#messages li")).to_have_count(3)
    menu = page.locator("#messages .rich-actions").first
    await expect(menu.locator("summary")).to_be_visible()
    await expect(menu.locator(".rich-menu")).to_be_hidden()
    await asyncio.sleep(0.7)
    await stage.scroll(to_bottom=True)
    await asyncio.sleep(2.0)
    draft = page.locator("#draft")
    await stage.glide(draft)
    await draft.click()
    mine = "Count me in. Happy to review the loader PR later."
    await draft.press_sequentially(mine, delay=TYPE_DELAY_MS)
    await asyncio.sleep(0.4)
    send = page.locator("#send")
    await stage.glide(send)
    await send.click()
    await expect(page.locator("#messages li").last).to_contain_text(mine)
    await asyncio.to_thread(until, lambda: received(mika, mine), "Aoi's message at Mika")
    await asyncio.sleep(0.3)
    reply = "Thanks, Aoi! I'll ping you as soon as it's up."
    await asyncio.to_thread(mika, "send", {"text": reply})
    await expect(page.locator("#messages li").last).to_contain_text(reply, timeout=30000)
    await asyncio.sleep(2.2)
    await stage.scroll(to_bottom=False)
    await asyncio.sleep(0.3)
    back = page.locator("#back-to-lobby")
    await stage.glide(back)
    await back.click()
    await expect(page.locator("#chat")).to_be_hidden()
    await expect(page.locator("#directory")).to_be_visible()
    await expect(page.locator("#room-prompt")).to_be_visible()
    await stage.glide_to(*stage.home)
    await asyncio.sleep(0.8)


async def capture(aoi, mika, videos, secrets):
    """Return the recorded video and the span of it that shows the scenario."""
    async with async_playwright() as pw:
        # An ephemeral WebKit context: no Chrome or Chromium profile is created or reused.
        browser = await pw.webkit.launch()
        context = await browser.new_context(
            viewport=VIEWPORT, device_scale_factor=1, color_scheme="light", locale="en-US",
            record_video_dir=videos, record_video_size=VIEWPORT,
        )
        await context.add_init_script(CURSOR)
        await context.add_init_script(HIDE_STATUS)
        page = await context.new_page()
        opened = time.monotonic()
        await page.goto(f"{aoi.url}/#token={aoi.token}")
        rooms = page.locator("#rooms button[data-room-id]")
        rust, coffee = rooms.filter(has_text="#Rust"), rooms.filter(has_text="#Coffee break")
        await expect(page.locator("#room-prompt")).to_be_visible(timeout=30000)
        await expect(rust).to_be_enabled(timeout=30000)
        await expect(coffee).to_be_enabled(timeout=30000)
        if "token" in page.url:
            raise SystemExit("the dashboard kept its session credential in the address")
        stage = Stage(page)
        await page.mouse.move(*stage.home)
        await asyncio.sleep(0.5)
        start = time.monotonic()
        await scenario(stage, mika, rust, coffee)
        span = (start - opened, time.monotonic() - start)
        rendered = await page.evaluate(
            "() => [location.href, document.documentElement.outerHTML,"
            " ...Array.from(document.querySelectorAll('input, textarea'), e => e.value)].join('\\n')"
        )
        await context.close()
        video = Path(await page.video.path())
        await browser.close()
    if any(secret in rendered for secret in secrets):
        raise SystemExit("a session credential or veranda key reached the page; discarding the capture")
    return video, span


def encode(video, span, out, width):
    scale = "" if width == VIEWPORT["width"] else f"scale={width}:-1:flags=lanczos,"
    # mpdecimate drops frames identical to the previous one, so holds cost one frame each.
    graph = (
        f"fps={FPS},mpdecimate,{scale}split[a][b];[a]palettegen=max_colors=128:stats_mode=full[p];"
        "[b][p]paletteuse=dither=none:diff_mode=rectangle"
    )
    out.parent.mkdir(parents=True, exist_ok=True)
    subprocess.run(
        ["ffmpeg", "-v", "error", "-y", "-ss", f"{span[0]:.2f}", "-t", f"{span[1]:.2f}", "-i", video,
         "-filter_complex", graph, "-fps_mode", "vfr", "-loop", "0", out],
        check=True,
    )
    if gifsicle := shutil.which("gifsicle"):
        subprocess.run([gifsicle, "-O3", "--lossy=40", "-b", str(out)], check=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("engawa", type=Path, help="engawa executable built from this checkout")
    parser.add_argument("--out", type=Path, default=Path("assets/engawa-web-demo.gif"))
    parser.add_argument("--width", type=int, default=VIEWPORT["width"], help="GIF width in pixels")
    args = parser.parse_args()
    if not shutil.which("ffmpeg"):
        raise SystemExit("ffmpeg is required on PATH")
    binary = args.engawa.resolve()
    with tempfile.TemporaryDirectory(prefix="engawa-demo-", ignore_cleanup_errors=True) as tmp:
        root = Path(tmp)
        env = isolated_env()
        subprocess.run([binary, "veranda", "new", "Weekend makers", "--out", root / "veranda.toml"],
                       env=env, check=True, stderr=subprocess.DEVNULL)
        veranda = (root / "veranda.toml").read_text(encoding="utf-8")
        key = next(line.split('"')[1] for line in veranda.splitlines() if line.startswith("key"))
        peers = []
        try:
            mika = Peer(binary, root, "Mika", veranda, env, seed="loopback")
            peers.append(mika)
            prefix = "local peer "
            addr = until(lambda: (s := mika()["status"]).startswith(prefix) and s[len(prefix):], "seed address")
            ren = Peer(binary, root, "Ren", veranda, env, seed=addr)
            peers.append(ren)
            aoi = Peer(binary, root, "Aoi", veranda, env, seed=addr)
            peers.append(aoi)
            seed_rooms(mika, ren, aoi)
            video, span = asyncio.run(capture(aoi, mika, root / "video", [aoi.token, key]))
        finally:
            for peer in reversed(peers):
                peer.close()
        encode(video, span, args.out, args.width)
        gif = args.out.read_bytes()
        if any(s.encode() in gif for s in [key, *(p.token for p in peers), tmp]):
            args.out.unlink()
            raise SystemExit("secret material found in the GIF bytes; output removed")
    print(f"wrote {args.out} ({len(gif) / 1e6:.2f} MB, {span[1]:.1f} s)")


if __name__ == "__main__":
    main()
