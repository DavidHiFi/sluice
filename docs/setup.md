# Set up Sluice on Windows

Open Sluice from Start or the tray. For a web link, choose **All downloads > Add link**, paste the link, check **Save to** and choose **Download now**. You can skip every extra below.

[Browser](#connect-your-browser) · [Torrents](#add-a-torrent) · [Prowlarr](#search-with-prowlarr) · [Jackett](#use-jackett-instead) · [Soulseek](#use-soulseek-alongside-sluice) · [Video](#save-a-video) · [Updates](#choose-an-update-channel)

## Connect your browser

1. Leave **Connect my browsers** on in the Sluice installer.
2. Get `extension-chromium.zip` from the [same release](https://github.com/DavidHiFi/sluice/releases). Extract it to a folder you can keep.
3. Open `chrome://extensions` in Chrome or `edge://extensions` in Edge. Turn on **Developer mode**.
4. Choose **Load unpacked** and select the folder containing `manifest.json`.
5. Open the extension's settings. Under **Connection**, leave **Port** and **Key** blank. Choose **Test** and look for **Connected**.

By default the extension sends cookies and sign-in details for the download to Sluice on this PC. To turn that off, open the extension settings and untick **Privacy > Send cookies and sign-in details with downloads**. Some private links may then stop working.

Right-click a file link and choose **Download with Sluice**. For manual use only, turn off **Catch downloads** in the extension. If the test fails, open Sluice, check **Settings > Browser & Look > Browser link** and try again.

**Firefox and Zen.** The `sluice.xpi` add-on is unsigned. Standard Firefox blocks permanent installation. For a temporary test in Firefox, open `about:debugging#/runtime/this-firefox`, select **Load Temporary Add-on** and choose the XPI. It goes away on restart. If your browser blocks it, copy the file link into Sluice.

## Add a torrent

1. Try an [Ubuntu torrent](https://ubuntu.com/download/alternative-downloads) or another file you have permission to share.
2. Open **All torrents > Add torrent file** and select the `.torrent` file. For a magnet link, choose **Add magnet** and paste it instead.
3. Check the folder and choose **Download now**. Select the torrent and open **Peers** to see who's connected.

Torrents can upload while downloading. Other peers can see your IP address. Under **Settings > Torrents & Search**, choose whether to **Seed after finishing** and press **Save**. A torrent can stall if nobody has the missing pieces.

## Search with Prowlarr

Prowlarr manages search sites, called indexers. Sluice downloads the results. You can skip Prowlarr if you already have a magnet link or torrent file.

1. [Install Prowlarr](https://wiki.servarr.com/prowlarr/installation/windows) on this PC. Open `http://127.0.0.1:9696` and set a private login.
2. In Prowlarr, choose **Indexers > +**. Add a torrent indexer you can use. Choose **Test**, then **Save** when the test passes. Sluice skips Usenet indexers.
3. In Prowlarr, copy the **API Key** from **Settings > General**.
4. In Sluice, open **Settings > Torrents & Search**. Under **Search plugins**, set **Prowlarr address** to `http://127.0.0.1:9696`. Paste the key into **Prowlarr API key** and press **Save**.
5. Open **Search** in the sidebar (**Torrent search** in a narrow window). Choose **Plugins**, check that Prowlarr is on, then choose **Done**.
6. Search for a term that worked in Prowlarr. Choose **Sites** to see which indexers answered. Double-click a result to review the download.

Keep Prowlarr running. If it refuses a search, check the address and key, then test the indexer in Prowlarr. If results are missing, clear the name and minimum seed filters. [Prowlarr's guide](https://wiki.servarr.com/prowlarr/quick-start-guide) explains each indexer setting.

> [!IMPORTANT]
> Keep keys, settings files and private download links out of screenshots and bug reports. Search terms go to enabled sources. If none can run, Sluice can fall back to public sites.

## Use Jackett instead

1. [Install Jackett](https://github.com/Jackett/Jackett#windows-installation) and open `http://127.0.0.1:9117`. Add and test an indexer, then copy the dashboard's API key.
2. Under **Settings > Torrents & Search**, enter that address in **Jackett address** and paste the key into **Jackett API key**. Choose **Save**.
3. Open **Search > Plugins** and switch on Jackett. Run a search and check **Sites**.

Prowlarr and Jackett work without Python. For a Python search plugin, install [Python 3](https://www.python.org/downloads/windows/). If Sluice misses it, set **Python path for plugins** to the full path to `python.exe` and save. Only install plugins you trust. They run code on your PC.

## Use Soulseek alongside Sluice

Soulseek needs its own client. Search, queue and manage those transfers there. They won't appear in Sluice.

For a desktop app, install [Nicotine+](https://nicotine-plus.org/). Follow its setup assistant, choose a Soulseek username and password, and pick a download folder. Share only folders you intend others to browse. Search for a file you have permission to download, then double-click a result and check **Downloads**.

<details>
<summary>Use slskd with a browser instead</summary>

1. Download the Windows ZIP from [slskd releases](https://github.com/slskd/slskd/releases/latest) and extract it.
2. Before first launch, create the folder `%LOCALAPPDATA%\slskd`. Save a copy of the [example settings](https://github.com/slskd/slskd/blob/master/config/slskd.example.yml) there as `slskd.yml` using the **Raw** button. If you already have that file, edit your copy.
3. In a text editor, remove the leading `#` from the sections and lines you use. Keep the indentation. Under `web`, set `ip_address` to `127.0.0.1`. Do the same under `web` > `https` to keep both web addresses on this PC.
4. Under `web` > `authentication`, set your own username and password for the browser. Under `soulseek`, enter your Soulseek username and a different password. Save the file and keep it private.
5. Run `slskd.exe`. Open `http://127.0.0.1:5030` and sign in with the browser login. Check that Soulseek connects before searching.

If the page opens but Soulseek stays offline, check the `soulseek` section and restart slskd. The [slskd settings guide](https://github.com/slskd/slskd/blob/master/docs/config.md) covers download folders and sharing.

</details>

## Save a video

Open **Settings > Browser & Look > Video helpers** and choose **Check / update**. This fetches yt-dlp and FFmpeg. Paste a supported video page in **Add link**. When **Grab** appears, pick the quality and choose **Download now**. Only save videos you have permission to download.

## Check the installer

Download `sluice-setup.exe` and `sluice-setup.exe.sha256` from the **same** [release](https://github.com/DavidHiFi/sluice/releases). In the folder with both files, open PowerShell and run this check.

```powershell
try {
    $line = (Get-Content .\sluice-setup.exe.sha256 -Raw -ErrorAction Stop).Trim()
    if ($line -notmatch '^([0-9a-f]{64})\s+\*?sluice-setup\.exe$') { throw }
    $actual = (Get-FileHash .\sluice-setup.exe -Algorithm SHA256 -ErrorAction Stop).Hash
    if ($actual -ne $Matches[1]) { throw }
    "Match"
} catch {
    "Could not verify the installer. Do not run it."
}
```

The scan table covers the installer, both browser extensions and the two original checksum files. GitHub adds `SHA256SUMS.txt` afterwards as a copy of the five checksums. The table does not include that list or the source archives.

A match means the file agrees with the published checksum. It does not prove who made it. If the check fails, leave the file closed and download both files again from the same release.

## Choose an update channel

Open **About** and choose **Stable** for everyday use or **Nightly** to try previews. Choose **Check for updates**, then **Get it** when offered.

To go back, select **Stable** and check again. Sluice offers the same numbered stable version or a newer one. It will never install an older version automatically.

GitHub checks for changes daily and only publishes a Nightly when the app changes. GitHub lists each new preview as a pre-release. Sluice checks the installer against its SHA-256 before opening it.

If you still need help, [open an issue](https://github.com/DavidHiFi/sluice/issues/new/choose) with your Sluice version, channel, Windows version and the steps that failed. Remove any personal details first.
