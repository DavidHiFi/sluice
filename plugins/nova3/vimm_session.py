# Vimm's Lair session helper for Seamless Download Manager's Vimm search plugin.
#
# Vimm's game pages sit behind a Cloudflare check. This opens vimm.net once in a
# hidden browser (patchright), waits for the check to pass, and saves the cookies
# and browser identity to session.json in the folder given as the first
# argument (default: beside this file). The plugin then reuses
# them for plain web requests. Exit 0 = passed, 1 = did not pass, 2 = no browser.
#
# Run with a Python that has patchright installed (the plugin's helper_python).
# Usage: vimm_session.py <folder for session.json> [game page url]

import json
import os
import sys
import time

HERE = sys.argv[1] if len(sys.argv) > 1 else os.path.dirname(os.path.abspath(__file__))
SESSION_FILE = os.path.join(HERE, 'session.json')
PROFILE = os.path.join(HERE, 'browser-profile')
LOG_FILE = os.path.join(HERE, 'plugin.log')
# Any game page: these carry the check, the list pages do not.
URL = sys.argv[2] if len(sys.argv) > 2 else 'https://vimm.net/vault/40457'


def log(msg):
    try:
        with open(LOG_FILE, 'a', encoding='utf-8') as f:
            f.write(time.strftime('%Y-%m-%d %H:%M:%S ') + 'session: ' + msg + '\n')
    except OSError:
        pass


def passed(page):
    try:
        body = page.content()
    except Exception:  # noqa: BLE001 - page may be mid-navigation
        return False
    return 'name="mediaId"' in body or 'allMedia' in body


def click_check(page):
    """Tick the check box inside the hidden page (not the real mouse). 1 if clicked."""
    for frame in page.frames:
        if 'challenges.cloudflare.com' not in (frame.url or ''):
            continue
        for sel in ('input[type=checkbox]', 'label', 'body'):
            try:
                frame.locator(sel).first.click(timeout=2000)
                return 1
            except Exception:  # noqa: BLE001 - widget still drawing
                continue
    return 0


def flaresolverr_url():
    url = os.environ.get('SDM_FLARESOLVERR_URL', '')
    if not url:
        try:
            app = os.path.join(os.environ.get('LOCALAPPDATA', ''), 'SeamlessDownloadManager', 'settings.json')
            with open(app, encoding='utf-8') as f:
                url = (json.load(f).get('search') or {}).get('flaresolverr_url') or ''
        except (OSError, ValueError):
            url = ''
    url = url.strip().rstrip('/')
    if url and not url.endswith('/v1'):
        url += '/v1'
    return url


def save(cookie, ua, how):
    data = {'cookie': cookie, 'user_agent': ua, 'saved': int(time.time()), 'via': how}
    tmp = SESSION_FILE + '.tmp'
    with open(tmp, 'w', encoding='utf-8') as f:
        json.dump(data, f)
    os.replace(tmp, SESSION_FILE)


def via_flaresolverr():
    """Ask FlareSolverr (when set up) to clear the check. True when it did."""
    import urllib.request
    url = flaresolverr_url()
    if not url:
        return False
    body = json.dumps({'cmd': 'request.get', 'url': URL, 'maxTimeout': 60000}).encode()
    try:
        req = urllib.request.Request(url, data=body, headers={'Content-Type': 'application/json'})
        with urllib.request.urlopen(req, timeout=90) as r:
            sol = json.load(r).get('solution') or {}
    except Exception as e:  # noqa: BLE001 - not running or refused: use the browser instead
        log(f'FlareSolverr not usable: {e}')
        return False
    page = sol.get('response') or ''
    if 'name="mediaId"' not in page and 'allMedia' not in page:
        log('FlareSolverr did not get past the check')
        return False
    cookies = sol.get('cookies') or []
    save('; '.join(f"{c['name']}={c['value']}" for c in cookies), sol.get('userAgent') or '', 'flaresolverr')
    log(f'passed with FlareSolverr, {len(cookies)} cookies saved')
    return True


def main():
    if via_flaresolverr():
        return 0
    try:
        from patchright.sync_api import sync_playwright
    except ImportError:
        log('patchright is not installed for this Python')
        return 2
    os.makedirs(PROFILE, exist_ok=True)
    with sync_playwright() as p:
        context = None
        for channel in ('chrome', 'msedge', 'chromium', None):
            try:
                kw = {'channel': channel} if channel else {}
                context = p.chromium.launch_persistent_context(
                    PROFILE, headless=True, no_viewport=True, **kw)
                break
            except Exception as e:  # noqa: BLE001 - try the next browser
                log(f'could not start {channel or "chromium"}: {str(e).splitlines()[0]}')
        if context is None:
            return 2
        try:
            page = context.pages[0] if context.pages else context.new_page()
            page.goto('https://vimm.net/vault/', wait_until='domcontentloaded', timeout=45000)
            page.goto(URL, wait_until='domcontentloaded', timeout=45000, referer='https://vimm.net/vault/')
            deadline = time.time() + 60
            clicked = 0
            while time.time() < deadline and not passed(page):
                page.wait_for_timeout(1500)
                clicked += click_check(page)
            if not passed(page):
                log(f'the check did not pass in 60 seconds ({clicked} clicks, frames: {[f.url[:60] for f in page.frames]})')
                return 1
            cookies = context.cookies('https://vimm.net')
            ua = page.evaluate('navigator.userAgent')
            save('; '.join(f"{c['name']}={c['value']}" for c in cookies), ua, 'browser')
            log(f'passed, {len(cookies)} cookies saved, {clicked} clicks')
            return 0
        finally:
            context.close()


if __name__ == '__main__':
    sys.exit(main())
