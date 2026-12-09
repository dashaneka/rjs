//! Everything the tool prints.

use std::fmt::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use console::{Style, StyledObject, Term, style, truncate_str};
use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle};
use rjs_core::{Error, Format, Media, MediaKind, Platform, Profile, Progress, Selection};

/// Width of the item label column, e.g. `video 12`.
const LABEL: usize = 10;
const TICK_CHARS: &str = "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏ ";

fn width() -> usize {
    Term::stdout()
        .size_checked()
        .map_or(100, |(_, w)| usize::from(w))
        .clamp(40, 120)
}

fn badge(platform: Platform) -> StyledObject<&'static str> {
    let s = style(platform.name()).bold();
    match platform {
        Platform::YouTube => s.red(),
        Platform::X => s.white(),
        Platform::TikTok => s.magenta(),
        Platform::Instagram => s.yellow(),
        Platform::Facebook => s.blue(),
        Platform::Pinterest => s.red(),
        Platform::Pornhub | Platform::XHamster => s.yellow(),
        Platform::YouPorn | Platform::SpankBang => s.magenta(),
        Platform::RedTube | Platform::XVideos | Platform::Xnxx => s.red(),
        Platform::Eporner => s.cyan(),
    }
}

fn dot() -> StyledObject<&'static str> {
    style("·").dim()
}

fn rail() -> StyledObject<&'static str> {
    style("│").dim()
}

/// Quiet spinner shown while waiting on a site's page or API; clears itself when dropped.
pub struct Spinner(ProgressBar);

impl Spinner {
    pub fn new(message: &str, quiet: bool) -> Self {
        if quiet {
            return Self(ProgressBar::hidden());
        }
        let bar = ProgressBar::new_spinner();
        bar.set_draw_target(ProgressDrawTarget::stderr());
        bar.set_style(
            ProgressStyle::with_template("  {spinner:.cyan} {msg}")
                .expect("valid spinner template")
                .tick_chars(TICK_CHARS),
        );
        bar.set_message(style(message).dim().to_string());
        bar.enable_steady_tick(Duration::from_millis(80));
        Self(bar)
    }
}

impl Drop for Spinner {
    fn drop(&mut self) {
        self.0.disable_steady_tick();
        self.0.finish_and_clear();
    }
}

pub fn post_header(first: &Media, count: usize) {
    let mut line = format!("  {}", badge(first.platform));
    if let Some(author) = &first.author {
        // Only these sites give usernames; the rest give display names.
        let author = match first.platform {
            Platform::X | Platform::TikTok | Platform::Instagram | Platform::Pinterest => {
                format!("@{author}")
            }
            _ => author.clone(),
        };
        line += &format!(" {} {}", dot(), style(author).white().bold());
    }
    if count > 1 {
        line += &format!(" {} {}", dot(), style(format!("{count} items")).dim());
    } else if let Some(d) = first.duration {
        line += &format!(" {} {}", dot(), style(clock(d)).dim());
    }
    println!();
    println!("{line}");
    title(first.title.as_deref());
    println!();
}

pub fn profile_header(profile: &Profile) {
    let is_playlist = profile.platform == Platform::YouTube;
    let heading = if is_playlist {
        profile.username.clone()
    } else {
        format!("@{}", profile.username)
    };
    let mut line = format!(
        "  {} {} {}",
        badge(profile.platform),
        dot(),
        style(heading).bold()
    );
    if let Some(name) = profile.name.as_deref().filter(|n| *n != profile.username) {
        if is_playlist {
            line += &format!(" {} {}", dot(), style(format!("by {name}")).dim());
        } else {
            line += &format!("  {}", style(name).dim());
        }
    }
    println!();
    println!("{line}");
    caption(profile.bio.as_deref());

    let mut stats = Vec::new();
    if let Some(n) = profile.post_count {
        let noun = if is_playlist {
            if n == 1 { "video" } else { "videos" }
        } else {
            "posts"
        };
        stats.push(format!("{} {noun}", compact(n)));
    }
    if let Some(n) = profile.follower_count {
        stats.push(format!("{} followers", compact(n)));
    }
    if profile.private {
        stats.push(style("private account").yellow().to_string());
    }
    if !stats.is_empty() {
        println!("  {} {}", rail(), style(stats.join(" · ")).dim());
    }
    println!();
}

fn title(text: Option<&str>) {
    if let Some(text) = text {
        println!(
            "  {} {}",
            rail(),
            style(truncate_str(text, width() - 4, "…")).bold()
        );
    }
}

