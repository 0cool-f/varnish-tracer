mod child;
mod config;
mod dryrun;
mod exporter;
mod key;
mod metrics;
mod ncsa;
mod otlp;
mod record;
mod red;
mod span;
mod text;

use clap::Parser;
use exporter::{Counters, SHUTDOWN_GRACE, Shutdown};
use ncsa::Line;
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;
use std::io::{self, BufRead, BufReader};
use std::net::TcpListener;
use std::process::{ExitCode, ExitStatus};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{RecvTimeoutError, SyncSender, TrySendError, channel, sync_channel};
use std::time::{Duration, Instant};

/// A `varnishncsa` that exits with code 0 after running this long is started again; an earlier exit ends the process.
const RESTART_MIN_UPTIME: Duration = Duration::from_secs(5);

/// Everything the configuration can get wrong, checked before anything starts.
struct Settings {
    exporter: exporter::Config,
    key: Option<key::Key>,
    metrics: Option<TcpListener>,
    red: Option<Arc<red::Red>>,
}

fn settings(cli: &config::Cli) -> Result<Settings, String> {
    let endpoint = cli.endpoint()?;
    let headers = cli.header_pairs()?;
    let compression = cli.compression()?;
    let ca_certificates = cli.ca_certificates()?;
    let key = if cli.stdin {
        None
    } else {
        Some(key::Key::load(&cli.key_file)?)
    };
    let metrics = cli
        .metrics_listen
        .map(|addr| {
            TcpListener::bind(addr).map_err(|err| format!("metrics listener {addr}: {err}"))
        })
        .transpose()?;
    if cli.red_metrics && (cli.stdin || metrics.is_none()) {
        return Err("--red-metrics needs --metrics-listen and cannot be used with --stdin".into());
    }
    Ok(Settings {
        exporter: exporter::Config {
            endpoint,
            headers,
            batch_size: cli.batch_size as usize,
            batch_timeout: Duration::from_millis(cli.batch_timeout_ms),
            export_timeout: Duration::from_millis(cli.export_timeout_ms),
            service_name: cli.service_name.clone(),
            resource_attributes: cli.resource_attributes(),
            compression,
            ca_certificates,
            dry_run: cli.dry_run,
        },
        key,
        metrics,
        red: cli.red_metrics.then(Arc::default),
    })
}

