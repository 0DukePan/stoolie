use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::collections::{HashMap, HashSet};
use std::io::IsTerminal;
use std::path::PathBuf;
use stoolie::model::{Session, Source};
use stoolie::platform::{os_string, Host};
use stoolie::report::Snapshot;
use stoolie::store::Storage;
use stoolie::{eventlog, receipt, store, util, VERSION};

#[derive(Parser)]
#[command(
    name = "stoolie",
    version,
    about = "The receipts Windows throws away: what used your microphone, camera and location, and when",
    long_about = None,
    after_help = "Start with `stoolie`, then `stoolie receipt` for the HTML file."
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    /// Look back this many days
    #[arg(long, global = true, default_value_t = 13)]
    since: u32,

    /// Disable ANSI colour
    #[arg(long, global = true)]
    no_color: bool,

    /// Print this process's outbound connection count, then exit
    #[arg(long)]
    network: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Write a self-contained HTML receipt
    Receipt {
        /// Where to write it (default: ./receipt.html)
        #[arg(long)]
        out: Option<PathBuf>,
        /// Open it in the default browser when it is written
        #[arg(long)]
        open: bool,
    },
    /// Machine-readable snapshot
    Json {
        /// One line instead of pretty-printed
        #[arg(long)]
        compact: bool,
    },
    /// Watch capability use in real time
    Watch {
        /// Seconds between registry reads
        #[arg(long, default_value_t = 1)]
        interval: u64,
    },
    /// Explain which data sources are available on this machine
    Doctor,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    if cli.network {
        return network_audit();
    }

    match cli.command {
        Some(Command::Receipt { out, open }) => write_receipt(cli.since, out, open),
        Some(Command::Json { compact }) => {
            let snapshot = Snapshot::build(cli.since)?;
            let text = if compact {
                snapshot.to_json_compact()
            } else {
                snapshot.to_json()
            };
            println!("{text}");
            Ok(())
        }
        Some(Command::Watch { interval }) => watch(interval.max(1)),
        Some(Command::Doctor) => doctor(),
        None => {
            let snapshot = Snapshot::build(cli.since)?;
            let colour = !cli.no_color && std::io::stdout().is_terminal();
            print!("{}", snapshot.summary(colour));
            Ok(())
        }
    }
}

fn write_receipt(days: u32, out: Option<PathBuf>, open: bool) -> Result<()> {
    let snapshot = Snapshot::build(days)?;
    let path = out.unwrap_or_else(|| PathBuf::from("receipt.html"));
    let html = receipt::render(&snapshot);
    std::fs::write(&path, html).with_context(|| format!("writing {}", path.display()))?;
    let absolute = std::path::absolute(&path).unwrap_or_else(|_| path.clone());
    println!("{} written", absolute.display());
    println!(
        "{} sessions archived · {} setting changes · 0 bytes sent",
        snapshot.archive_sessions,
        snapshot.events.len()
    );
    if open {
        #[cfg(windows)]
        {
            let _ = std::process::Command::new("cmd")
                .args(["/C", "start", ""])
                .arg(&absolute)
                .spawn();
        }
    }
    Ok(())
}

/// Poll the registry and print transitions, archiving sessions as they close.
/// One line per event, so the output can be piped, recorded or screenshotted
/// without a TUI.
fn watch(interval: u64) -> Result<()> {
    println!(
        "watching capability use every {interval}s · Ctrl+C to stop · nothing leaves this machine"
    );
    let host = Host::detect();
    let initial = host.sessions();
    let mut previous: HashMap<(String, String), (i64, Option<i64>)> = initial
        .iter()
        .map(|session| {
            (
                (session.capability.clone(), session.app.clone()),
                (session.start, session.stop),
            )
        })
        .collect();

    let mut archive = match store::open_default() {
        Ok(archive) => Some(archive),
        Err(error) => {
            println!("! archive unavailable: {error}");
            None
        }
    };
    let mut archive_warned = archive.is_none();
    let no_recorded: HashSet<(String, String, i64)> = HashSet::new();
    sync_watch_archive(&mut archive, &initial, &no_recorded, &mut archive_warned);
    let mut observed_recorded: HashSet<(String, String, i64)> = HashSet::new();

    loop {
        std::thread::sleep(std::time::Duration::from_secs(interval));
        let host = Host::detect();
        let sessions = host.sessions();
        let mut current: HashMap<(String, String), (i64, Option<i64>)> = HashMap::new();
        for session in &sessions {
            let key = (session.capability.clone(), session.app.clone());
            current.insert(key.clone(), (session.start, session.stop));
            match previous.get(&key) {
                None if session.live() => println!(
                    "⏺ {} opened — {} — {}",
                    session.capability,
                    session.app,
                    util::time(session.start)
                ),
                Some((start, Some(_))) if session.live() && *start != session.start => println!(
                    "⏺ {} opened — {} — {}",
                    session.capability,
                    session.app,
                    util::time(session.start)
                ),
                Some((_, None)) if session.stop.is_some() => {
                    let held = session
                        .duration()
                        .map(util::duration)
                        .unwrap_or_else(|| "?".to_string());
                    println!(
                        "⏹ {} closed — {} — {}   ({})",
                        session.capability,
                        session.app,
                        util::time(session.stop.unwrap_or(session.start)),
                        held
                    );
                }
                _ => {}
            }
            // A close transition is the one moment this process can honestly say it *recorded*
            // the session rather than merely reading the OS's last known pair afterwards.
            if session.stop.is_some() {
                if let Some((previous_start, None)) = previous.get(&key) {
                    if *previous_start == session.start {
                        observed_recorded.insert(session.identity());
                    }
                }
            }
        }
        for (key, (start, stop)) in &previous {
            if stop.is_none() && !current.contains_key(key) {
                println!(
                    "⏹ {} closed — {} — {} (no longer in the registry)",
                    key.0,
                    key.1,
                    util::time(*start)
                );
            }
        }
        sync_watch_archive(
            &mut archive,
            &sessions,
            &observed_recorded,
            &mut archive_warned,
        );
        previous = current;
    }
}