fn caption(text: Option<&str>) {
    if let Some(text) = text {
        println!("  {} {}", rail(), truncate_str(text, width() - 4, "…"));
    }
}

/// `label` is what the row is about, e.g. `video 3/4` or `avatar`.
pub fn saved_line(label: &str, format: Option<&Format>, bytes: u64, path: &Path) -> String {
    let dims = format.and_then(dimensions).unwrap_or_default();
    format!(
        "  {} {:<LABEL$} {:<11} {:>9}   {}",
        style("✓").green().bold(),
        label,
        style(dims).dim(),
        size(bytes),
        pretty_path(path),
    )
}

pub fn saved(label: &str, format: Option<&Format>, bytes: u64, path: &Path) {
    println!("{}", saved_line(label, format, bytes, path));
}

pub fn skipped_line(label: &str, path: &Path) -> String {
    format!(
        "  {} {:<LABEL$} {:<21}   {}",
        style("•").dim(),
        style(label).dim(),
        style("already in the bag").dim(),
        pretty_path(path),
    )
}

pub fn skipped_archive_line(label: &str, key: &str) -> String {
    format!(
        "  {} {:<LABEL$} {:<21}   {}",
        style("•").dim(),
        style(label).dim(),
        style("in archive").dim(),
        style(key).dim(),
    )
}

pub fn skipped(label: &str, path: &Path) {
    println!("{}", skipped_line(label, path));
}

pub fn item_failed_line(label: &str, error: &Error) -> String {
    format!(
        "  {} {:<LABEL$} {}",
        style("✗").red().bold(),
        label,
        style(message(error)).red()
    )
}

pub fn item_failed(label: &str, error: &Error) {
    eprintln!("{}", item_failed_line(label, error));
}

pub fn failed(link: &str, error: &Error) {
    let heading = match error {
        Error::Extract { platform, .. } => badge(*platform).to_string(),
        Error::Cookies(_) => style("Cookie jar mishap").red().bold().to_string(),
        _ => style("Hit a snag").red().bold().to_string(),
    };
    eprintln!();
    eprintln!("  {} {}", style("✗").red().bold(), heading);
    eprintln!("    {}", message(error));
    if !link.is_empty() {
        eprintln!("    {}", style(truncate_str(link, width() - 5, "…")).dim());
    }
}

pub fn cookies_loaded(count: usize, source: &str) {
    let text = match count {
        0 => format!("No logins for supported sites found in {source} (empty cookie jar)"),
        1 => format!("Borrowed 1 login cookie from {source} (we'll put it back, promise)"),
        n => format!("Borrowed {n} login cookies from {source} (we'll put them back, promise)"),
    };
    println!();
    println!("  {} {}", style("🍪").dim(), style(text).dim());
}

pub fn note(text: &str) {
    println!("  {}", style(text).dim());
}

fn message(error: &Error) -> String {
    match error {
        Error::Extract { message, .. } | Error::Cookies(message) => capitalize(message),
        Error::Unsupported(_) => {
            "Never heard of that site — run `rjs --help` to see where I can go.".into()
        }
        Error::Network(error)
            if error.status().is_some_and(|status| status.as_u16() == 403)
                && error
                    .url()
                    .and_then(|url| url.host_str())
                    .is_some_and(|host| {
                        host == "googlevideo.com" || host.ends_with(".googlevideo.com")
                    }) =>
        {
            "YouTube slammed the door on this quality (403). I didn't downgrade it behind your back — try --choose for another stream, or try again later.".into()
        }
        Error::Network(error) if error.is_timeout() => {
            "The site left us on read (timed out). Give it another shot.".into()
        }
        Error::Network(error) if error.is_connect() => {
            "Couldn't reach the site — check your connection (or maybe it's having a moment).".into()
        }
        other => capitalize(&other.to_string()),
    }
}

#[derive(Default)]
pub struct Totals {
    pub saved: usize,
    pub skipped: usize,
    pub failed: usize,
    pub bytes: u64,
}

