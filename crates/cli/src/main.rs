mod ui;

use std::collections::HashSet;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clap::Parser;
use futures_util::{StreamExt, stream};
use indicatif::MultiProgress;
use rjs_core::{Client, ClipRange, DownloadOptions, Media, Result, Selection};

const EXAMPLES: &str = "\
Examples:
  rjs \"https://youtu.be/jNQXAC9IVRw\"              Grab a video in its best quality
  rjs -t --subs --embed \"<youtube link>\"          Title filename + embedded subtitles & cover
  rjs --mp3 \"<any video link>\"                    Save clean MP3 audio from any site
  rjs --mp4 \"<youtube link>\"                      Universal MP4 (plays on iPhone/Mac/WhatsApp)
  rjs --clip 0:30-1:15 \"<link>\"                   Trim an exact clip on the fly
  rjs -i \"<link>\"                                 Peek at formats & subtitles
  rjs --choose \"<link>\"                           Pick video/audio from a menu
  rjs -f 720 \"<link>\"                             Cap at 720p (or -f 137+140 by ID)
  rjs -l 10 \"https://youtube.com/@mkbhd\"          Latest 10 videos from a channel or playlist
  rjs -o ~/Videos --archive done.txt \"<board>\"    Skip already-grabbed items even if moved
  rjs -b chrome \"<instagram story link>\"          Borrow your browser logins";

/// Grab videos and pictures from YouTube, TikTok, Instagram, Facebook, X and Pinterest.
///
/// Also handles Pornhub, YouPorn, RedTube, Eporner, XVideos, XNXX, xHamster and SpankBang.
/// Hand it a post link to grab it, or a YouTube channel / playlist / TikTok profile / Pinterest board to pull the whole stash.
#[derive(Parser)]
#[command(version, after_help = EXAMPLES)]
struct Args {
    /// Post, video, channel, playlist, board, or profile links (quote links with `&` so your shell behaves).
    #[arg(required_unless_present = "batch_file", value_name = "LINK")]
    links: Vec<String>,

