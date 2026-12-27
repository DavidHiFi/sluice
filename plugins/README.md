# Search credits

Sluice uses [qBittorrent's Nova search framework](https://github.com/qbittorrent/qBittorrent/tree/master/src/searchengine/nova3) and the [community plugin format](https://github.com/qbittorrent/search-plugins). You do not need to install qBittorrent.

Fabien Devaux, Christophe Dumez, Vladimir Golovnev and contributors wrote the framework. [PySocks](https://github.com/Anorov/PySocks) by Dan-Haim handles proxies. Their notices stay with the scripts. Sluice adds tracker and site list helpers.

[Set up Prowlarr or Jackett](../docs/setup.md#search-with-prowlarr) to use your own indexers without Python. For other sources, install Python 3 and choose the plugins you trust. Plugins run code on your computer.

## Included in the installer

Each link opens the source and its licence notice. The [GPL text](nova3/COPYING-GPL-3.0.txt) ships alongside the scripts. Each plugin runs separately from Sluice and keeps its own licence.

| Plugin | Authors and contributors | Terms |
|---|---|---|
| [ACG.RIP](nova3/engines/acgrip.py) | nishizhen and Yun | GPL-3.0 or later |
| [Anime Tosho](nova3/engines/animetosho.py) | ALAA_BRAHIM and phlexis96 | GPL-3.0 or later |
| [Bitsearch](nova3/engines/bitsearch.py) | BurningMop | MIT |
| [Mikanani](nova3/engines/mikanani.py) | Yun | GPL-3.0 or later |
| [Nyaa](nova3/engines/nyaasi.py) | Joost Bremmer | GPL-3.0 or later |
| [Pirate Bay](nova3/engines/piratebay.py) | Fabien Devaux, Christophe Dumez, Arthur and Diego de las Heras | BSD |
| [Torrents.csv](nova3/engines/torrentscsv.py) | Dessalines | BSD |
| [Tsukihime](nova3/engines/tsukihime.py) | dominc8 | MIT |

## Other source files

The [engine folder](nova3/engines) includes earlier community contributions. These scripts lack clear redistribution terms in their headers, so new installers leave them out. Existing user plugins stay in place. The bundled app reads Prowlarr and Jackett settings directly.

| Engine script | Credit in source |
|---|---|
| academictorrents | LightDestory and achernet |
| dmhy | No author in header |
| dodi_repacks and fitgirl_repacks | Bioux |
| internetarchive | OyunErbabi |
| jackett | Diego de las Heras with ukharley, hannsen and Alexander Georgievskiy |
| limetorrents | Lima66 and Diego de las Heras |
| nekobt | tolotp |
| onlinefix | caiocinel and Bioux1 |
| pirateiro and torrentdownload | LightDestory and YoWhatupGee |
| prowlarr | anon0mis, based on the Jackett plugin above |
| rutor | imDMG |
| sktorrent | Header links to Ashalda |
| snowfl | Header links to ChocoTonic/snowfl |
| subsplease | PlutoMonkey |
| yts | Lyra Aranha |