pub fn summary(totals: &Totals, elapsed: Duration, dir: &Path) {
    let mut parts = Vec::new();
    if totals.saved > 0 {
        parts.push(format!("{} saved", totals.saved));
    }
    if totals.skipped > 0 {
        parts.push(format!("{} already here", totals.skipped));
    }
    if totals.failed > 0 {
        parts.push(style(format!("{} failed", totals.failed)).red().to_string());
    }
    let title = match (totals.saved, totals.skipped, totals.failed) {
        (0, 0, _) => style("Well, that went sideways").red().bold(),
        (_, _, f) if f > 0 => style("Mostly done (a few bumps)").yellow().bold(),
        (0, _, 0) => style("Nothing new to grab").cyan().bold(),
        (_, s, 0) if s > 0 => style("All caught up").green().bold(),
        _ => style("All done").green().bold(),
    };
    let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_owned());
    println!();
    println!(
        "  {}  {} {} {}",
        title,
        parts.join(&format!(" {} ", dot())),
        dot(),
        style(format!(
            "{} in {} → {}",
            size(totals.bytes),
            clock(elapsed.as_secs_f64()),
            pretty_path(&dir)
        ))
        .dim()
    );
}

pub fn media_info(media: &Media, label: Option<&str>, show_hint: bool) {
    // Pictures come in one size, so a table would only repeat it.
    if media.kind == MediaKind::Image {
        let mut line = format!("  {}", style(label.unwrap_or(media.kind.name())).bold());
        if let Some(Selection::Single(f)) = media.best() {
            if let Some(dims) = dimensions(f) {
                line += &format!(" {} {dims}", dot());
            }
            if let Some(bytes) = f.size {
                line += &format!(" {} {}", dot(), size(bytes));
            }
            line += &format!(" {} {}", dot(), f.ext);
        }
        println!("{line}");
        if show_hint {
            println!();
            hint("Drop -i to save it.");
        }
        return;
    }

    // For a single video, the post header already showed the duration.
    let single = label.is_none_or(|l| l == media.kind.name());
    let mut line = if single {
        format!(
            "  {}",
            style(format!("Formats ({})", media.formats.len())).bold()
        )
    } else {
        let mut s = format!("  {}", style(label.unwrap_or(media.kind.name())).bold());
        if let Some(d) = media.duration {
            s += &format!(" {} {}", dot(), clock(d));
        }
        if !media.formats.is_empty() {
            s += &format!(
                " {} {}",
                dot(),
                style(format!("{} formats", media.formats.len())).dim()
            );
        }
        s
    };
    if single && media.formats.is_empty() {
        line = format!("  {}", style("No formats available").dim());
    }
    println!("{line}");

    let best = media.best();
    let is_default = |f: &Format| match best {
        Some(Selection::Single(s)) => std::ptr::eq(f, s),
        Some(Selection::Merge { video, audio }) => std::ptr::eq(f, video) || std::ptr::eq(f, audio),
        None => false,
    };

    // Group video streams first (highest resolution & bitrate at the top), then audio-only streams.
    let mut ordered: Vec<&Format> = media.formats.iter().collect();
    ordered.sort_by(|a, b| {
        let group = |f: &Format| u8::from(!f.has_video);
        let pixels = |f: &Format| match (f.width, f.height) {
            (Some(w), Some(h)) => u64::from(w) * u64::from(h),
            (Some(s), None) | (None, Some(s)) => u64::from(s) * u64::from(s),
            (None, None) => 0,
        };
        group(a)
            .cmp(&group(b))
            .then_with(|| is_default(b).cmp(&is_default(a)))
            .then_with(|| pixels(b).cmp(&pixels(a)))
            .then_with(|| b.has_audio.cmp(&a.has_audio))
            .then_with(|| b.audio_default.cmp(&a.audio_default))
            .then_with(|| b.bitrate.unwrap_or(0).cmp(&a.bitrate.unwrap_or(0)))
            .then_with(|| a.id.cmp(&b.id))
    });

    let rows: Vec<[String; 8]> = ordered
        .iter()
        .map(|f| {
            [
                f.id.clone(),
                f.ext.clone(),
                dimensions(f).unwrap_or_else(|| "–".into()),
                f.bitrate.map(bitrate).unwrap_or_else(|| "–".into()),
                f.size.map(size).unwrap_or_else(|| "–".into()),
                f.codec
                    .as_deref()
                    .and_then(|c| pretty_codec(c, f.has_video, f.has_audio))
                    .unwrap_or_else(|| "–".into()),
                match (f.has_video, f.has_audio) {
                    (true, true) => "video + sound",
                    (true, false) => "video only",
                    (false, true) => "sound only",
                    (false, false) => "image",
                }
                .into(),
                f.audio_language.clone().unwrap_or_else(|| "–".into()),
            ]
        })
        .collect();

    let head = [
        "ID",
        "EXT",
        "RESOLUTION",
        "BITRATE",
        "SIZE",
        "CODEC",
        "STREAM",
        "LANG",
    ];
    // Right-align numeric columns so sizes and bitrates line up cleanly.
    let right_aligned = [false, false, false, true, true, false, false, false];
    // Leave out columns the site gave no information for.
    let shown: Vec<usize> = (0..head.len())
        .filter(|&col| rows.iter().any(|row| row[col] != "–"))
        .collect();
    let mut widths = head.map(str::len);
    for row in &rows {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(console::measure_text_width(cell));
        }
    }
    let render = |cells: &[String; 8], style: &Style| {
        shown
            .iter()
            .map(|&col| {
                let w = widths[col];
                let padded = if right_aligned[col] {
                    format!("{:>w$}", cells[col])
                } else {
                    format!("{:<w$}", cells[col])
                };
                style.apply_to(padded).to_string()
            })
            .collect::<Vec<_>>()
            .join("  ")
    };
    let rule = shown
        .iter()
        .map(|&col| "─".repeat(widths[col]))
        .collect::<Vec<_>>()
        .join("  ");
    let soft_rule = shown
        .iter()
        .map(|&col| "·".repeat(widths[col]))
        .collect::<Vec<_>>()
        .join("  ");

    println!();
    println!(
        "    {}",
        render(&head.map(String::from), &Style::new().dim())
    );
    println!("    {}", style(rule).dim());
    let mut prev_video = None;
    for (f, row) in ordered.iter().zip(&rows) {
        if prev_video == Some(true) && !f.has_video {
            println!("    {}", style(&soft_rule).dim());
        }
        prev_video = Some(f.has_video);
        if is_default(f) {
            println!(
                "  {} {}  {}",
                style("▸").cyan().bold(),
                render(row, &Style::new().bold()),
                style("★ best").cyan()
            );
        } else {
            let row_style = if !f.has_video && f.has_audio {
                Style::new().cyan()
            } else if f.has_video && !f.has_audio {
                Style::new().dim()
            } else {
                Style::new()
            };
            println!("    {}", render(row, &row_style));
        }
    }
    println!();

    if !media.subtitles.is_empty() {
        let shown: Vec<String> = media
            .subtitles
            .iter()
            .take(8)
            .map(|s| {
                if s.auto {
                    format!("{} (auto)", s.lang)
                } else {
                    s.lang.clone()
                }
            })
            .collect();
        let extra = media.subtitles.len().saturating_sub(shown.len());
        let list = if extra > 0 {
            format!("{}, +{extra} more", shown.join(", "))
        } else {
            shown.join(", ")
        };
        println!(
            "  {} {}  {}",
            style("Subtitles:").dim(),
            list,
            style("(use --subs or --subs=LANG)").dim()
        );
    }

    if show_hint && let Some(selection) = best {
        match selection {
            Selection::Merge { video, audio } => {
                hint(&format!(
                    "Default pick: {} + {} (ffmpeg will stitch them together)",
                    video.id, audio.id
                ));
                hint("Drop -i to grab it, --choose to pick, or -f <ID> / --audio.");
            }
            Selection::Single(f) => {
                hint(&format!(
                    "Default pick: {} (ready to roll — single file)",
                    f.id
                ));
                hint("Drop -i to grab it, --choose to pick, or -f <ID>.");
            }
        }
    }
}

