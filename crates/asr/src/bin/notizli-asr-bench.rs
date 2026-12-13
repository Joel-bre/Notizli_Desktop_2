//! Speed and accuracy check of on-device transcription.
//!
//!   notizli-asr-bench <recording.webm|.wav> [--lang any|sg] [--backend cpu|coreml|directml]
//!       [--threads N] [--models DIR] [--no-speakers] [--sides] [--compare browser.json]
//!       [--out result.json]
//!
//! Prints how fast it ran (times real time), the peak memory and, with
//! --compare, how many words differ from the website's transcript of the same
//! file. Writes the transcript and the numbers to --out (default:
//! <recording>.<lang>.<backend>.json). Nothing is sent anywhere.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use notizli_asr::{audio, pipeline, Backend, Engine, EngineConfig, Language};

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1).cloned())
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(input) = args.first().filter(|a| !a.starts_with("--")).map(PathBuf::from) else {
        return Err("usage: notizli-asr-bench <recording> [--lang any|sg] [--backend cpu|coreml|directml] [--threads N] [--models DIR] [--no-speakers] [--sides] [--compare ref.json] [--out out.json]".into());
    };
    let language = match arg(&args, "--lang").as_deref() {
        Some("sg") | Some("swiss-german") => Language::SwissGerman,
        _ => Language::Any,
    };
    let backend = arg(&args, "--backend").map_or(Some(Backend::Cpu), |b| Backend::parse(&b)).ok_or("unknown backend")?;
    let threads: usize = arg(&args, "--threads").and_then(|t| t.parse().ok()).unwrap_or(0);
    let models = arg(&args, "--models").map(PathBuf::from).unwrap_or_else(default_models);
    let speakers = !args.iter().any(|a| a == "--no-speakers");
    let sides = args.iter().any(|a| a == "--sides");

    let peak = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let sampler = {
        let (peak, stop) = (peak.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut sys = sysinfo::System::new();
            let pid = sysinfo::get_current_pid().ok();
            while !stop.load(Ordering::Relaxed) {
                if let Some(pid) = pid {
                    sys.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), true);
                    if let Some(p) = sys.process(pid) {
                        peak.fetch_max(p.memory(), Ordering::Relaxed);
                    }
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        })
    };

    println!("Notizli on-device transcription check");
    println!("  file      {}", input.display());
    println!("  language  {}", language.as_str());
    println!("  runs on   {backend:?}{}", if threads > 0 { format!(", {threads} threads") } else { String::new() });
    println!("  computer  {} {}, {} logical processors", std::env::consts::OS, std::env::consts::ARCH, std::thread::available_parallelism().map_or(0, |n| n.get()));

    let t = Instant::now();
    let audio = audio::load(&input).map_err(|e| e.to_string())?;
    let read_s = t.elapsed().as_secs_f64();
    println!("  length    {:.1} min, {} channel(s) (read in {read_s:.1} s)", audio.seconds() / 60.0, audio.channels.len());

    let t = Instant::now();
    let mut engine = Engine::load(&models, EngineConfig { language, backend, threads, speakers }).map_err(|e| e.to_string())?;
    let load_s = t.elapsed().as_secs_f64();
    std::thread::sleep(Duration::from_millis(400));
    println!("  models    loaded in {load_s:.1} s ({:.0} MB in memory)", peak.load(Ordering::Relaxed) as f64 / 1e6);

    // --probe N: one piece of the first N seconds straight into the speech model, then stop.
    if let Some(n) = arg(&args, "--probe").and_then(|n| n.parse::<usize>().ok()) {
        let mono = audio.mono();
        let piece = &mono[..(n * notizli_asr::SR).min(mono.len())];
        let t = Instant::now();
        let r = engine.parakeet.transcribe(piece).map_err(|e| e.to_string())?;
        println!("  probe     {n} s -> {} words in {:.2} s", r.words.len(), t.elapsed().as_secs_f64());
        return Ok(());
    }
    let cancel = AtomicBool::new(false);
    let last = std::cell::Cell::new(-1i32);
    let progress = |p: f64| {
        let pct = (p * 100.0) as i32;
        if pct / 10 != last.get() / 10 {
            last.set(pct);
            eprint!("\r  working   {pct:>3}%");
        }
    };
    let out = pipeline::transcribe(
        &mut engine,
        &audio,
        &pipeline::Options { language, sides, speakers, progress: &progress, cancel: &cancel },
    )
    .map_err(|e| e.to_string())?;
    eprintln!();
    stop.store(true, Ordering::Relaxed);
    let _ = sampler.join();

    let s = &out.stats;
    let speed = s.audio_s / (s.total_ms / 1000.0);
    let hour_min = 60.0 / speed;
    println!();
    println!("RESULT");
    println!("  speed     {speed:.1}x real time: one hour of meeting takes about {hour_min:.1} minutes");
    println!("  time      {:.1} s in all: speech model {:.1} s, pause detection {:.1} s, speakers {:.1} s", s.total_ms / 1000.0, s.asr_ms / 1000.0, s.vad_ms / 1000.0, s.diar_ms / 1000.0);
    println!("  memory    {:.0} MB at the peak", peak.load(Ordering::Relaxed) as f64 / 1e6);
    println!("  lines     {} ({} speech pieces, {} retried, {} helped)", out.lines.len(), s.blocks, s.retries, s.retries_helped);
    let mut who: Vec<&str> = out.lines.iter().map(|l| l.who.as_str()).collect();
    who.sort_unstable();
    who.dedup();
    println!("  speakers  {}{}", who.join(", "), if s.speakers_failed { " (speaker separation failed)" } else { "" });

    let mut compare = serde_json::Value::Null;
    if let Some(reference) = arg(&args, "--compare") {
        let r: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&reference).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        let ref_text: String = r["segments"]
            .as_array()
            .map(|a| a.iter().map(|s| s["heard"].as_str().or(s["text"].as_str()).unwrap_or("")).collect::<Vec<_>>().join(" "))
            .unwrap_or_default();
        let ours: String = out.lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join(" ");
        let (a, b) = (words(&ref_text), words(&ours));
        let d = edit_distance(&a, &b);
        let pct = 100.0 * d as f64 / a.len().max(1) as f64;
        println!("  website   {d} of {} words differ from the website's transcript ({pct:.1}%)", a.len());
        compare = serde_json::json!({ "reference": reference, "ref_words": a.len(), "our_words": b.len(), "differences": d, "percent": pct });
    }

    let out_path = arg(&args, "--out").map(PathBuf::from).unwrap_or_else(|| {
        let mut p = input.clone().into_os_string();
        p.push(format!(".{}.{}.json", language.as_str(), format!("{backend:?}").to_lowercase()));
        PathBuf::from(p)
    });
    let json = serde_json::json!({
        "file": input.display().to_string(),
        "language": language.as_str(),
        "backend": format!("{backend:?}"),
        "threads": threads,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "cpus": std::thread::available_parallelism().map_or(0, |n| n.get()),
        "load_s": load_s,
        "speed_x_real_time": speed,
        "peak_mb": peak.load(Ordering::Relaxed) as f64 / 1e6,
        "stats": out.stats,
        "compare": compare,
        "lines": out.lines,
        "utterances": out.utterances(),
    });
    std::fs::write(&out_path, serde_json::to_string_pretty(&json).unwrap()).map_err(|e| e.to_string())?;
    println!("  saved     {}", out_path.display());
    Ok(())
}

/// Next to the program, then the app's own model folder.
fn default_models() -> PathBuf {
    let here = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("models")));
    if let Some(h) = here.filter(|h| h.exists()) {
        return h;
    }
    notizli_asr::models::default_dir()
}

fn words(s: &str) -> Vec<String> {
    s.split_whitespace()
        .map(|w| w.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect::<String>())
        .filter(|w| !w.is_empty())
        .collect()
}

fn edit_distance(a: &[String], b: &[String]) -> usize {
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.iter().enumerate() {
        let mut cur = vec![i + 1; b.len() + 1];
        for (j, y) in b.iter().enumerate() {
            cur[j + 1] = (prev[j] + usize::from(x != y)).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        prev = cur;
    }
    prev[b.len()]
}
