# VERSION: 1.1
# AUTHORS: caiocinel, Bioux1

from urllib.parse import unquote

import sitelists


class onlinefix(object):
    url = 'https://online-fix.me/'
    name = 'Online-Fix'
    supported_categories = {'all': '', 'games': ''}

    def search(self, what, cat='all'):
        downloads = sitelists.load('onlinefix')
        if downloads is None:
            raise sitelists.not_ready(self.name)
        sitelists.show(sitelists.rows_for(downloads, unquote(what), self.url))