/// Turns raw codec strings like `vp09.00.20.08.01.05.01.06.00,mp4a.40.2` into
/// something humans actually read (`VP9` or `VP9 + AAC`).
fn pretty_codec(raw: &str, has_video: bool, has_audio: bool) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for token in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let low = token.to_ascii_lowercase();
        let (label, is_audio) = if low.starts_with("avc1") || low.contains("264") {
            ("H.264", false)
        } else if low.starts_with("hvc1")
            || low.starts_with("hev1")
            || low.contains("265")
            || low.contains("hevc")
            || low.contains("bytevc1")
        {
            ("H.265", false)
        } else if low.starts_with("vp09") || low.starts_with("vp9") {
            ("VP9", false)
        } else if low.starts_with("vp08") || low.starts_with("vp8") {
            ("VP8", false)
        } else if low.starts_with("av01") || low == "av1" {
            ("AV1", false)
        } else if low.starts_with("mp4a") || low == "aac" {
            ("AAC", true)
        } else if low.contains("opus") {
            ("Opus", true)
        } else if low.contains("vorbis") {
            ("Vorbis", true)
        } else if low.starts_with("ec-3") || low.starts_with("ec3") {
            ("EAC-3", true)
        } else if low.starts_with("ac-3") || low.starts_with("ac3") {
            ("AC-3", true)
        } else if low.starts_with("mp3") || low == "mp4a.40.34" {
            ("MP3", true)
        } else {
            (token, !has_video && has_audio)
        };
        if has_video && !has_audio && is_audio {
            continue;
        }
        if !has_video && has_audio && !is_audio {
            continue;
        }
        if !parts.iter().any(|p| p == label) {
            parts.push(label.to_owned());
        }
    }
    (!parts.is_empty()).then(|| parts.join(" + "))
}

