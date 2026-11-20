//! Everything the tool prints.

use std::path::Path;
use std::time::Duration;

use console::{Style, StyledObject, Term, style, truncate_str};
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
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
    pub fn new(message: &str) -> Self {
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
        line += &format!(" {} {}", dot(), style(author).bold());
    }
    if count > 1 {
        line += &format!(" {} {}", dot(), style(format!("{count} items")).dim());
    }
    println!();
    println!("{line}");
    caption(first.title.as_deref());
    println!();
}

pub fn profile_header(profile: &Profile) {
    let mut line = format!(
        "  {} {} {}",
        badge(profile.platform),
        dot(),
        style(format!("@{}", profile.username)).bold()
    );
    if let Some(name) = profile.name.as_deref().filter(|n| *n != profile.username) {
        line += &format!("  {}", style(name).dim());
    }
    println!();
    println!("{line}");
    caption(profile.bio.as_deref());

    let mut stats = Vec::new();
    if let Some(n) = profile.post_count {
        stats.push(format!("{} posts", compact(n)));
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

fn caption(text: Option<&str>) {
    if let Some(text) = text {
        println!("  {} {}", rail(), truncate_str(text, width() - 4, "…"));
    }
}

/// `label` is what the row is about, e.g. `video 3/4` or `avatar`.
pub fn saved(label: &str, format: Option<&Format>, bytes: u64, path: &Path) {
    let dims = format.and_then(dimensions).unwrap_or_default();
    println!(
        "  {} {:<LABEL$} {:<11} {:>9}   {}",
        style("✓").green().bold(),
        label,
        style(dims).dim(),
        size(bytes),
        pretty_path(path),
    );
}

pub fn skipped(label: &str, path: &Path) {
    println!(
        "  {} {:<LABEL$} {:<21}   {}",
        style("•").dim(),
        style(label).dim(),
        style("already in the bag").dim(),
        pretty_path(path),
    );
}

pub fn item_failed(label: &str, error: &Error) {
    println!(
        "  {} {:<LABEL$} {}",
        style("✗").red().bold(),
        label,
        style(message(error)).red()
    );
}

pub fn failed(link: &str, error: &Error) {
    let heading = match error {
        Error::Extract { platform, .. } => badge(*platform).to_string(),
        Error::Cookies(_) => style("Cookie jar mishap").red().bold().to_string(),
        _ => style("Hit a snag").red().bold().to_string(),
    };
    println!();
    println!("  {} {}", style("✗").red().bold(), heading);
    println!("    {}", message(error));
    if !link.is_empty() {
        println!("    {}", style(truncate_str(link, width() - 5, "…")).dim());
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

pub fn media_info(media: &Media, label: Option<&str>) {
    let mut line = format!("  {}", style(label.unwrap_or(media.kind.name())).bold());
    if let Some(d) = media.duration {
        line += &format!(" {} {}", dot(), clock(d));
    }

    // Pictures come in one size, so a table would only repeat it.
    if media.kind == MediaKind::Image {
        if let Some(Selection::Single(f)) = media.best() {
            if let Some(dims) = dimensions(f) {
                line += &format!(" {} {dims}", dot());
            }
            line += &format!(" {} {}", dot(), f.ext);
        }
        println!("{line}");
        return;
    }
    println!("{line}");

    let default: Vec<&str> = match media.best() {
        Some(Selection::Single(f)) => vec![&f.id],
        Some(Selection::Merge { video, audio }) => vec![&video.id, &audio.id],
        None => vec![],
    };
    let rows: Vec<[String; 7]> = media
        .formats
        .iter()
        .map(|f| {
            [
                f.id.clone(),
                f.ext.clone(),
                dimensions(f).unwrap_or_else(|| "–".into()),
                f.bitrate.map(bitrate).unwrap_or_else(|| "–".into()),
                f.codec.clone().unwrap_or_else(|| "–".into()),
                match (f.has_video, f.has_audio) {
                    (true, true) => "video + audio",
                    (true, false) => "video only",
                    (false, true) => "audio only",
                    (false, false) => "image",
                }
                .into(),
                f.audio_language.clone().unwrap_or_else(|| "–".into()),
            ]
        })
        .collect();

    let head = [
        "FORMAT",
        "TYPE",
        "RESOLUTION",
        "BITRATE",
        "CODEC",
        "CONTENT",
        "LANGUAGE",
    ];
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
    let render = |cells: &[String; 7], style: &Style| {
        shown
            .iter()
            .map(|&col| {
                let w = widths[col];
                style.apply_to(format!("{:<w$}", cells[col])).to_string()
            })
            .collect::<Vec<_>>()
            .join("  ")
    };
    let rule = shown
        .iter()
        .map(|&col| "─".repeat(widths[col]))
        .collect::<Vec<_>>()
        .join("  ");

    println!(
        "    {}",
        render(&head.map(String::from), &Style::new().dim())
    );
    println!("    {}", style(rule).dim());
    for (f, row) in media.formats.iter().zip(&rows) {
        if default.contains(&f.id.as_str()) {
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
}

pub fn hint(text: &str) {
    println!("  {}", style(text).dim());
}

/// Progress bar for one file; stays invisible until the download actually starts.
pub struct Bar(ProgressBar, std::sync::Mutex<Option<Format>>);

impl Bar {
    pub fn new(label: &str) -> Self {
        let bar = ProgressBar::hidden();
        bar.set_prefix(label.to_owned());
        Self(bar, std::sync::Mutex::new(None))
    }

    pub fn clear(&self) {
        self.0.disable_steady_tick();
        self.0.finish_and_clear();
    }

    pub fn format(&self) -> Option<Format> {
        self.1.lock().expect("progress format lock").clone()
    }

    fn start_with_target(
        &self,
        part: &str,
        total: Option<u64>,
        already: u64,
        target: ProgressDrawTarget,
    ) {
        let bar = &self.0;
        // Clear the old terminal line before disconnecting its draw target.
        // Configure the replacement while hidden, so reset cannot briefly draw
        // the previous format's size, position, or speed on the new line.
        self.clear();
        bar.set_draw_target(ProgressDrawTarget::hidden());
        bar.reset();
        let template = match total {
            Some(total) => {
                bar.set_length(total);
                "  {spinner:.cyan} {prefix:<10} {bar:24.cyan/dim} {percent:>3}% {decimal_bytes:>9} / {decimal_total_bytes:<9} {decimal_bytes_per_sec:>11}  {msg}"
            }
            None => {
                bar.unset_length();
                "  {spinner:.cyan} {prefix:<10} {decimal_bytes:>9} {decimal_bytes_per_sec:>11}  {msg}"
            }
        };
        bar.set_style(
            ProgressStyle::with_template(template)
                .expect("valid template")
                .progress_chars("━╸─")
                .tick_chars(TICK_CHARS),
        );
        // Videos that come as separate streams download their audio second.
        bar.set_message(if part == "audio" && bar.prefix() != "audio" {
            style("soundtrack").dim().to_string()
        } else {
            String::new()
        });
        bar.set_position(already);
        bar.set_draw_target(target);
        bar.force_draw();
        bar.enable_steady_tick(Duration::from_millis(100));
    }
}

impl Progress for Bar {
    fn selected(&self, format: &Format) {
        *self.1.lock().expect("progress format lock") = Some(format.clone());
    }

    fn note(&self, message: &str) {
        self.clear();
        self.0.set_draw_target(ProgressDrawTarget::hidden());
        super::ui::note(message);
    }

    fn start(&self, part: &str, total: Option<u64>, already: u64) {
        self.start_with_target(part, total, already, ProgressDrawTarget::stderr());
    }

    fn advance(&self, bytes: u64) {
        self.0.inc(bytes);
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
        let bar = Bar::new("video");
        bar.start_with_target("video", Some(41_777_368), 0, target());
        bar.advance(49_152);
        bar.0.force_draw();
        assert!(terminal.0.lock().unwrap().visible.contains("41.78 MB"));
        bar.note("Trying the available 360p stream.");
        assert!(terminal.0.lock().unwrap().visible.is_empty());
        let start = terminal.0.lock().unwrap().frames.len();
        bar.start_with_target("video", Some(7_128_005), 0, target());
        bar.advance(3_564_002);
        bar.0.force_draw();
        let state = terminal.0.lock().unwrap();
        assert!(
            state.frames[start..]
                .iter()
                .all(|frame| !frame.contains("41.78 MB"))
        );
        assert!(state.visible.contains("7.13 MB"));
        assert!(state.visible.contains("50%"));
        drop(state);
        bar.clear();
        assert!(terminal.0.lock().unwrap().visible.is_empty());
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
        assert_eq!(bitrate(832_000), "832 kb/s");
        assert_eq!(bitrate(2_176_000), "2.2 Mb/s");
    }
}
