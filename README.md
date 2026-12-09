# rjs

A small, fast Rust downloader for **YouTube, TikTok, Instagram, Facebook, X and Pinterest**, plus several adult video sites. One executable, no Python, no yt-dlp.

```bash
rjs "https://www.tiktok.com/@scout2015/video/6718335390845095173"
```

## What it can grab

- **YouTube**: public videos, Shorts, channels (`@handle`, `/channel/UC...`), playlists (`-l N`), and WebVTT subtitles (`--subs`), including `youtu.be` and embedded links; available qualities and separate video/audio streams
- **X**: videos, GIFs, photos
- **TikTok**: videos, photo slideshows, profile pictures, whole profiles
- **Instagram**: posts, reels, carousels (stories and highlights need your login)
- **Facebook**: videos and reels
- **Pinterest**: pictures, GIFs, videos, carousels, idea pins, whole boards and profiles, `pin.it` links
- **Adult sites (18+)**: Pornhub, YouPorn, RedTube, Eporner, xHamster, XVideos, XNXX, SpankBang

It uses HTTP/2 multiplexing, parallel byte ranges when a server provides a validator (`ETag` or `Last-Modified`), concurrent video+audio downloads when merging, parallel multi-item downloads (`-j`), safe manifest-verified resume, and skips completed files. When a source cannot be pinned to one version, it uses a complete response instead of combining potentially different files.

## Install

You need current stable [Rust](https://rustup.rs) and a C compiler (`gcc` or `clang`, most systems have one).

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
No yt-dlp, JavaScript runtime, or extraction service is used. Live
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
rjs -t --subs --embed "https://youtu.be/jNQXAC9IVRw" # title + embedded subs & cover
rjs --mp3 "<any video link>"          # clean MP3 audio from any site
rjs --mp4 "<youtube link>"            # universally playable MP4
rjs --clip 0:30-1:15 "<link>"         # trim an exact clip on the fly
rjs -l 5 "https://www.youtube.com/playlist?list=..." # first 5 videos of a playlist
rjs -l 10 "https://www.youtube.com/@mkbhd"           # latest 10 videos from a channel
rjs -i "<link>"                       # just show what's there
rjs --choose "<link>"                 # choose video/audio interactively
rjs --audio "<link>"                  # audio only (direct stream or ffmpeg extract)
rjs -f video "<link>"                 # best silent video stream only
rjs -f 720 "<link>"                   # pick a quality
rjs -f 137+140 "<link>"               # pick video and audio IDs from --info
rjs -f 137+none "<link>"              # selected silent video only
rjs -f best-resolution "<link>"       # prioritize resolution while retaining audio
rjs -f compatible "<link>"            # prefer broadly compatible codecs (default)
rjs -f worst "<link>"                 # lowest available video resolution
rjs --dump-json "<link>"              # JSON metadata without downloading
rjs --batch-file links.txt --quiet    # download links listed one per line
rjs --archive done.txt -j 6 "<board>" # parallel downloads + remember completed IDs
rjs -o ~/Videos "<link>"              # save somewhere else
rjs -l 20 "https://www.tiktok.com/@name"   # last 20 posts of a profile
rjs -a "https://www.tiktok.com/@name"      # just the profile picture
rjs "https://www.pinterest.com/name/board/" # a whole Pinterest board
rjs -b chrome "<instagram story link>"     # use your browser login
```

Put links in quotes, so `&` in them doesn't confuse your terminal.

`best` retains the default compatibility preference. `-f audio` selects an audio-only source stream, while `--audio` and `--mp3` also extract audio from muxed videos via ffmpeg. Batch files ignore empty lines and lines beginning with `#`. Quiet mode keeps errors on stderr, and failures produce a nonzero exit status. The library's `Media::select_with_max_size` selects only formats with known sizes, including both streams for a merge; it is an estimate, not a transfer byte limit.

Logins work with Chrome, Chromium, Brave, Edge and Firefox on Linux (`-b`), or a `cookies.txt` file on any OS (`--cookies`).

## Use it in your own code

The downloader lives in `crates/core` as the `rjs-core` library. Configure a shared client and pass a cancellation token to cancel pending work:

```rust,no_run
use std::time::Duration;
use rjs_core::{Client, CancellationToken, DownloadOptions, NoProgress};

# async fn run() -> rjs_core::Result<()> {
let client = Client::builder()
    .connect_timeout(Duration::from_secs(15))
    .read_timeout(Duration::from_secs(30))
    .user_agent("my-app/1.0")
    // .proxy("http://localhost:8080")
    .build()?;
let cancel = CancellationToken::new();
for media in rjs_core::extract_with_cancel(&client, "https://x.com/user/status/123", &cancel).await? {
    rjs_core::download_media_with_cancel(
        &client, &media, ".".as_ref(), &DownloadOptions::default(), &NoProgress, &cancel
    ).await?;
}
# Ok(())
# }
```

Call `cancel.cancel()` from another task to stop pending extraction or download work. A cancelled download may leave partial files for resumption. The original `extract` and `download_media` APIs remain available. For error handling, `Error::kind()` provides an `ErrorKind`, and `Error::is_retryable()` indicates whether a bounded retry may help.

## testing and benchmarks

Run `cargo test --workspace` for local tests. Extractor tests exercise embedded sample responses and parsing for the supported site families; they are not evidence that every site currently works live. Access, login requirements, site responses, formats and availability can change. Use actual links and credentials appropriate to your environment to verify live behavior.

The optional standard-library benchmark runner compares paired runs with yt-dlp. See [benchmark instructions](benchmarks/README.md). It records failures and media details as well as timing; no general speed claim follows from a single link or test environment.

See the [measured results and coverage limits](benchmarks/VERIFICATION.md) for the current four-post comparison and the local verification details.

The [remaining-site investigation](benchmarks/REMAINING.md) records the unsuccessful cases separately, plus a local corpus runner and a tested xhamster parsing fix. Attempting a platform does not count as proving its downloads work.

## Telegram bot

The [`rjs-bot`](rjs-bot/README.md) app lets you send a post link in Telegram and
receive the downloaded videos and pictures as files. See its README for setup.

## Good to know

Only download things you have the right to. Sites change often; if something breaks, open an issue with the link.

If your network blocks XVideos or XNXX, rjs connects without telling the network which site it's visiting, so it usually still works. SpankBang often sits behind a Cloudflare check that rjs can't pass.

MIT license.
