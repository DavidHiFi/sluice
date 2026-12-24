# VERSION: 1.4
# AUTHORS: Bioux

from urllib.parse import unquote

import sitelists


class dodi_repacks(object):
    url = 'https://dodi-repacks.site/'
    name = 'DODI Repacks'
    supported_categories = {'all': '', 'games': ''}

    def search(self, what, cat='all'):
        downloads = sitelists.load('dodi')
        if downloads is None:
            raise sitelists.not_ready(self.name)
        sitelists.show(sitelists.rows_for(downloads, unquote(what), self.url))
