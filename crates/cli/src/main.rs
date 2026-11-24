mod ui;

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use clap::Parser;
use rjs_core::{Client, DownloadOptions, Media, Result, Selection};

const EXAMPLES: &str = "\
Examples:
  rjs \"https://youtu.be/jNQXAC9IVRw\"              Grab a video in its best quality
  rjs -t --subs \"https://youtu.be/jNQXAC9IVRw\"    Save with title + English subtitles
  rjs -i \"<link>\"                                 Peek at formats & subtitles
  rjs --choose \"<link>\"                           Pick video/audio from a menu
  rjs --audio \"<link>\"                            Just the soundtrack, please
  rjs -f 720 \"<link>\"                             Cap at 720p (or -f 137+140 by ID)
  rjs -l 5 \"https://youtube.com/playlist?list=..\" First 5 videos of a playlist
  rjs -o ~/Videos \"<link>\"                        Save somewhere tidier
  rjs -b chrome \"<instagram story link>\"          Borrow your browser logins";

/// Grab videos and pictures from YouTube, TikTok, Instagram, Facebook, X and Pinterest.
///
/// Also handles Pornhub, YouPorn, RedTube, Eporner, XVideos, XNXX, xHamster and SpankBang.
/// Hand it a post link to grab it, or a YouTube playlist / TikTok profile / Pinterest board to pull the whole stash.
#[derive(Parser)]
#[command(version, after_help = EXAMPLES)]
struct Args {
    /// Post, video, playlist, board, or profile links (quote links with `&` so your shell behaves).
    #[arg(required = true, value_name = "LINK")]
    links: Vec<String>,

    /// Show details, formats, and subtitles without downloading anything.
    #[arg(short, long, help_heading = "Quality & inspection")]
    info: bool,

    /// Show the format menu and let you pick (Enter = best).
    #[arg(
        long,
        conflicts_with_all = ["format", "audio", "info"],
        help_heading = "Quality & inspection"
    )]
    choose: bool,

    /// Quality, format ID, `audio`, `video`, or `VIDEO_ID+AUDIO_ID` (default: best).
    #[arg(short, long, help_heading = "Quality & inspection")]
    format: Option<String>,

    /// Grab only the best separate audio stream.
    #[arg(long, conflicts_with = "format", help_heading = "Quality & inspection")]
    audio: bool,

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

    /// Parallel connections per file (more = faster, up to a point).
    #[arg(
        short,
        long,
        default_value_t = 8,
        value_parser = clap::value_parser!(u16).range(1..=32),
        help_heading = "Saving"
    )]
    connections: u16,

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
    let args = Args::parse();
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
            format: if args.audio {
                Some("audio".into())
            } else {
                args.format.clone()
            },
            skip_existing: !args.force,
            use_title: args.title,
        },
        totals: ui::Totals::default(),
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
    if !session.args.info && t.saved + t.skipped + t.failed > 1 {
        ui::summary(t, started.elapsed(), &session.args.output);
    }
    println!();
    if link_failed || t.failed > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

struct Session {
    client: Client,
    args: Args,
    options: DownloadOptions,
    totals: ui::Totals,
}

impl Session {
    async fn run(&mut self, link: &str) -> Result<()> {
        if self.args.avatar {
            self.avatar(link).await
        } else if rjs_core::is_profile(link) {
            self.profile(link).await
        } else {
            self.post(link).await
        }
    }

    async fn post(&mut self, link: &str) -> Result<()> {
        let spin = ui::Spinner::new("Peeking at the link…");
        let items = rjs_core::extract(&self.client, link).await?;
        drop(spin);
        ui::post_header(&items[0], items.len());

        let output = self.args.output.clone();
        for (i, media) in items.iter().enumerate() {
            let label = ui::item_label(media, i + 1, items.len());
            if self.args.info {
                ui::media_info(media, Some(&label), i + 1 == items.len());
            } else {
                self.save(media, &label, &output).await;
            }
        }
        Ok(())
    }

    async fn avatar(&mut self, link: &str) -> Result<()> {
        let spin = ui::Spinner::new("Tracking down the profile picture…");
        let avatar = rjs_core::avatar(&self.client, link).await?;
        drop(spin);
        ui::post_header(&avatar, 1);
        if self.args.info {
            ui::media_info(&avatar, Some("avatar"), true);
        } else {
            let output = self.args.output.clone();
            self.save(&avatar, "avatar", &output).await;
        }
        Ok(())
    }