pub fn hint(text: &str) {
    println!("  {}", style(text).dim());
}

/// Progress bar for one file; stays invisible until the download actually starts.
pub struct Bar {
    bar: ProgressBar,
    quiet: bool,
    managed: bool,
    format: Mutex<Option<Format>>,
    segmented: AtomicBool,
    segment_bytes: Arc<AtomicU64>,
    started: Arc<Mutex<Instant>>,
}

impl Bar {
    pub fn new(label: &str, quiet: bool) -> Self {
        Self::in_multi(None, label, quiet)
    }

    pub fn in_multi(multi: Option<&MultiProgress>, label: &str, quiet: bool) -> Self {
        let (bar, managed) = match multi {
            Some(mp) if !quiet => (mp.add(ProgressBar::new_spinner()), true),
            _ => (ProgressBar::hidden(), false),
        };
        bar.set_prefix(label.to_owned());
        Self {
            bar,
            quiet,
            managed,
            format: Mutex::new(None),
            segmented: AtomicBool::new(false),
            segment_bytes: Arc::new(AtomicU64::new(0)),
            started: Arc::new(Mutex::new(Instant::now())),
        }
    }

    pub fn clear(&self) {
        self.bar.disable_steady_tick();
        self.bar.finish_and_clear();
    }

    pub fn format(&self) -> Option<Format> {
        self.format.lock().expect("progress format lock").clone()
    }

    fn part_tag(&self, part: &str) -> String {
        // Videos that come as separate streams download their audio second.
        if part == "audio" && self.bar.prefix() != "audio" {
            style("soundtrack").dim().to_string()
        } else {
            String::new()
        }
    }

    fn reset_hidden(&self) {
        if self.managed {
            self.bar.reset();
            return;
        }
        // Clear the old terminal line before disconnecting its draw target.
        // Configure the replacement while hidden, so reset cannot briefly draw
        // the previous format's size, position, or speed on the new line.
        self.clear();
        self.bar.set_draw_target(ProgressDrawTarget::hidden());
        self.bar.reset();
    }

    fn bar_width() -> usize {
        if width() < 95 { 14 } else { 20 }
    }

    fn start_with_target(
        &self,
        part: &str,
        total: Option<u64>,
        already: u64,
        target: ProgressDrawTarget,
    ) {
        self.segmented.store(false, Ordering::Relaxed);
        self.reset_hidden();
        let bar = &self.bar;
        let style = match total {
            Some(total) => {
                bar.set_length(total);
                let bw = Self::bar_width();
                let template = format!(
                    "  {{spinner:.cyan}} {{prefix:<10}} {{bar:{bw}.cyan/dim}} {{percent:>3}}%  {{decimal_bytes}} / {{decimal_total_bytes}}  {{left}}  {{decimal_bytes_per_sec}}  {{eta_left}}  {{msg}}"
                );
                ProgressStyle::with_template(&template)
                    .expect("valid template")
                    .with_key(
                        "left",
                        |state: &indicatif::ProgressState, w: &mut dyn std::fmt::Write| {
                            let rem = state.len().unwrap_or(0).saturating_sub(state.pos());
                            let text = if rem == 0 {
                                "done".into()
                            } else {
                                format!("{} left", size(rem))
                            };
                            let _ = write!(w, "{}", style(text).dim());
                        },
                    )
                    .with_key(
                        "eta_left",
                        |state: &indicatif::ProgressState, w: &mut dyn std::fmt::Write| {
                            let _ = write!(w, "{}", format_eta(state));
                        },
                    )
            }
            None => {
                bar.unset_length();
                ProgressStyle::with_template(
                    "  {spinner:.cyan} {prefix:<10} {decimal_bytes:>9}  {decimal_bytes_per_sec:>11}  {elapsed_text}  {msg}",
                )
                .expect("valid template")
                .with_key(
                    "elapsed_text",
                    |state: &indicatif::ProgressState, w: &mut dyn std::fmt::Write| {
                        let _ = write!(
                            w,
                            "{}",
                            style(format!("elapsed {}", eta_clock(state.elapsed()))).dim()
                        );
                    },
                )
            }
        };
        bar.set_style(style.progress_chars("━╸─").tick_chars(TICK_CHARS));
        bar.set_message(self.part_tag(part));
        bar.set_position(already);
        bar.reset_eta();
        if !self.managed {
            bar.set_draw_target(target);
        }
        bar.force_draw();
        bar.enable_steady_tick(Duration::from_millis(100));
    }