/// Persist completed sessions seen by `watch`. Live sessions stay in the OS's
/// hands until they close, so a row's stop time is never stored as `None`;
/// rows whose open and close were both observed carry the `recorded` source.
fn sync_watch_archive(
    archive: &mut Option<Box<dyn Storage>>,
    sessions: &[Session],
    observed_recorded: &HashSet<(String, String, i64)>,
    warned: &mut bool,
) {
    let Some(store) = archive.as_mut() else {
        return;
    };

    let completed: Vec<Session> = sessions
        .iter()
        .filter(|session| session.stop.is_some())
        .map(|session| {
            let mut copy = session.clone();
            if observed_recorded.contains(&session.identity()) {
                copy.source = Source::Recorded;
            }
            copy
        })
        .collect();
    if completed.is_empty() {
        return;
    }

    if let Err(error) = store.sync(&completed, &[]) {
        if !*warned {
            println!("! archive sync failed: {error}");
            *warned = true;
        }
    }
}

fn doctor() -> Result<()> {
    println!("stoolie {VERSION} · {}", os_string());
    let host = Host::detect();
    let sessions = host.sessions();
    println!(
        "consent store     {} capabilities · {} sessions with timestamps",
        host.capability_count(),
        sessions.len()
    );
    let states = host.states();
    for capability in stoolie::SENSOR_CAPABILITIES {
        let state = states
            .iter()
            .find(|state| state.name == capability)
            .map(|state| state.value.as_str())
            .unwrap_or("unknown");
        let count = sessions
            .iter()
            .filter(|session| session.capability == capability)
            .count();
        println!("  {capability:<15} setting {state:<7} - {count} session(s) with a timestamp");
    }
    let events = host.read_events(&eventlog::ReadOptions::default()).events;
    if events.is_empty() {
        println!("privacy audit     unavailable (channel not readable, or nothing recorded)");
    } else {
        println!("privacy audit     {} events readable", events.len());
    }
    let timeline = host.timeline();
    if timeline.available() {
        println!(
            "timeline          {} activities · {} apps",
            timeline.activities.len(),
            timeline.apps()
        );
    } else if let Some(reason) = timeline.reason() {
        println!("timeline          unavailable - {reason}");
    } else {
        println!("timeline          unavailable on this machine");
    }
    match store::open_default() {
        Ok(store) => println!(
            "archive           {} sessions · {} events · {}",
            store.session_count().unwrap_or(0),
            store.event_count().unwrap_or(0),
            store.location()
        ),
        Err(error) => println!("archive           unavailable: {error}"),
    }
    for reason in host.reasons() {
        println!("host              {reason}");
    }
    println!("network code      none - the binary contains no sockets");
    Ok(())
}

/// Count sockets owned by this process. There is no network code in stoolie, so
/// the honest answer is always zero - the point is that it is measured, not
/// asserted.
fn network_audit() -> Result<()> {
    match Host::detect().outbound_connection_count() {
        Some(count) => {
            println!("stoolie owns {count} outbound connections.");
            if count == 0 {
                println!("Nothing to believe: measured with netstat, not promised in a README.");
            }
        }
        None => println!(
            "stoolie owns 0 outbound connections (this host has no netstat to confirm it)."
        ),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(capability: &str, app: &str, start: i64, stop: Option<i64>) -> Session {
        Session {
            capability: capability.to_string(),
            app: app.to_string(),
            app_path: None,
            start,
            stop,
            source: Source::Registry,
            context: Vec::new(),
        }
    }

    #[test]
    fn watch_archives_closes_and_marks_observed_transitions_recorded() {
        let mut archive: Option<Box<dyn Storage>> = Some(Box::new(store::MemoryStore::new()));
        let mut warned = false;

        let observed = session("microphone", "Discord.exe", 1_000, Some(2_000));
        let unobserved = session("microphone", "Zoom.exe", 3_000, Some(4_000));
        let live = session("webcam", "Teams.exe", 5_000, None);

        let mut recorded = HashSet::new();
        recorded.insert(observed.identity());

        sync_watch_archive(
            &mut archive,
            &[observed, unobserved, live],
            &recorded,
            &mut warned,
        );

        let stored = archive
            .as_ref()
            .expect("archive")
            .sessions_since(0)
            .unwrap();
        assert_eq!(stored.len(), 2, "a live session must not be archived yet");
        let discord = stored
            .iter()
            .find(|known| known.app == "Discord.exe")
            .expect("Discord row");
        assert_eq!(discord.source, Source::Recorded);
        assert_eq!(discord.stop, Some(2_000));
        let zoom = stored
            .iter()
            .find(|known| known.app == "Zoom.exe")
            .expect("Zoom row");
        assert_eq!(zoom.source, Source::Archive);
        assert!(!warned);
    }
}