    async fn profile(&mut self, link: &str) -> Result<()> {
        let is_playlist = link.contains("playlist");
        let spin = ui::Spinner::new(if is_playlist {
            "Scouting the playlist…"
        } else {
            "Scouting the profile…"
        });
        let mut profile = rjs_core::profile(&self.client, link).await?;
        drop(spin);
        let is_youtube = profile.platform == rjs_core::Platform::YouTube;
        ui::profile_header(&profile);
        if self.args.info {
            ui::hint(if is_youtube {
                "Drop --info to download every video here (or add --limit N if you value your disk space)."
            } else {
                "Drop --info to download the avatar and everything here (or add --limit N if you value your disk space)."
            });
            return Ok(());
        }

        let dir = safe_profile_dir(&self.args.output, &profile.username);
        create_dir(&dir)?;
        if let Some(avatar) = profile.avatar.take() {
            self.save(&avatar, "avatar", &dir).await;
        }

        let limit = self.args.limit.unwrap_or(usize::MAX);
        let mut posts = 0;
        let mut last_post = None;
        'pages: loop {
            if posts >= limit {
                break;
            }
            let message = if is_youtube {
                format!("Resolving video {}…", posts + 1)
            } else if posts == 0 {
                "Fetching the first batch of posts…".into()
            } else {
                "Flipping to the next page…".into()
            };
            let spin = ui::Spinner::new(&message);
            let page = profile.next_page(&self.client).await?;
            drop(spin);
            let Some(page) = page else {
                break;
            };
            for media in &page {
                // Slideshow pictures share their post's ID prefix and count as one post.
                let post = media.id.split('_').next().map(str::to_owned);
                if post != last_post {
                    if posts == limit {
                        break 'pages;
                    }
                    posts += 1;
                    last_post = post;
                }
                let label = format!("{} {posts}", ui::item_label(media, 1, 1));
                self.save(media, &label, &dir).await;
            }
            // Be gentle with the site between pages.
            tokio::time::sleep(Duration::from_millis(600)).await;
        }

        if posts == 0 {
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

    /// Downloads one item and prints how it went; failures don't stop the remaining items.
    async fn save(&mut self, media: &Media, label: &str, dir: &Path) {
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
        let label = if format.as_ref().is_some_and(|f| f.has_audio && !f.has_video) {
            "audio"
        } else {
            label
        };
        if let Err(e) = create_dir(dir) {
            ui::item_failed(label, &e);
            self.totals.failed += 1;
            return;
        }

        let bar = ui::Bar::new(label);
        let result = rjs_core::download_media(&self.client, media, dir, &options, &bar).await;
        bar.clear();
        match result {
            Ok(saved) if saved.skipped => {
                ui::skipped(label, &saved.path);
                self.totals.skipped += 1;
                self.save_subtitles(media, &saved.path).await;
            }
            Ok(saved) => {
                let bytes = std::fs::metadata(&saved.path).map_or(0, |m| m.len());
                let actual_format = bar.format().or(format);
                ui::saved(label, actual_format.as_ref(), bytes, &saved.path);
                self.totals.saved += 1;
                self.totals.bytes += bytes;
                self.save_subtitles(media, &saved.path).await;
            }
            Err(e) => {
                ui::item_failed(label, &e);
                self.totals.failed += 1;
            }
        }
    }

    async fn save_subtitles(&mut self, media: &Media, media_path: &Path) {
        let Some(wanted) = self.args.subs.as_deref() else {
            return;
        };
        if media.kind != rjs_core::MediaKind::Video {
            return;
        }
        if media.subtitles.is_empty() {
            ui::note("No subtitles available for this video.");
            return;
        }
        let picked = media.select_subtitles(wanted);
        if picked.is_empty() {
            ui::note(&format!(
                "No subtitles matched \"{wanted}\" (run with -i to see available languages)."
            ));
            return;
        }
        for sub in picked {
            let label = format!("subs {}", sub.lang);
            match rjs_core::download_subtitle(
                &self.client,
                sub,
                media_path,
                self.options.skip_existing,
            )
            .await
            {
                Ok(saved) if saved.skipped => {
                    ui::skipped(&label, &saved.path);
                    self.totals.skipped += 1;
                }
                Ok(saved) => {
                    let bytes = std::fs::metadata(&saved.path).map_or(0, |m| m.len());
                    ui::saved(&label, None, bytes, &saved.path);
                    self.totals.saved += 1;
                    self.totals.bytes += bytes;
                }
                Err(e) => {
                    ui::item_failed(&label, &e);
                    self.totals.failed += 1;
                }
            }
        }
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
    ui::cookies_loaded(added, &source);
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
}