    fn start_segments_with_target(
        &self,
        part: &str,
        total_segments: u64,
        target: ProgressDrawTarget,
    ) {
        self.segmented.store(true, Ordering::Relaxed);
        self.segment_bytes.store(0, Ordering::Relaxed);
        *self.started.lock().expect("progress start lock") = Instant::now();
        self.reset_hidden();
        let bar = &self.bar;
        bar.set_length(total_segments);
        let bw = Self::bar_width();
        let template = format!(
            "  {{spinner:.cyan}} {{prefix:<10}} {{bar:{bw}.cyan/dim}} {{percent:>3}}%  {{pos}}/{{len}}  {{seg_size}}  {{seg_speed}}  {{eta_left}}  {{msg}}"
        );
        let bytes_for_size = Arc::clone(&self.segment_bytes);
        let bytes_for_speed = Arc::clone(&self.segment_bytes);
        let started_for_speed = Arc::clone(&self.started);
        let style = ProgressStyle::with_template(&template)
            .expect("valid template")
            .with_key(
                "seg_size",
                move |state: &indicatif::ProgressState, w: &mut dyn std::fmt::Write| {
                    let done_bytes = bytes_for_size.load(Ordering::Relaxed);
                    let pos = state.pos();
                    let len = state.len().unwrap_or(0);
                    if pos > 0 && pos < len && done_bytes > 0 {
                        let est_left =
                            ((done_bytes as f64 / pos as f64) * (len - pos) as f64).round() as u64;
                        let _ = write!(
                            w,
                            "{} {}",
                            size(done_bytes),
                            style(format!("(~{} left)", size(est_left))).dim()
                        );
                    } else {
                        let _ = write!(w, "{}", size(done_bytes));
                    }
                },
            )
            .with_key(
                "seg_speed",
                move |_state: &indicatif::ProgressState, w: &mut dyn std::fmt::Write| {
                    let done_bytes = bytes_for_speed.load(Ordering::Relaxed);
                    let secs = started_for_speed
                        .lock()
                        .expect("progress start lock")
                        .elapsed()
                        .as_secs_f64();
                    if done_bytes > 0 && secs > 0.05 {
                        let bps = (done_bytes as f64 / secs) as u64;
                        let _ = write!(w, "{}/s", size(bps));
                    } else {
                        let _ = write!(w, "{}", style("–/s").dim());
                    }
                },
            )
            .with_key(
                "eta_left",
                |state: &indicatif::ProgressState, w: &mut dyn std::fmt::Write| {
                    let _ = write!(w, "{}", format_eta(state));
                },
            )
            .progress_chars("━╸─")
            .tick_chars(TICK_CHARS);
        bar.set_style(style);
        bar.set_message(self.part_tag(part));
        bar.set_position(0);
        bar.reset_eta();
        if !self.managed {
            bar.set_draw_target(target);
        }
        bar.force_draw();
        bar.enable_steady_tick(Duration::from_millis(100));
    }

    fn phase_with_target(&self, message: &str, target: ProgressDrawTarget) {
        self.segmented.store(false, Ordering::Relaxed);
        self.reset_hidden();
        let bar = &self.bar;
        bar.unset_length();
        bar.set_style(
            ProgressStyle::with_template("  {spinner:.cyan} {prefix:<10} {msg}")
                .expect("valid template")
                .tick_chars(TICK_CHARS),
        );
        bar.set_message(style(message).dim().to_string());
        if !self.managed {
            bar.set_draw_target(target);
        }
        bar.force_draw();
        bar.enable_steady_tick(Duration::from_millis(80));
    }
}

fn format_eta(state: &indicatif::ProgressState) -> String {
    let pos = state.pos();
    let len = state.len().unwrap_or(0);
    if len > 0 && pos >= len {
        return style("ETA 0s").dim().to_string();
    }
    let eta = state.eta();
    if pos == 0 || eta.is_zero() {
        return style("ETA …").dim().to_string();
    }
    let mut out = String::new();
    let _ = write!(out, "ETA {}", eta_clock(eta));
    style(out).cyan().to_string()
}

