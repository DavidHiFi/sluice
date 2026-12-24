# VERSION: 1.0
# Shared by the repack plugins, which search a whole-site list instead of a search page.
# The app downloads the lists in the background and says where they are in SLUICE_LIST_DIR.

import json
import os
import re
import tempfile
from datetime import datetime, timezone
from urllib.parse import unquote

from novaprinter import prettyPrinter

ALIASES = {'gta': 'grand theft auto', 'cod': 'call of duty', 'rdr': 'red dead redemption',
           'botw': 'breath of the wild', 'totk': 'tears of the kingdom', 'ff': 'final fantasy',
           're': 'resident evil', 'ac': "assassin's creed", 'nfs': 'need for speed', 'gow': 'god of war'}
ROMAN = {'1': 'i', '2': 'ii', '3': 'iii', '4': 'iv', '5': 'v', '6': 'vi', '7': 'vii', '8': 'viii',
         '9': 'ix', '10': 'x', '11': 'xi', '12': 'xii', '13': 'xiii', '14': 'xiv', '15': 'xv', '16': 'xvi'}
UNROMAN = {v: k for k, v in ROMAN.items()}


def load(name):
    """The site's list of downloads, or None when it has not been fetched yet."""
    places = [os.path.join(tempfile.gettempdir(), f'qbt-{name}.json')]
    if os.environ.get('SLUICE_LIST_DIR'):
        places.insert(0, os.path.join(os.environ['SLUICE_LIST_DIR'], f'{name}.json'))
    for place in places:
        try:
            with open(place, encoding='utf-8') as f:
                return json.load(f)['downloads']
        except (OSError, ValueError, KeyError):
            pass
    return None


def not_ready(site):
    return RuntimeError(f'The {site} list is still being fetched. Search again in a couple of minutes. '
                        'It needs FlareSolverr, set in Settings, Search.')


def parse_date(value):
    # Some entries carry 'N/A' or other odd dates.
    for fmt in ('%Y-%m-%dT%H:%M:%S.%fZ', '%Y-%m-%dT%H:%M:%SZ', '%Y-%m-%dT%H:%M:%S', '%Y-%m-%d'):
        try:
            return int(datetime.strptime(str(value), fmt).replace(tzinfo=timezone.utc).timestamp())
        except (TypeError, ValueError):
            pass
    return -1


def _words(text):
    return re.sub(r'[^a-z0-9]+', ' ', text.lower().replace("'", '').replace('\u2019', '')).split()


def title_matches(title, what):
    """Every search word must match a word in the title. Short names (gta) and
    numbers (6 = VI) are understood both ways."""
    title = re.sub(r'\bv?\d+(?:\.\d+)+\S*|\bbuild\s*\d+|\bmulti\d+|\(from [^)]*\)', ' ', title, flags=re.I)
    joined = ' ' + ' '.join(_words(title)) + ' '
    for term in _words(what):
        options = {term}
        if term in ALIASES:
            options.add(' '.join(_words(ALIASES[term])))
        if term in ROMAN:
            options.add(ROMAN[term])
        if term in UNROMAN:
            options.add(UNROMAN[term])
        if not any((' ' + o + ' ') in joined or (len(o) > 3 and ' ' + o in joined) for o in options):
            return False
    return True


def rows_for(downloads, what, site_url):
    rows = []
    for entry in downloads or []:
        title = unquote(entry.get('title') or '')
        if entry.get('uris') and title_matches(title, what):
            rows.append({'link': entry['uris'][0], 'name': title,
                         'size': str(entry.get('fileSize') or -1).strip(),
                         'seeds': '-1', 'leech': '-1', 'engine_url': site_url, 'desc_link': '-1',
                         'pub_date': parse_date(entry.get('uploadDate'))})
    return rows


def show(rows):
    # Real seed and leech numbers from a quick tracker check; any failure leaves -1.
    try:
        import tracker_scrape
        tracker_scrape.fill_counts(rows)
    except Exception:
        pass
    for row in rows:
        prettyPrinter(row)
