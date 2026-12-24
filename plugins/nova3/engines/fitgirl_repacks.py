# VERSION: 1.4
# AUTHORS: Bioux

import html
import json
import re
from urllib.parse import quote, unquote

import sitelists
from helpers import retrieve_url


class fitgirl_repacks(object):
    url = 'https://fitgirl-repacks.site/'
    name = 'FitGirl Repacks'
    supported_categories = {'all': '', 'games': ''}

    def search(self, what, cat='all'):
        what = unquote(what)
        rows = self.from_site(what)
        seen = {self.info_hash(r['link']) for r in rows}
        # The list adds older repacks the site's search leaves out.
        for row in sitelists.rows_for(sitelists.load('fitgirl'), what, self.url):
            if self.info_hash(row['link']) not in seen:
                rows.append(row)
        sitelists.show(rows)

    @staticmethod
    def info_hash(link):
        m = re.search(r'btih:(\w+)', link, re.I)
        return m.group(1).lower() if m else link

    def from_site(self, what):
        # The site's search does not know short names, so "gta 5" is asked for in full.
        words = [sitelists.ALIASES.get(w, w) for w in what.lower().split()]
        ask = f'{self.url}wp-json/wp/v2/posts?per_page=50&search={quote(" ".join(words))}'
        try:
            posts = json.loads(retrieve_url(ask, unescape_html_entities=False))
        except ValueError:
            return []
        rows = []
        for post in posts if isinstance(posts, list) else []:
            body = html.unescape(post['content']['rendered'])
            title = html.unescape(post['title']['rendered'])
            magnet = re.search(r'"(magnet:\?[^"]+)"', body)
            # Digest posts list many games and have no download of their own.
            if not magnet or not sitelists.title_matches(title, what):
                continue
            size = re.search(r'Repack Size.*?([\d.,]+)\s*(?:/[^<]*?)?([KMGT]B)', body, re.S | re.I)
            rows.append({'link': magnet.group(1), 'name': title,
                         'size': f'{size.group(1).replace(",", ".")} {size.group(2)}' if size else '-1',
                         'seeds': '-1', 'leech': '-1', 'engine_url': self.url,
                         'desc_link': post.get('link') or '-1',
                         'pub_date': sitelists.parse_date(post.get('date_gmt'))})
        return rows