fn main() -> ExitCode {
    let cli = config::Cli::parse();
    let settings = match settings(&cli) {
        Ok(settings) => settings,
        Err(err) => {
            eprintln!("varnish-tracer: invalid configuration: {err}");
            return ExitCode::from(2);
        }
    };
    let counters = Arc::new(Counters::default());
    let shutdown = Arc::new(Shutdown::new());
    let slot = child::Slot::default();
    let red_slot = child::Slot::default();

    if let Some(listener) = settings.metrics {
        metrics::spawn(listener, counters.clone(), settings.red.clone());
    }
    let (tx, rx) = sync_channel(cli.queue_size as usize);
    // The exporter thread owns `exporter_done`; the receiver disconnects when the thread ends.
    let (exporter_done, exporter_ended) = channel::<()>();
    {
        let (counters, shutdown) = (counters.clone(), shutdown.clone());
        let exporter_cfg = settings.exporter;
        std::thread::spawn(move || {
            let _exporter_done = exporter_done;
            exporter::run(rx, exporter_cfg, &counters, &shutdown);
        });
    }

    let mut child_status = None;
    let mut stop_requested = false;
    if let Some(key) = settings.key {
        install_signal_handler(shutdown.clone(), vec![slot.clone(), red_slot.clone()]);
        let mut spawned = match ncsa::spawn(&cli.varnishncsa, &cli.instance, &key) {
            Ok(c) => c,
            Err(err) => {
                eprintln!("varnish-tracer: cannot start {}: {err}", cli.varnishncsa);
                return ExitCode::from(2);
            }
        };
        let mut started = Instant::now();
        let stopping = Arc::new(AtomicBool::new(false));
        let mut child = track(&spawned, &slot, &shutdown, &stopping);
        let red_thread = match settings.red {
            None => None,
            Some(red) => {
                let (binary, instance) = (cli.varnishncsa.clone(), cli.instance.clone());
                match start_red(
                    move || red::spawn(&binary, &instance),
                    red,
                    &red_slot,
                    stopping.clone(),
                    shutdown.clone(),
                    slot.clone(),
                    counters.clone(),
                ) {
                    Ok(thread) => Some(thread),
                    Err(err) => {
                        eprintln!("varnish-tracer: cannot start {}: {err}", cli.varnishncsa);
                        child::stop(&slot);
                        return ExitCode::from(2);
                    }
                }
            }
        };
        loop {
            let stderr = spawned.stderr.take().expect("stderr is piped");
            let stderr_counters = counters.clone();
            let stderr_thread = std::thread::spawn(move || {
                ncsa::forward_stderr(BufReader::new(stderr), &stderr_counters);
            });
            let stdout = spawned.stdout.take().expect("stdout is piped");
            let eof = pump(BufReader::new(stdout), &tx, &counters, cli.include_query);
            // A read error or a dead exporter ends the pump while varnishncsa may still be running
            let status = match spawned.try_wait() {
                Ok(Some(status)) => Ok(status),
                Ok(None) => {
                    child::stop(&slot);
                    spawned.wait()
                }
                Err(err) => Err(err),
            };
            child.mark_reaped();
            let _ = stderr_thread.join();
            if eof && !stopping.load(Relaxed) && restartable(&status, started, &shutdown) {
                counters.ncsa_restarts.fetch_add(1, Relaxed);
                eprintln!("varnish-tracer: varnishncsa exited with code 0, starting it again");
                match ncsa::spawn(&cli.varnishncsa, &cli.instance, &key) {
                    Ok(c) => {
                        spawned = c;
                        started = Instant::now();
                        child = track(&spawned, &slot, &shutdown, &stopping);
                        continue;
                    }
                    Err(err) => {
                        eprintln!("varnish-tracer: cannot start {}: {err}", cli.varnishncsa)
                    }
                }
            }
            child_status = Some(status);
            break;
        }
        stop_requested = shutdown.get().is_some();
        // Nothing is read any more, so the queued spans get the same bounded, retry-free flush as on a signal
        let _ = shutdown.set(Instant::now());
        stopping.store(true, Relaxed);
        child::stop(&red_slot);
        if let Some(thread) = red_thread {
            let _ = thread.join();
        }
    } else {
        let _ = pump(
            BufReader::new(std::io::stdin().lock()),
            &tx,
            &counters,
            cli.include_query,
        );
    }

    drop(tx);
    wait_for_exporter(&exporter_ended, &shutdown, &counters);

    match child_status {
        None => ExitCode::SUCCESS,
        Some(Ok(status)) if stop_requested => {
            eprintln!("varnish-tracer: stopped, varnishncsa {status}");
            ExitCode::SUCCESS
        }
        Some(Ok(status)) => {
            eprintln!("varnish-tracer: varnishncsa exited: {status}");
            ExitCode::FAILURE
        }
        Some(Err(err)) => {
            eprintln!("varnish-tracer: waiting for varnishncsa failed: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Waits for the exporter to finish its flush; after shutdown it gives up shortly after the grace period
/// and counts the spans it still holds or has queued as `dropped_export`.
fn wait_for_exporter(
    ended: &std::sync::mpsc::Receiver<()>,
    shutdown: &Shutdown,
    counters: &Counters,
) {
    let limit = SHUTDOWN_GRACE + Duration::from_millis(500);
    loop {
        match ended.recv_timeout(Duration::from_millis(100)) {
            Err(RecvTimeoutError::Timeout) => {
                if shutdown.get().is_some_and(|at| at.elapsed() >= limit) {
                    let lost = counters.abandon();
                    eprintln!(
                        "varnish-tracer: exporter still busy, exiting with {lost} spans dropped"
                    );
                    exporter::report(counters);
                    return;
                }
            }
            _ => return,
        }
    }
}

fn install_signal_handler(shutdown: Arc<Shutdown>, slots: Vec<child::Slot>) {
    let mut signals = Signals::new([SIGTERM, SIGINT]).expect("signal handler");
    std::thread::spawn(move || {
        for _ in signals.forever() {
            let _ = shutdown.set(Instant::now());
            slots.iter().for_each(child::stop);
        }
    });
}

/// Publishes a freshly spawned child to the signal handler; a shutdown or stop requested before that reaches it too.
fn track(
    spawned: &std::process::Child,
    slot: &child::Slot,
    shutdown: &Shutdown,
    stopping: &AtomicBool,
) -> Arc<child::Child> {
    let child = Arc::new(child::Child::new(spawned.id()));
    slot.set(child.clone());
    if shutdown.get().is_some() || stopping.load(Relaxed) {
        child::stop(slot);
    }
    child
}

/// Whether an exited `varnishncsa` is started again: it exited with code 0, after `RESTART_MIN_UPTIME`, unasked.
fn restartable(status: &io::Result<ExitStatus>, started: Instant, shutdown: &Shutdown) -> bool {
    shutdown.get().is_none()
        && started.elapsed() >= RESTART_MIN_UPTIME
        && status.as_ref().is_ok_and(ExitStatus::success)
}

/// Feeds the request metrics from the second varnishncsa, started with `start` and again after a restartable exit;
/// any other exit stops the main one too, so the process ends with a failure instead of serving frozen metrics.
fn start_red(
    start: impl Fn() -> io::Result<std::process::Child> + Send + 'static,
    red: Arc<red::Red>,
    red_slot: &child::Slot,
    stopping: Arc<AtomicBool>,
    shutdown: Arc<Shutdown>,
    main_slot: child::Slot,
    counters: Arc<Counters>,
) -> io::Result<std::thread::JoinHandle<()>> {
    let mut spawned = start()?;
    let red_slot = red_slot.clone();
    Ok(std::thread::spawn(move || {
        loop {
            let started = Instant::now();
            let red_child = track(&spawned, &red_slot, &shutdown, &stopping);
            let stderr = spawned.stderr.take().expect("stderr is piped");
            let stdout = spawned.stdout.take().expect("stdout is piped");
            let stderr_counters = counters.clone();
            let stderr_thread = std::thread::spawn(move || {
                ncsa::forward_stderr(BufReader::new(stderr), &stderr_counters);
            });
            let eof = red::pump(BufReader::new(stdout), &red);
            // A read error ends the pump while varnishncsa may still be running
            let status = match spawned.try_wait() {
                Ok(Some(status)) => Ok(status),
                Ok(None) => {
                    child::stop(&red_slot);
                    spawned.wait()
                }
                Err(err) => Err(err),
            };
            red_child.mark_reaped();
            let _ = stderr_thread.join();
            if stopping.load(Relaxed) || shutdown.get().is_some() {
                return;
            }
            if eof && restartable(&status, started, &shutdown) {
                counters.ncsa_restarts.fetch_add(1, Relaxed);
                eprintln!(
                    "varnish-tracer: request varnishncsa exited with code 0, starting it again"
                );
                match start() {
                    Ok(c) => {
                        spawned = c;
                        continue;
                    }
                    Err(err) => {
                        eprintln!("varnish-tracer: cannot start the request varnishncsa: {err}")
                    }
                }
            } else {
                match status {
                    Ok(status) => eprintln!("varnish-tracer: request varnishncsa exited: {status}"),
                    Err(err) => eprintln!(
                        "varnish-tracer: waiting for the request varnishncsa failed: {err}"
                    ),
                }
            }
            // Set before the stop, so a main varnishncsa that is being started again is stopped by `track`
            stopping.store(true, Relaxed);
            child::stop(&main_slot);
            return;
        }
    }))
}

/// Reads JSON lines until EOF, queueing spans without ever blocking; true when it stopped at EOF.
fn pump(
    mut reader: impl BufRead,
    tx: &SyncSender<otlp::Span>,
    counters: &Counters,
    include_query: bool,
) -> bool {
    let mut line = Vec::new();
    loop {
        match ncsa::read_line(&mut reader, &mut line) {
            Ok(Line::Eof) => return true,
            Ok(Line::Complete) => {}
            Ok(Line::TooLong) => {
                counters.malformed.fetch_add(1, Relaxed);
                continue;
            }
            Err(err) => {
                eprintln!("varnish-tracer: read error: {err}");
                return false;
            }
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let Some(record) = record::parse(&line) else {
            counters.malformed.fetch_add(1, Relaxed);
            continue;
        };
        // Counted before the send, so the exporter never decrements a span that is not counted yet
        counters.queued.fetch_add(1, Relaxed);
        match tx.try_send(span::to_span(&record, include_query)) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                counters.queued.fetch_sub(1, Relaxed);
                counters.dropped_queue.fetch_add(1, Relaxed);
            }
            Err(TrySendError::Disconnected(_)) => {
                counters.queued.fetch_sub(1, Relaxed);
                return false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::sync_channel;

    #[test]
    fn pump_counts_malformed_and_drops_when_full() {
        let good =
            r#"{"tp":"00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01","start":"1.5"}"#;
        let input = format!("{good}\n\nnot json\n{good}\n{good}\n");
        let (tx, rx) = sync_channel(2);
        let counters = Counters::default();
        pump(input.as_bytes(), &tx, &counters, false);
        assert_eq!(rx.try_iter().count(), 2);
        assert_eq!(counters.malformed.load(Relaxed), 1);
        assert_eq!(counters.dropped_queue.load(Relaxed), 1);
    }

    #[test]
    fn pump_survives_invalid_utf8_and_counts_long_lines() {
        let mut input = br#"{"tp":"00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01","start":"1.5","path":"/a"#.to_vec();
        input.extend(b"\xff\"}\n");
        input.extend(vec![b'x'; ncsa::MAX_LINE_BYTES + 1]);
        input.push(b'\n');
        let (tx, rx) = sync_channel(4);
        let counters = Counters::default();
        pump(input.as_slice(), &tx, &counters, false);
        assert_eq!(rx.try_iter().count(), 1);
        assert_eq!(counters.malformed.load(Relaxed), 1);
    }

    #[test]
    fn giving_up_on_the_exporter_counts_the_spans_it_still_holds() {
        let counters = Counters::default();
        counters.held.store(4, Relaxed);
        counters.queued.store(6, Relaxed);
        // The sender is never dropped, so the exporter looks busy for ever
        let (_exporter_done, ended) = channel::<()>();
        let shutdown = Shutdown::new();
        let long_ago = Instant::now() - SHUTDOWN_GRACE - Duration::from_secs(1);
        shutdown.set(long_ago).unwrap();
        let started = Instant::now();
        wait_for_exporter(&ended, &shutdown, &counters);
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(counters.dropped_export.load(Relaxed), 10);
        assert_eq!(counters.held.load(Relaxed), 0);
        assert_eq!(counters.queued.load(Relaxed), 0);
    }

    #[test]
    fn pump_tracks_the_queue_length() {
        let good =
            r#"{"tp":"00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01","start":"1.5"}"#;
        let input = format!("{good}\n{good}\n{good}\n");
        let (tx, rx) = sync_channel(2);
        let counters = Counters::default();
        pump(input.as_bytes(), &tx, &counters, false);
        assert_eq!(counters.queued.load(Relaxed), 2);
        assert_eq!(counters.dropped_queue.load(Relaxed), 1);
        drop(rx);
        pump(input.as_bytes(), &tx, &counters, false);
        assert_eq!(counters.queued.load(Relaxed), 2);
    }
}
