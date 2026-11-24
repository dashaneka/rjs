# rjs

A small, fast downloader for **YouTube, TikTok, Instagram, Facebook, X and Pinterest**. One Rust executable, no Python, no yt-dlp.

```bash
rjs "https://www.tiktok.com/@scout2015/video/6718335390845095173"
```

## What it can grab

- **YouTube**: public videos, Shorts, playlists (`-l N`), and WebVTT subtitles (`--subs`), including `youtu.be` and embedded links; available qualities and separate video/audio streams
- **X**: videos, GIFs, photos
- **TikTok**: videos, photo slideshows, profile pictures, whole profiles
- **Instagram**: posts, reels, carousels (stories and highlights need your login)
- **Facebook**: videos and reels
- **Pinterest**: pictures, GIFs, videos, carousels, idea pins, whole boards and profiles, `pin.it` links
- **Adult sites (18+)**: Pornhub, YouPorn, RedTube, Eporner, xHamster, XVideos, XNXX, SpankBang

It downloads in parallel, picks up where it left off if it stops, and skips files you already have.

## Install

You need [Rust](https://rustup.rs) (1.85 or newer) and a C compiler (`gcc` or `clang`, most systems have one).

```bash
cargo install --git https://github.com/dashaneka/rjs rjs
```

Or build it yourself:

```bash
git clone https://github.com/dashaneka/rjs
cd rjs
cargo build --release
# the app is now at target/release/rjs
```

Optional: install [ffmpeg](https://ffmpeg.org). It joins Instagram's separate video and sound, and turns streamed videos (like xHamster) into a normal `.mp4`. Without it you get a `.ts` file, which most players still open.

YouTube also needs FFmpeg when your chosen quality has separate video and audio.
Separate audio/video choices require those streams to be offered by the site;
a single video ID adds the best audio automatically. Merging copies the streams
without reducing their quality.
Its extractor is native Rust and uses a watch-page visitor session plus the
VisionOS player API, with Android as a fallback for unsupported videos. It reads
direct streams and HLS qualities, including separate audio languages; the default
audio track wins over alternate dubs, which you can select by their own IDs.
No yt-dlp, JavaScript runtime, or extraction service is used. Channels, live
streams, protected/signature-cipher URLs, and SABR-only streams aren't supported
yet. YouTube may refuse some videos or connections; available quality varies.
An `--info` result doesn't guarantee a complete download: YouTube's CDN can
allow the first bytes and reject later chunks with `403`. rjs keeps the highest
offered resolution (then prefers higher bitrate) by default and never
automatically switches to 360p or another lower quality. A blocked stream fails; `--choose` lets you try another format.
Existing files are skipped: use `--force` to replace an earlier lower-quality file.

## Use it

```bash
rjs "<link>"                          # download a post
rjs "https://youtu.be/jNQXAC9IVRw"      # a YouTube video
rjs -t --subs "https://youtu.be/jNQXAC9IVRw" # title filename + English .vtt subtitles
rjs -l 5 "https://www.youtube.com/playlist?list=..." # first 5 videos of a playlist
rjs -i "<link>"                       # just show what's there
rjs --choose "<link>"                 # choose video/audio interactively
rjs --audio "<link>"                  # best separate audio only
rjs -f video "<link>"                 # best silent video stream only
rjs -f 720 "<link>"                   # pick a quality
rjs -f 137+140 "<link>"               # pick video and audio IDs from --info
rjs -f 137+none "<link>"              # selected silent video only
rjs -o ~/Videos "<link>"              # save somewhere else
rjs -l 20 "https://www.tiktok.com/@name"   # last 20 posts of a profile
rjs -a "https://www.tiktok.com/@name"      # just the profile picture
rjs "https://www.pinterest.com/name/board/" # a whole Pinterest board
rjs -b chrome "<instagram story link>"     # use your browser login
```

Put links in quotes, so `&` in them doesn't confuse your terminal.

Logins work with Chrome, Chromium, Brave, Edge and Firefox on Linux (`-b`), or a `cookies.txt` file on any OS (`--cookies`).

## Use it in your own code

The downloader lives in `crates/core` as the `rjs-core` library, so other Rust programs can use it too.

## Telegram bot

The [`rjs-bot`](rjs-bot/README.md) app lets you send a post link in Telegram and
receive the downloaded videos and pictures as files. See its README for setup.

## Good to know

Only download things you have the right to. Sites change often; if something breaks, open an issue with the link.

If your network blocks XVideos or XNXX, rjs connects without telling the network which site it's visiting, so it usually still works. SpankBang often sits behind a Cloudflare check that rjs can't pass.

MIT license.