fn eta_clock(duration: Duration) -> String {
    let secs = duration.as_secs();
    if secs < 60 {
        format!("{}s", secs.max(1))
    } else if secs < 3600 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

impl Progress for Bar {
    fn selected(&self, format: &Format) {
        *self.format.lock().expect("progress format lock") = Some(format.clone());
    }

    fn note(&self, message: &str) {
        if self.quiet {
            return;
        }
        if !self.managed {
            self.clear();
            self.bar.set_draw_target(ProgressDrawTarget::hidden());
            super::ui::note(message);
        }
    }

    fn start(&self, part: &str, total: Option<u64>, already: u64) {
        if self.quiet {
            return;
        }
        self.start_with_target(part, total, already, ProgressDrawTarget::stderr());
    }

    fn start_segments(&self, part: &str, total_segments: u64) {
        if self.quiet {
            return;
        }
        self.start_segments_with_target(part, total_segments, ProgressDrawTarget::stderr());
    }

    fn advance(&self, bytes: u64) {
        if self.quiet {
            return;
        }
        if self.segmented.load(Ordering::Relaxed) {
            self.segment_bytes.fetch_add(bytes, Ordering::Relaxed);
        } else {
            self.bar.inc(bytes);
        }
    }

    fn advance_segment(&self, bytes: u64) {
        if self.quiet {
            return;
        }
        self.segment_bytes.fetch_add(bytes, Ordering::Relaxed);
        self.bar.inc(1);
    }

    fn phase(&self, message: &str) {
        if self.quiet {
            return;
        }
        self.phase_with_target(message, ProgressDrawTarget::stderr());
    }
}

/// The row label for item `index` (1-based) of `count` in a post.
pub fn item_label(media: &Media, index: usize, count: usize) -> String {
    let kind = match media.kind {
        MediaKind::Video => "video",
        MediaKind::Image => "photo",
    };
    if count > 1 {
        format!("{kind} {index}/{count}")
    } else {
        kind.into()
    }
}

fn dimensions(f: &Format) -> Option<String> {
    Some(format!("{}×{}", f.width?, f.height?))
}

pub fn size(bytes: u64) -> String {
    let b = bytes as f64;
    match bytes {
        0..1_000 => format!("{bytes} B"),
        1_000..1_000_000 => format!("{:.0} kB", b / 1e3),
        1_000_000..1_000_000_000 => format!("{:.1} MB", b / 1e6),
        _ => format!("{:.2} GB", b / 1e9),
    }
}

fn bitrate(bps: u64) -> String {
    if bps >= 1_000_000 {
        format!("{:.1} Mb/s", bps as f64 / 1e6)
    } else if bps >= 1_000 {
        format!("{} kb/s", bps / 1000)
    } else {
        format!("{bps} b/s")
    }
}

fn compact(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{:.1}K", n as f64 / 1e3).replace(".0K", "K"),
        _ => format!("{:.1}M", n as f64 / 1e6).replace(".0M", "M"),
    }
}

fn clock(seconds: f64) -> String {
    if seconds < 60.0 {
        return format!("{seconds:.1}s").replace(".0s", "s");
    }
    let s = seconds.round() as u64;
    match s / 3600 {
        0 => format!("{}:{:02}", s / 60, s % 60),
        h => format!("{h}:{:02}:{:02}", s / 60 % 60, s % 60),
    }
}

