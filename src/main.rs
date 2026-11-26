mod api;

use anyhow::{Context, Result, bail};
use api::{Scraper, parse_target, sanitize_filename, track_label};
use clap::Parser;
use futures_util::stream::{self, StreamExt};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use tokio::sync::Semaphore;

#[derive(Debug, Parser)]
#[command(name = "spotisaver", version, about = "download tracks/playlists via spotisaver.net")]
struct Cli {
    url: String,

    #[arg(short, long, default_value = "downloads", help = "output directory")]
    out: PathBuf,

    #[arg(short, long, help = "list tracks only without downloading")]
    list: bool,

    #[arg(long, help = "dump raw json with --list")]
    json: bool,

    #[arg(short, long, help = "1-based tracks/ranges to grab, e.g. 1,3-5")]
    tracks: Option<String>,

    #[arg(short, long, default_value_t = 3, help = "parallel track downloads")]
    concurrency: usize,

    #[arg(long, help = "use spotisaver server-side zip instead of individual mp3s")]
    zip: bool,

    #[arg(short, long, help = "overwrite existing files")]
    force: bool,

    #[arg(long, default_value = "en", help = "site lang (en, es, de, ru)")]
    lang: String,
}

#[tokio::main]
async fn main() -> ExitCode {
    if let Err(err) = run().await {
        eprintln!("error: {err:#}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

async fn run() -> Result<()> {
    let cli = Cli::parse();
    if cli.concurrency == 0 {
        bail!("--concurrency has to be >= 1");
    }

    let target = parse_target(&cli.url)?;
    let client = Scraper::connect(&cli.lang).await?;

    eprintln!("fetching metadata...");
    let data = client.get_playlist(&target).await?;
    let info = &data["playlist_info"];
    let tracks = data["tracks"]
        .as_array()
        .filter(|a| !a.is_empty())
        .context("no tracks returned")?;

    if cli.list {
        if cli.json {
            println!("{}", serde_json::to_string_pretty(&data)?);
        } else {
            println!("{} ({} tracks)", info["name"].as_str().unwrap_or("Untitled"), tracks.len());
            for (i, t) in tracks.iter().enumerate() {
                let dur = t["duration_ms"].as_u64().map(fmt_dur).unwrap_or_else(|| "--:--".into());
                println!("  {:>3}. {} [{}]", i + 1, track_label(t), dur);
            }
        }
        return Ok(());
    }

    let picked: Vec<_> = match cli.tracks.as_deref() {
        Some(spec) => pick_tracks(spec, tracks.len())?.into_iter().map(|i| tracks[i].clone()).collect(),
        None => tracks.clone(),
    };

    if cli.zip {
        tokio::fs::create_dir_all(&cli.out).await?;
        let p = client.download_zip(info, &picked, &cli.out, cli.force).await?;
        println!("{}", p.display());
        return Ok(());
    }

    let single = tracks.len() == 1 || info["type"].as_str() == Some("track");
    let out_dir = if single {
        cli.out.clone()
    } else {
        let sub = info["name"]
            .as_str()
            .map(sanitize_filename)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "playlist".into());
        cli.out.join(sub)
    };
    tokio::fs::create_dir_all(&out_dir).await?;

    let total = picked.len();
    eprintln!("downloading {total} track(s) -> {}", out_dir.display());

    let sem = Arc::new(Semaphore::new(cli.concurrency));
    let results: Vec<Result<PathBuf>> = stream::iter(picked.into_iter().enumerate())
        .map(|(idx, track)| {
            let client = Arc::clone(&client);
            let sem = Arc::clone(&sem);
            let info = info.clone();
            let out_dir = out_dir.clone();
            let force = cli.force;
            async move {
                let _permit = sem.acquire_owned().await.unwrap();
                eprintln!("[{}/{}] downloading: {}", idx + 1, total, track_label(&track));
                let saved = client.download_track(&track, &info, &out_dir, force).await?;
                eprintln!("[{}/{}] saved: {}", idx + 1, total, saved.display());
                Ok(saved)
            }
        })
        .buffer_unordered(cli.concurrency)
        .collect()
        .await;

    let mut bad = 0usize;
    for r in results {
        match r {
            Ok(p) => println!("{}", p.display()),
            Err(e) => {
                bad += 1;
                eprintln!("track failed: {e:#}");
            }
        }
    }
    if bad > 0 {
        bail!("{bad}/{total} track(s) failed");
    }
    Ok(())
}

fn pick_tracks(spec: &str, max_len: usize) -> Result<Vec<usize>> {
    let mut picked = BTreeSet::new();
    for part in spec.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if let Some((a, b)) = part.split_once('-') {
            let start: usize = a.trim().parse().context("bad range start")?;
            let end: usize = b.trim().parse().context("bad range end")?;
            if start == 0 || end == 0 || start > end || end > max_len {
                bail!("bad track range '{part}' (1..={max_len})");
            }
            for i in start..=end {
                picked.insert(i - 1);
            }
        } else {
            let n: usize = part.parse().context("bad track number")?;
            if n == 0 || n > max_len {
                bail!("track #{n} out of range (1..={max_len})");
            }
            picked.insert(n - 1);
        }
    }
    if picked.is_empty() {
        bail!("no tracks selected");
    }
    Ok(picked.into_iter().collect())
}

fn fmt_dur(ms: u64) -> String {
    let s = ms / 1000;
    format!("{}:{:02}", s / 60, s % 60)
}

#[cfg(test)]
mod tests {
    use super::pick_tracks;

    #[test]
    fn ranges_work() {
        assert_eq!(pick_tracks("1, 3-5, 2", 6).unwrap(), vec![0, 1, 2, 3, 4]);
        assert!(pick_tracks("0", 5).is_err());
        assert!(pick_tracks("4-2", 5).is_err());
        assert!(pick_tracks("6", 5).is_err());
    }
}