    /// Read additional links from a UTF-8 file, one per line; ignore blanks and # comments.
    #[arg(
        long,
        value_name = "FILE",
        help_heading = "Playlists, profiles & boards"
    )]
    batch_file: Option<PathBuf>,

    /// Show details, formats, and subtitles without downloading anything.
    #[arg(short, long, help_heading = "Quality & inspection")]
    info: bool,

    /// Print one JSON metadata object per link without downloading (JSON Lines).
    #[arg(long, help_heading = "Quality & inspection")]
    dump_json: bool,

    /// Suppress normal output and progress; errors remain on stderr.
    #[arg(short, long, help_heading = "Saving")]
    quiet: bool,

    /// Show the format menu and let you pick (Enter = best).
    #[arg(
        long,
        conflicts_with_all = ["format", "audio", "mp3", "info", "dump_json"],
        help_heading = "Quality & inspection"
    )]
    choose: bool,

    /// Quality (e.g. 720p), format ID, `best`, `compatible`, `best-resolution`, `worst`,
    /// `audio`/`bestaudio`, `worstaudio`, `video`, or `VIDEO_ID+AUDIO_ID` (default: best).
    #[arg(short, long, help_heading = "Quality & inspection")]
    format: Option<String>,

    /// Grab audio only (uses an audio stream when offered, or extracts via ffmpeg).
    #[arg(long, conflicts_with_all = ["format", "mp4"], help_heading = "Quality & inspection")]
    audio: bool,

    /// Save audio as high-quality `.mp3` (works on any video site via ffmpeg).
    #[arg(long, conflicts_with_all = ["format", "mp4", "audio"], help_heading = "Quality & inspection")]
    mp3: bool,

    /// Prefer broadly compatible `.mp4` output (remuxing via ffmpeg when needed).
    #[arg(long, help_heading = "Quality & inspection")]
    mp4: bool,

    /// Trim a clip by timestamp range, e.g. `0:30-1:15`, `10-25`, or `-45`.
    #[arg(long, value_name = "START-END", help_heading = "Quality & inspection")]
    clip: Option<String>,

    /// Embed title, author, cover thumbnail, and downloaded `--subs` tracks via ffmpeg.
    #[arg(long, help_heading = "Quality & inspection")]
    embed: bool,

    /// Also save subtitles as `.vtt` (`--subs` = `en`, or `--subs=en,es`, `--subs=all`).
    #[arg(
        long,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "en",
        value_name = "LANG",
        help_heading = "Quality & inspection"
    )]
    subs: Option<String>,

    /// Folder to save files into.
    #[arg(
        short,
        long,
        default_value = ".",
        value_name = "DIR",
        help_heading = "Saving"
    )]
    output: PathBuf,

    /// Name files after the video/post title instead of `author_id`.
    #[arg(short, long, help_heading = "Saving")]
    title: bool,

    /// Re-download even if the file is already sitting there.
    #[arg(long, help_heading = "Saving")]
    force: bool,

    /// Remember downloaded IDs in FILE and skip them on future runs.
    #[arg(long, value_name = "FILE", help_heading = "Saving")]
    archive: Option<PathBuf>,

    /// Parallel connections per file (more = faster, up to a point).
    #[arg(
        short,
        long,
        default_value_t = 8,
        value_parser = clap::value_parser!(u16).range(1..=32),
        help_heading = "Saving"
    )]
    connections: u16,

    /// Parallel item downloads for carousels, playlists, boards, profiles, and batches.
    #[arg(
        short,
        long,
        default_value_t = 4,
        value_parser = clap::value_parser!(u16).range(1..=16),
        help_heading = "Saving"
    )]
    jobs: u16,

    /// Grab only the profile picture (TikTok or Pinterest).
    #[arg(short, long, help_heading = "Playlists, profiles & boards")]
    avatar: bool,

    /// Stop after N videos/posts, in order.
    #[arg(
        short,
        long,
        value_name = "N",
        help_heading = "Playlists, profiles & boards"
    )]
    limit: Option<usize>,

    /// Borrow logins from a browser: chrome, chromium, brave, edge, or firefox.
    /// Append `:Profile 1` for a specific profile (Linux only).
    #[arg(
        short = 'b',
        long,
        value_name = "BROWSER",
        conflicts_with = "cookies",
        help_heading = "Logins"
    )]
    cookies_from_browser: Option<String>,

    /// Load logins from a Netscape `cookies.txt` file.
    #[arg(long, value_name = "FILE", help_heading = "Logins")]
    cookies: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> ExitCode {
    let mut args = Args::parse();
    if let Some(file) = &args.batch_file {
        match std::fs::read_to_string(file) {
            Ok(contents) => args.links.extend(batch_links(&contents)),
            Err(error) => {
                eprintln!("could not read batch file {}: {error}", file.display());
                return ExitCode::FAILURE;
            }
        }
    }
    if args.links.is_empty() {
        eprintln!("no links supplied");
        return ExitCode::FAILURE;
    }
    let clip = match args.clip.as_deref() {
        Some(spec) => match ClipRange::parse(spec) {
            Ok(range) => Some(range),
            Err(message) => {
                eprintln!("{message}");
                return ExitCode::FAILURE;
            }
        },
        None => None,
    };
    let archive = match args.archive.as_deref() {
        Some(path) => match Archive::load(path) {
            Ok(a) => Some(Arc::new(Mutex::new(a))),
            Err(error) => {
                eprintln!("could not read archive {}: {error}", path.display());
                return ExitCode::FAILURE;
            }
        },
        None => None,
    };
    let client = match Client::new() {
        Ok(client) => client,
        Err(e) => {
            ui::failed("", &e);
            return ExitCode::FAILURE;
        }
    };
    if let Err(e) = load_cookies(&client, &args) {
        ui::failed("", &e);
        return ExitCode::FAILURE;
    }

    let mut session = Session {
        options: DownloadOptions {
            connections: args.connections.into(),
            format: args.format.clone(),
            skip_existing: !args.force,
            use_title: args.title,
            audio_only: args.audio,
            mp3: args.mp3,
            mp4: args.mp4,
            clip,
            embed_metadata: args.embed,
        },
        totals: ui::Totals::default(),
        archive,
        client,
        args,
    };
    let started = Instant::now();

    let mut link_failed = false;
    let links = session.args.links.clone();
    for link in &links {
        if let Err(e) = session.run(link).await {
            ui::failed(link, &e);
            link_failed = true;
        }
    }

    let t = &session.totals;
    if !session.args.info
        && !session.args.dump_json
        && !session.args.quiet
        && t.saved + t.skipped + t.failed > 1
    {
        ui::summary(t, started.elapsed(), &session.args.output);
    }
    if !session.args.quiet && !session.args.dump_json {
        println!();
    }
    if link_failed || t.failed > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

struct Archive {
    path: PathBuf,
    seen: HashSet<String>,
}

impl Archive {
    fn load(path: &Path) -> std::io::Result<Self> {
        let mut seen = HashSet::new();
        match std::fs::read_to_string(path) {
            Ok(contents) => {
                for line in contents.lines().map(str::trim).filter(|l| !l.is_empty()) {
                    seen.insert(line.to_owned());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        Ok(Self {
            path: path.to_path_buf(),
            seen,
        })
    }

    fn key(media: &Media) -> String {
        format!("{}:{}", media.platform.name().to_lowercase(), media.id)
    }

    fn contains(&self, key: &str) -> bool {
        self.seen.contains(key)
    }

    fn record(&mut self, key: String) -> std::io::Result<()> {
        if !self.seen.insert(key.clone()) {
            return Ok(());
        }
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        writeln!(file, "{key}")
    }
}

struct Session {
    client: Client,
    args: Args,
    options: DownloadOptions,
    totals: ui::Totals,
    archive: Option<Arc<Mutex<Archive>>>,
}

impl Session {
    fn effective_jobs(&self) -> usize {
        if self.args.choose {
            1
        } else {
            usize::from(self.args.jobs).clamp(1, 16)
        }
    }
    async fn run(&mut self, link: &str) -> Result<()> {
        if self.args.dump_json {
            return self.metadata(link).await;
        }
        if self.args.avatar {
            self.avatar(link).await
        } else if rjs_core::is_profile(link) {
            self.profile(link).await
        } else {
            self.post(link).await
        }
    }

    async fn metadata(&self, link: &str) -> Result<()> {
        let value = if self.args.avatar {
            serde_json::json!({"url": link, "type": "avatar", "media": rjs_core::avatar(&self.client, link).await?})
        } else if rjs_core::is_profile(link) {
            let profile = rjs_core::profile(&self.client, link).await?;
            serde_json::json!({"url": link, "type": "profile", "platform": profile.platform,
                "username": profile.username, "name": profile.name, "bio": profile.bio,
                "post_count": profile.post_count, "follower_count": profile.follower_count,
                "private": profile.private, "avatar": profile.avatar})
        } else {
            serde_json::json!({"url": link, "type": "post", "media": rjs_core::extract(&self.client, link).await?})
        };
        use std::io::Write;
        let mut stdout = std::io::stdout().lock();
        writeln!(stdout, "{value}").map_err(rjs_core::Error::Io)
    }

    async fn post(&mut self, link: &str) -> Result<()> {
        let spin = ui::Spinner::new("Peeking at the link…", self.args.quiet);
        let items = rjs_core::extract(&self.client, link).await?;
        drop(spin);
        let first = items
            .first()
            .ok_or_else(|| rjs_core::Error::Io(std::io::Error::other("no media found")))?;
        if !self.args.quiet {
            ui::post_header(first, items.len());
        }

        let output = self.args.output.clone();
        if self.args.info {
            for (i, media) in items.iter().enumerate() {
                let label = ui::item_label(media, i + 1, items.len());
                if !self.args.quiet {
                    ui::media_info(media, Some(&label), i + 1 == items.len());
                }
            }
        } else {
            let batch: Vec<(Media, String)> = items
                .into_iter()
                .enumerate()
                .map(|(i, media)| {
                    let label = ui::item_label(&media, i + 1, 1);
                    (media, label)
                })
                .collect();
            let count = batch.len();
            let batch = batch
                .into_iter()
                .enumerate()
                .map(|(i, (media, _))| {
                    let label = ui::item_label(&media, i + 1, count);
                    (media, label)
                })
                .collect();
            self.save_batch(batch, &output).await;
        }
        Ok(())
    }

    async fn avatar(&mut self, link: &str) -> Result<()> {
        let spin = ui::Spinner::new("Tracking down the profile picture…", self.args.quiet);
        let avatar = rjs_core::avatar(&self.client, link).await?;
        drop(spin);
        if !self.args.quiet {
            ui::post_header(&avatar, 1);
        }
        if self.args.info {
            if !self.args.quiet {
                ui::media_info(&avatar, Some("avatar"), true);
            }
        } else {
            let output = self.args.output.clone();
            self.save(&avatar, "avatar", &output).await;
        }
        Ok(())
    }

    async fn profile(&mut self, link: &str) -> Result<()> {
        let is_playlist = link.contains("playlist");
        let spin = ui::Spinner::new(
            if is_playlist {
                "Scouting the playlist…"
            } else {
                "Scouting the profile…"
            },
            self.args.quiet,
        );
        let mut profile = rjs_core::profile(&self.client, link).await?;
        drop(spin);
        let is_youtube = profile.platform == rjs_core::Platform::YouTube;
        if !self.args.quiet {
            ui::profile_header(&profile);
        }
        if self.args.info {
            if !self.args.quiet {
                ui::hint(if is_youtube {
                    "Drop --info to download every video here (or add --limit N if you value your disk space)."
                } else {
                    "Drop --info to download the avatar and everything here (or add --limit N if you value your disk space)."
                });
            }
            return Ok(());
        }

        let dir = safe_profile_dir(&self.args.output, &profile.username);
        create_dir(&dir)?;

        let limit = self.args.limit.unwrap_or(usize::MAX);
        let jobs = self.effective_jobs();
        let mut posts = 0usize;

        if jobs > 1 {
            // True streaming producer-consumer pipeline: pages prefetch while `jobs`
            // workers pull the next item the millisecond a download slot frees up.
            let multi = Arc::new(MultiProgress::new());
            let (tx, rx) = tokio::sync::mpsc::channel::<(Media, String)>(jobs * 2);
            let rx = Arc::new(tokio::sync::Mutex::new(rx));

            let client_ref = &self.client;
            let options_ref = &self.options;
            let archive_ref = self.archive.as_ref();
            let dir_ref = &dir;
            let subs_ref = self.args.subs.as_deref();
            let embed = self.args.embed;
            let quiet = self.args.quiet;

            let producer = async {
                let mut produced = 0usize;
                if let Some(avatar) = profile.avatar.take() {
                    let _ = tx.send((avatar, "avatar".into())).await;
                }
                let mut last_post = None;
                let mut page_err: Option<rjs_core::Error> = None;
                'pages: loop {
                    if produced >= limit {
                        break;
                    }
                    let page = match profile.next_page(client_ref).await {
                        Ok(Some(page)) => page,
                        Ok(None) => break,
                        Err(e) => {
                            page_err = Some(e);
                            break;
                        }
                    };
                    for media in page {
                        let post = media.id.split('_').next().map(str::to_owned);
                        if post != last_post {
                            if produced == limit {
                                break 'pages;
                            }
                            produced += 1;
                            last_post = post;
                        }
                        let label = format!("{} {produced}", ui::item_label(&media, 1, 1));
                        if tx.send((media, label)).await.is_err() {
                            break 'pages;
                        }
                    }
                    if produced >= limit {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                drop(tx);
                (produced, page_err)
            };

            let consumers = futures_util::future::join_all((0..jobs).map(|_| {
                let rx = Arc::clone(&rx);
                let multi = Arc::clone(&multi);
                async move {
                    let mut totals = ui::Totals::default();
                    loop {
                        let next = { rx.lock().await.recv().await };
                        let Some((media, label)) = next else {
                            break;
                        };
                        let d = download_item_in_multi(
                            client_ref,
                            &media,
                            label,
                            dir_ref,
                            options_ref,
                            subs_ref,
                            embed,
                            quiet,
                            &multi,
                            archive_ref,
                        )
                        .await;
                        totals.saved += d.saved;
                        totals.skipped += d.skipped;
                        totals.failed += d.failed;
                        totals.bytes += d.bytes;
                    }
                    totals
                }
            }));

            let ((produced, page_err), worker_totals) = tokio::join!(producer, consumers);
            posts = produced;
            for d in worker_totals {
                self.totals.saved += d.saved;
                self.totals.skipped += d.skipped;
                self.totals.failed += d.failed;
                self.totals.bytes += d.bytes;
            }
            if let Some(e) = page_err {
                return Err(e);
            }
        } else {
            if let Some(avatar) = profile.avatar.take() {
                self.save(&avatar, "avatar", &dir).await;
            }
            let mut last_post = None;
            'pages: loop {
                if posts >= limit {
                    break;
                }
                let message = if is_youtube {
                    format!("Resolving videos ({}+)…", posts + 1)
                } else if posts == 0 {
                    "Fetching the first batch of posts…".into()
                } else {
                    "Flipping to the next page…".into()
                };
                let spin = ui::Spinner::new(&message, self.args.quiet);
                let page = profile.next_page(&self.client).await?;
                drop(spin);
                let Some(page) = page else {
                    break;
                };
                for media in page {
                    let post = media.id.split('_').next().map(str::to_owned);
                    if post != last_post {
                        if posts == limit {
                            break 'pages;
                        }
                        posts += 1;
                        last_post = post;
                    }
                    let label = format!("{} {posts}", ui::item_label(&media, 1, 1));
                    self.save(&media, &label, &dir).await;
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        }

        if posts == 0 && !self.args.quiet {
            ui::note(if profile.private {
                "This account is locked tight (private), so its posts are off-limits."
            } else if is_youtube {
                "No downloadable videos found in this playlist."
            } else {
                "Nothing here — this account is a ghost town."
            });
        }
        Ok(())
    }

    async fn save_batch(&mut self, items: Vec<(Media, String)>, dir: &Path) {
        let jobs = self.effective_jobs();
        if items.len() <= 1 || jobs <= 1 {
            for (media, label) in &items {
                self.save(media, label, dir).await;
            }
            return;
        }
        if let Err(e) = create_dir(dir) {
            for (_, label) in &items {
                ui::item_failed(label, &e);
                self.totals.failed += 1;
            }
            return;
        }

        let multi = Arc::new(MultiProgress::new());
        let quiet = self.args.quiet;
        let subs = self.args.subs.clone();
        let embed = self.args.embed;
        let client = self.client.clone();
        let options = self.options.clone();
        let archive = self.archive.clone();
        let dir_buf = dir.to_path_buf();

        let results: Vec<ui::Totals> = stream::iter(items)
            .map(|(media, label)| {
                let multi = Arc::clone(&multi);
                let client = client.clone();
                let options = options.clone();
                let archive = archive.clone();
                let dir = dir_buf.clone();
                let subs = subs.clone();
                async move {
                    download_item_in_multi(
                        &client,
                        &media,
                        label,
                        &dir,
                        &options,
                        subs.as_deref(),
                        embed,
                        quiet,
                        &multi,
                        archive.as_ref(),
                    )
                    .await
                }
            })
            .buffer_unordered(jobs)
            .collect()
            .await;

        for d in results {
            self.totals.saved += d.saved;
            self.totals.skipped += d.skipped;
            self.totals.failed += d.failed;
            self.totals.bytes += d.bytes;
        }
    }

    /// Downloads one item and prints how it went; failures don't stop the remaining items.
    async fn save(&mut self, media: &Media, label: &str, dir: &Path) {
        let archive_key = Archive::key(media);
        if self.options.skip_existing
            && self
                .archive
                .as_ref()
                .is_some_and(|a| a.lock().expect("archive lock").contains(&archive_key))
        {
            if !self.args.quiet {
                println!("{}", ui::skipped_archive_line(label, &archive_key));
            }
            self.totals.skipped += 1;
            return;
        }
        let mut options = self.options.clone();
        if self.args.choose && media.kind == rjs_core::MediaKind::Video {
            match choose_format(media) {
                Ok(choice) => options.format = choice,
                Err(error) => {
                    ui::item_failed(label, &error);
                    self.totals.failed += 1;
                    return;
                }
            }
        }
        let format = match media.select(options.format.as_deref()) {
            Ok(Selection::Single(f)) | Ok(Selection::Merge { video: f, .. }) => Some(f.clone()),
            Err(_) => None,
        };
        let label = if options.audio_only
            || options.mp3
            || format.as_ref().is_some_and(|f| f.has_audio && !f.has_video)
        {
            "audio"
        } else {
            label
        };
        if let Err(e) = create_dir(dir) {
            ui::item_failed(label, &e);
            self.totals.failed += 1;
            return;
        }

        let bar = ui::Bar::new(label, self.args.quiet);
        let result = rjs_core::download_media(&self.client, media, dir, &options, &bar).await;
        bar.clear();
        match result {
            Ok(saved) if saved.skipped => {
                if !self.args.quiet {
                    ui::skipped(label, &saved.path);
                }
                self.totals.skipped += 1;
                if let Some(a) = &self.archive {
                    let _ = a.lock().expect("archive lock").record(archive_key);
                }
                let mut sub_totals = ui::Totals::default();
                download_subtitles_for(
                    &self.client,
                    media,
                    &saved.path,
                    self.args.subs.as_deref(),
                    self.options.skip_existing,
                    self.args.embed,
                    self.args.quiet,
                    None,
                    &mut sub_totals,
                )
                .await;
                self.totals.saved += sub_totals.saved;
                self.totals.skipped += sub_totals.skipped;
                self.totals.failed += sub_totals.failed;
                self.totals.bytes += sub_totals.bytes;
            }
            Ok(saved) => {
                let mut sub_totals = ui::Totals::default();
                download_subtitles_for(
                    &self.client,
                    media,
                    &saved.path,
                    self.args.subs.as_deref(),
                    self.options.skip_existing,
                    self.args.embed,
                    self.args.quiet,
                    None,
                    &mut sub_totals,
                )
                .await;
                let bytes = std::fs::metadata(&saved.path).map_or(0, |m| m.len());
                let actual_format = bar.format().or(format);
                if !self.args.quiet {
                    ui::saved(label, actual_format.as_ref(), bytes, &saved.path);
                }
                self.totals.saved += 1 + sub_totals.saved;
                self.totals.skipped += sub_totals.skipped;
                self.totals.failed += sub_totals.failed;
                self.totals.bytes += bytes + sub_totals.bytes;
                if let Some(a) = &self.archive {
                    let _ = a.lock().expect("archive lock").record(archive_key);
                }
            }
            Err(e) => {
                ui::item_failed(label, &e);
                self.totals.failed += 1;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn download_item_in_multi(
    client: &Client,
    media: &Media,
    label: String,
    dir: &Path,
    options: &DownloadOptions,
    subs: Option<&str>,
    embed: bool,
    quiet: bool,
    multi: &MultiProgress,
    archive: Option<&Arc<Mutex<Archive>>>,
) -> ui::Totals {
    let mut delta = ui::Totals::default();
    let archive_key = Archive::key(media);
    if options.skip_existing
        && archive.is_some_and(|a| a.lock().expect("archive lock").contains(&archive_key))
    {
        if !quiet {
            let _ = multi.println(ui::skipped_archive_line(&label, &archive_key));
        }
        delta.skipped += 1;
        return delta;
    }
    let format = match media.select(options.format.as_deref()) {
        Ok(Selection::Single(f)) | Ok(Selection::Merge { video: f, .. }) => Some(f.clone()),
        Err(_) => None,
    };
    let row_label = if options.audio_only
        || options.mp3
        || format.as_ref().is_some_and(|f| f.has_audio && !f.has_video)
    {
        "audio".to_owned()
    } else {
        label
    };
    let bar = ui::Bar::in_multi(Some(multi), &row_label, quiet);
    let result = rjs_core::download_media(client, media, dir, options, &bar).await;
    bar.clear();
    match result {
        Ok(saved) if saved.skipped => {
            if !quiet {
                let _ = multi.println(ui::skipped_line(&row_label, &saved.path));
            }
            delta.skipped += 1;
            if let Some(a) = archive {
                let _ = a.lock().expect("archive lock").record(archive_key);
            }
            download_subtitles_for(
                client,
                media,
                &saved.path,
                subs,
                options.skip_existing,
                embed,
                quiet,
                Some(multi),
                &mut delta,
            )
            .await;
        }
        Ok(saved) => {
            download_subtitles_for(
                client,
                media,
                &saved.path,
                subs,
                options.skip_existing,
                embed,
                quiet,
                Some(multi),
                &mut delta,
            )
            .await;
            let bytes = std::fs::metadata(&saved.path).map_or(0, |m| m.len());
            let actual_format = bar.format().or(format);
            if !quiet {
                let _ = multi.println(ui::saved_line(
                    &row_label,
                    actual_format.as_ref(),
                    bytes,
                    &saved.path,
                ));
            }
            delta.saved += 1;
            delta.bytes += bytes;
            if let Some(a) = archive {
                let _ = a.lock().expect("archive lock").record(archive_key);
            }
        }
        Err(e) => {
            let _ = multi.println(ui::item_failed_line(&row_label, &e));
            delta.failed += 1;
        }
    }
    delta
}

#[allow(clippy::too_many_arguments)]
async fn download_subtitles_for(
    client: &Client,
    media: &Media,
    media_path: &Path,
    wanted: Option<&str>,
    skip_existing: bool,
    embed: bool,
    quiet: bool,
    multi: Option<&MultiProgress>,
    totals: &mut ui::Totals,
) {
    let Some(wanted) = wanted else {
        return;
    };
    if media.kind != rjs_core::MediaKind::Video {
        return;
    }
    if media.subtitles.is_empty() {
        if !quiet && multi.is_none() {
            ui::note("No subtitles available for this video.");
        }
        return;
    }
    let picked = media.select_subtitles(wanted);
    if picked.is_empty() {
        if !quiet && multi.is_none() {
            ui::note(&format!(
                "No subtitles matched \"{wanted}\" (run with -i to see available languages)."
            ));
        }
        return;
    }
    let mut downloaded_for_embed: Vec<(String, PathBuf)> = Vec::new();
    for sub in picked {
        let label = format!("subs {}", sub.lang);
        match rjs_core::download_subtitle(client, sub, media_path, skip_existing).await {
            Ok(saved) if saved.skipped => {
                if !quiet {
                    match multi {
                        Some(mp) => {
                            let _ = mp.println(ui::skipped_line(&label, &saved.path));
                        }
                        None => ui::skipped(&label, &saved.path),
                    }
                }
                totals.skipped += 1;
                downloaded_for_embed.push((sub.lang.clone(), saved.path));
            }
            Ok(saved) => {
                let bytes = std::fs::metadata(&saved.path).map_or(0, |m| m.len());
                if !quiet {
                    match multi {
                        Some(mp) => {
                            let _ = mp.println(ui::saved_line(&label, None, bytes, &saved.path));
                        }
                        None => ui::saved(&label, None, bytes, &saved.path),
                    }
                }
                totals.saved += 1;
                totals.bytes += bytes;
                downloaded_for_embed.push((sub.lang.clone(), saved.path));
            }
            Err(e) => {
                match multi {
                    Some(mp) => {
                        let _ = mp.println(ui::item_failed_line(&label, &e));
                    }
                    None => ui::item_failed(&label, &e),
                }
                totals.failed += 1;
            }
        }
    }
    if embed
        && !downloaded_for_embed.is_empty()
        && let Err(e) = rjs_core::embed_subtitles(media_path, &downloaded_for_embed).await
    {
        match multi {
            Some(mp) => {
                let _ = mp.println(ui::item_failed_line("embed subs", &e));
            }
            None => ui::item_failed("embed subs", &e),
        }
        totals.failed += 1;
    }
}

fn load_cookies(client: &Client, args: &Args) -> Result<()> {
    let (cookies, source) = match (&args.cookies_from_browser, &args.cookies) {
        (Some(browser), _) => (rjs_core::cookies::from_browser(browser)?, browser.clone()),
        (None, Some(file)) => (
            rjs_core::cookies::from_file(file)?,
            file.display().to_string(),
        ),
        (None, None) => return Ok(()),
    };
    let added = client.add_cookies(&cookies);
    if !args.quiet && !args.dump_json {
        ui::cookies_loaded(added, &source);
    }
    Ok(())
}

fn create_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).map_err(rjs_core::Error::Io)
}

/// Joins a profile/board name onto `base` without letting `..` or absolute
/// segments escape the output directory.
fn safe_profile_dir(base: &Path, username: &str) -> PathBuf {
    let mut dir = base.to_path_buf();
    let mut added = false;
    for part in username.split(['/', '\\']) {
        let clean: String = part
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || "-_.".contains(c) {
                    c
                } else {
                    '_'
                }
            })
            .take(100)
            .collect();
        let clean = clean.trim_matches('.');
        if !clean.is_empty() {
            dir.push(clean);
            added = true;
        }
    }
    if !added {
        dir.push("profile");
    }
    dir
}

/// A prompt is optional; normal downloads never wait for input.
fn choose_format(media: &Media) -> Result<Option<String>> {
    if media.best().is_none() {
        return Err(rjs_core::Error::Extract {
            platform: media.platform,
            message: "nothing downloadable found".into(),
        });
    }
    if !std::io::stdin().is_terminal() {
        return Err(rjs_core::Error::Stream(
            "--choose needs an interactive terminal (I can't read minds yet); use --info and -f instead"
                .into(),
        ));
    }
    ui::media_info(media, None, false);
    ui::note("Enter = best  ·  audio = soundtrack only  ·  video = silent video");
    ui::note("Mix & match: VIDEO_ID+AUDIO_ID  ·  Video without sound: VIDEO_ID+none");
    loop {
        print!("  Pick your poison [best]: ");
        std::io::stdout().flush()?;
        let mut input = String::new();
        if std::io::stdin().read_line(&mut input)? == 0 {
            return Err(rjs_core::Error::Stream(
                "Left me hanging (no choice received)".into(),
            ));
        }
        let input = input.trim();
        let choice = if input.is_empty() { None } else { Some(input) };
        match media.select(choice) {
            Ok(_) => return Ok(choice.map(str::to_owned)),
            Err(_) => ui::note("Not on the menu — pick a quality or ID from the table above."),
        }
    }
}

fn batch_links(contents: &str) -> Vec<String> {
    contents
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choice_is_optional_and_audio_can_be_requested() {
        let default = Args::try_parse_from(["rjs", "link"]).unwrap();
        assert!(!default.choose && !default.audio && default.format.is_none());
        assert!(
            Args::try_parse_from(["rjs", "--choose", "link"])
                .unwrap()
                .choose
        );
        assert!(
            Args::try_parse_from(["rjs", "--audio", "link"])
                .unwrap()
                .audio
        );
        assert!(Args::try_parse_from(["rjs", "--choose", "--audio", "link"]).is_err());
        assert!(Args::try_parse_from(["rjs", "--choose", "-f", "137", "link"]).is_err());
        assert!(Args::try_parse_from(["rjs", "--choose", "--info", "link"]).is_err());

        let titled = Args::try_parse_from(["rjs", "-t", "--subs", "link"]).unwrap();
        assert!(titled.title);
        assert_eq!(titled.subs.as_deref(), Some("en"));

        let multi_subs = Args::try_parse_from(["rjs", "--subs=en,es", "link"]).unwrap();
        assert_eq!(multi_subs.subs.as_deref(), Some("en,es"));
    }

    #[test]
    fn profile_dir_never_escapes_output_folder() {
        let base = Path::new("/tmp/out");
        assert_eq!(safe_profile_dir(base, "alice"), Path::new("/tmp/out/alice"));
        assert_eq!(
            safe_profile_dir(base, "alice/my-board"),
            Path::new("/tmp/out/alice/my-board")
        );
        assert_eq!(
            safe_profile_dir(base, "../etc/passwd"),
            Path::new("/tmp/out/etc/passwd")
        );
        assert_eq!(
            safe_profile_dir(base, "../../.."),
            Path::new("/tmp/out/profile")
        );
    }

    #[test]
    fn batch_ignores_comments_and_preserves_url_fragments() {
        assert_eq!(
            batch_links(
                "  # comment\r\n\n https://example.com/a#fragment \r\nhttps://example.com/b\n"
            ),
            vec!["https://example.com/a#fragment", "https://example.com/b"]
        );
    }

    #[test]
    fn choose_format_fails_fast_when_media_has_no_formats() {
        let media = Media {
            platform: rjs_core::Platform::X,
            kind: rjs_core::MediaKind::Video,
            id: "1".into(),
            title: None,
            author: None,
            thumbnail: None,
            duration: None,
            index: None,
            formats: vec![],
            subtitles: vec![],
        };
        assert!(choose_format(&media).is_err());
    }

    #[test]
    fn batch_can_replace_positional_links() {
        assert!(
            Args::try_parse_from(["rjs", "--batch-file", "links.txt", "--dump-json", "--quiet"])
                .is_ok()
        );
        assert!(Args::try_parse_from(["rjs"]).is_err());
        assert!(Args::try_parse_from(["rjs", "https://example.com"]).is_ok());
    }

    #[test]
    fn supports_mp3_mp4_clip_embed_archive_and_jobs() {
        let mp3 = Args::try_parse_from([
            "rjs",
            "--mp3",
            "--embed",
            "--clip",
            "0:10-0:45",
            "--archive",
            "done.txt",
            "-j",
            "6",
            "link",
        ])
        .unwrap();
        assert!(mp3.mp3 && mp3.embed && mp3.jobs == 6);
        assert_eq!(mp3.clip.as_deref(), Some("0:10-0:45"));
        assert_eq!(mp3.archive.as_deref(), Some(Path::new("done.txt")));
        assert!(Args::try_parse_from(["rjs", "--mp3", "--mp4", "link"]).is_err());
        assert!(Args::try_parse_from(["rjs", "--audio", "--mp4", "link"]).is_err());
        assert!(Args::try_parse_from(["rjs", "--mp4", "link"]).unwrap().mp4);
    }

    #[test]
    fn archive_persists_and_deduplicates_keys() {
        let path =
            std::env::temp_dir().join(format!("rjs-archive-test-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut a = Archive::load(&path).unwrap();
        assert!(!a.contains("youtube:abc"));
        a.record("youtube:abc".into()).unwrap();
        a.record("youtube:abc".into()).unwrap();
        assert!(a.contains("youtube:abc"));
        let b = Archive::load(&path).unwrap();
        assert!(b.contains("youtube:abc"));
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 1);
        let _ = std::fs::remove_file(&path);
    }
}