/// `./a/b.mp4` → `a/b.mp4`, `/home/me/x` → `~/x`, with the file name highlighted.
fn pretty_path(path: &Path) -> String {
    let mut shown = path.strip_prefix(".").unwrap_or(path).display().to_string();
    if let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from)
        && let Ok(rest) = path.strip_prefix(&home)
    {
        shown = format!("~/{}", rest.display());
    }
    if shown.is_empty() {
        return ".".into();
    }
    match shown.rsplit_once(['/', '\\']) {
        Some((dir, file)) => format!(
            "{}{}",
            style(format!("{dir}{}", std::path::MAIN_SEPARATOR)).dim(),
            file
        ),
        None => shown,
    }
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use std::sync::{Arc, Mutex};

    #[derive(Debug, Default)]
    struct TerminalState {
        frames: Vec<String>,
        visible: String,
    }

    #[derive(Debug, Clone, Default)]
    struct RecordingTerminal(Arc<Mutex<TerminalState>>);

    impl indicatif::TermLike for RecordingTerminal {
        fn width(&self) -> u16 {
            160
        }
        fn move_cursor_up(&self, _: usize) -> io::Result<()> {
            Ok(())
        }
        fn move_cursor_down(&self, _: usize) -> io::Result<()> {
            Ok(())
        }
        fn move_cursor_right(&self, _: usize) -> io::Result<()> {
            Ok(())
        }
        fn move_cursor_left(&self, _: usize) -> io::Result<()> {
            Ok(())
        }
        fn write_line(&self, s: &str) -> io::Result<()> {
            self.write_str(s)
        }
        fn write_str(&self, s: &str) -> io::Result<()> {
            if !s.trim().is_empty() {
                let mut state = self.0.lock().unwrap();
                state.visible = s.to_owned();
                state.frames.push(s.to_owned());
            }
            Ok(())
        }
        fn clear_line(&self) -> io::Result<()> {
            self.0.lock().unwrap().visible.clear();
            Ok(())
        }
        fn flush(&self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn fallback_clears_old_frame_and_renders_new_size_and_percentage() {
        let terminal = RecordingTerminal::default();
        let target = || ProgressDrawTarget::term_like(Box::new(terminal.clone()));
        let bar = Bar::new("video", false);
        bar.start_with_target("video", Some(41_777_368), 0, target());
        bar.advance(49_152);
        bar.bar.force_draw();
        let first = terminal.0.lock().unwrap().visible.clone();
        assert!(first.contains("41.78 MB"));
        assert!(first.contains("41.7 MB left"));
        assert!(first.contains("ETA"));
        bar.note("Trying the available 360p stream.");
        assert!(terminal.0.lock().unwrap().visible.is_empty());
        let start = terminal.0.lock().unwrap().frames.len();
        bar.start_with_target("video", Some(7_128_005), 0, target());
        bar.advance(3_564_002);
        bar.bar.force_draw();
        let state = terminal.0.lock().unwrap();
        assert!(
            state.frames[start..]
                .iter()
                .all(|frame| !frame.contains("41.78 MB"))
        );
        assert!(state.visible.contains("7.13 MB"));
        assert!(state.visible.contains("50%"));
        assert!(state.visible.contains("3.6 MB left"));
        drop(state);
        bar.clear();
        assert!(terminal.0.lock().unwrap().visible.is_empty());
    }

    #[test]
    fn hls_segments_show_percentage_remaining_and_eta() {
        let terminal = RecordingTerminal::default();
        let target = || ProgressDrawTarget::term_like(Box::new(terminal.clone()));
        let bar = Bar::new("video", false);
        bar.start_segments_with_target("video", 10, target());
        bar.advance_segment(1_000_000);
        bar.advance_segment(1_000_000);
        bar.bar.force_draw();
        let visible = terminal.0.lock().unwrap().visible.clone();
        assert!(visible.contains("20%"), "{visible}");
        assert!(visible.contains("2/10"), "{visible}");
        assert!(visible.contains("2.0 MB"), "{visible}");
        assert!(visible.contains("~8.0 MB left"), "{visible}");
        assert!(visible.contains("ETA"), "{visible}");
        bar.clear();
    }

    #[test]
    fn formats_numbers() {
        assert_eq!(size(512), "512 B");
        assert_eq!(size(2_345_678), "2.3 MB");
        assert_eq!(compact(1_000), "1K");
        assert_eq!(compact(1_234_567), "1.2M");
        assert_eq!(clock(4.46), "4.5s");
        assert_eq!(clock(324.5), "5:25");
        assert_eq!(clock(3725.0), "1:02:05");
        assert_eq!(eta_clock(Duration::from_secs(0)), "1s");
        assert_eq!(eta_clock(Duration::from_secs(14)), "14s");
        assert_eq!(eta_clock(Duration::from_secs(125)), "2m 05s");
        assert_eq!(eta_clock(Duration::from_secs(3840)), "1h 04m");
        assert_eq!(bitrate(832_000), "832 kb/s");
        assert_eq!(bitrate(2_176_000), "2.2 Mb/s");
    }

    #[test]
    fn simplifies_codec_names() {
        assert_eq!(
            pretty_codec("avc1.4D400C,mp4a.40.2", true, true).as_deref(),
            Some("H.264 + AAC")
        );
        assert_eq!(
            pretty_codec("vp09.00.20.08.01.05.01.06.00,mp4a.40.2", true, false).as_deref(),
            Some("VP9")
        );
        assert_eq!(
            pretty_codec("av01.0.00M.08.0.110.05.01.06.0", true, false).as_deref(),
            Some("AV1")
        );
        assert_eq!(
            pretty_codec("mp4a.40.5", false, true).as_deref(),
            Some("AAC")
        );
        assert_eq!(pretty_codec("opus", false, true).as_deref(), Some("Opus"));
    }
}
