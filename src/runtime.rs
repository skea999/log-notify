//! Daemon runtime: config state, watcher, queue/worker, and reload.

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Instant;

use signal_hook::consts::signal::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

use crate::config::{self, Config};
use crate::cooldown::CooldownSet;
use crate::lock::Lock;
use crate::notify::{
    self, DeliveryState, DroppedLog, DroppedLogPolicy, DryRunNotifier, EventQueue,
    NotificationEvent, Notifier, QueueError, SystemSleep, Worker, ZbusNotifier, one_line,
};
use crate::watch::{ShutdownHandle, TailedLine, Wake, Watcher};

/// Runtime flags derived from the CLI.
#[derive(Debug, Clone, Copy, Default)]
pub struct RuntimeOptions {
    /// Print matches instead of notifying.
    pub dry_run: bool,
    /// Exit after the first processed match.
    pub once: bool,
    /// Add tail-debug lines.
    pub verbose: bool,
}

/// Owns the daemon state for one process lifetime.
#[derive(Debug)]
pub struct Runtime {
    config_path: Option<PathBuf>,
    options: RuntimeOptions,
    config: Config,
    active: Vec<usize>,
    paths: Vec<PathBuf>,
    watcher: Watcher,
    dropped: Arc<DroppedLog>,
    cooldowns: CooldownSet,
    server: Option<Server>,
    queue_path: Option<PathBuf>,
    panic_flag: Arc<AtomicBool>,
    delivery: Arc<DeliveryState>,
    dry_run: DryRunNotifier,
    zbus: ZbusNotifier,
    _lock: Lock,
}

#[derive(Debug)]
struct Server {
    queue: Arc<EventQueue>,
    worker: Worker,
}

fn dropped_policy(general: &config::General) -> DroppedLogPolicy {
    DroppedLogPolicy {
        max_bytes: general.dropped_log_max_bytes,
        backups: general.dropped_log_backups,
    }
}

impl Runtime {
    /// Load config, acquire the lock, and build the watcher and worker.
    pub fn new(
        config_path: Option<PathBuf>,
        options: RuntimeOptions,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let config = config::load_from(config_path.as_deref())?;
        let active = active_indices(&config);
        if active.is_empty() {
            return Err("no enabled [[source]] entries".into());
        }
        let paths = source_paths(&config, &active);
        let lock = Lock::acquire_default()?;
        let watcher = Watcher::new(&paths, config.general.line_cap_bytes)?;
        if let Some((first, second)) = duplicate_source_identity(&watcher) {
            return Err(format!(
                "sources {} and {} resolve to the same file",
                first.display(),
                second.display()
            )
            .into());
        }
        install_signal_handlers(&watcher)?;
        let dropped = if options.dry_run {
            Arc::new(DroppedLog::stderr())
        } else {
            let dropped = DroppedLog::open_with_policy(
                &config.general.dropped_log,
                dropped_policy(&config.general),
            );
            if let Some(collision) = dropped_collision(&dropped, &paths) {
                return Err(
                    format!("general.dropped_log aliases source {}", collision.display()).into(),
                );
            }
            Arc::new(dropped.secure())
        };
        let cooldowns = CooldownSet::new(cooldown_secs(&config, &active));
        let panic_flag = Arc::new(AtomicBool::new(false));
        let delivery = Arc::new(DeliveryState::default());
        let queue_path = if options.dry_run || options.once {
            None
        } else {
            Some(EventQueue::default_path()?)
        };
        let server = start_server(
            options,
            &config,
            &active,
            &dropped,
            queue_path.as_deref(),
            watcher.shutdown_handle(),
            Arc::clone(&panic_flag),
            Arc::clone(&delivery),
        )?;

        Ok(Self {
            config_path,
            options,
            config,
            active,
            paths,
            watcher,
            dropped,
            cooldowns,
            server,
            queue_path,
            panic_flag,
            delivery,
            dry_run: DryRunNotifier,
            zbus: ZbusNotifier::default(),
            _lock: lock,
        })
    }

    /// Run until shutdown or `--once` completion.
    pub fn run(mut self) -> Result<(), Box<dyn std::error::Error>> {
        loop {
            self.print_warnings();
            let wake = self.watcher.wait()?;
            self.print_warnings();

            if self.panic_flag.load(Ordering::Acquire) {
                self.stop_server();
                return Err("notifier worker panicked".into());
            }
            if let Some(path) = self.dropped_identity_collision() {
                self.stop_server();
                return Err(
                    format!("general.dropped_log aliases source {}", path.display()).into(),
                );
            }

            match wake {
                Wake::Shutdown => break,
                Wake::Idle => {}
                Wake::Reload => self.reload(),
                Wake::Lines(lines) => {
                    if self.process_lines(lines)? {
                        break;
                    }
                }
            }
        }
        self.stop_server();
        Ok(())
    }

    fn process_lines(
        &mut self,
        lines: Vec<TailedLine>,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        let stopped = AtomicBool::new(false);
        for tailed in lines {
            let Some(event) = self.matched_event(&tailed) else {
                continue;
            };
            log_event(&event);

            if self.options.dry_run {
                if let Err(error) = self.dry_run.notify(&event, 0) {
                    eprintln!("log-notify: dry-run failed: {error}");
                }
            } else if self.options.once {
                let delivered = notify::deliver_event(
                    &mut self.zbus,
                    self.dropped.as_ref(),
                    &SystemSleep,
                    event,
                    0,
                    &stopped,
                );
                match delivered {
                    notify::Delivery::Delivered(_) => {}
                    notify::Delivery::Dropped => {
                        return Err("notification was not delivered".into());
                    }
                    notify::Delivery::DroppedUnlogged => {
                        return Err(
                            "notification was not delivered and its dropped record was not persisted"
                                .into(),
                        );
                    }
                }
            } else if let Some(server) = self.server.as_ref() {
                server.queue.push(event);
            }

            if self.options.once {
                self.stop_server();
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn matched_event(&mut self, tailed: &TailedLine) -> Option<NotificationEvent> {
        let source_index = *self.active.get(tailed.source)?;
        let captures = {
            let source = self.config.sources.get(source_index)?;
            source.compiled.captures(&tailed.line.text)?
        };
        if !self.cooldowns.should_emit(tailed.source, Instant::now()) {
            return None;
        }
        let source = self.config.sources.get(source_index)?;
        let rendered = source.compiled.render(&tailed.line.text, &captures);
        let mut body = rendered.body;
        if tailed.line.truncated {
            body.push_str(" [truncated]");
        }
        Some(NotificationEvent {
            source: tailed.source,
            source_path: source.path.clone(),
            summary: rendered.summary,
            body,
            urgency: source.urgency,
        })
    }

    fn reload(&mut self) {
        if self.options.verbose {
            eprintln!("log-notify: reloading config");
        }
        match config::load_from(self.config_path.as_deref()) {
            Ok(new_config) => {
                let new_active = active_indices(&new_config);
                if new_active.is_empty() {
                    eprintln!("log-notify: reload rejected: no enabled sources");
                    return;
                }
                let new_paths = source_paths(&new_config, &new_active);
                if let Some((first, second)) = duplicate_path_identity(&new_paths) {
                    eprintln!(
                        "log-notify: reload rejected: sources {} and {} resolve to the same file",
                        first.display(),
                        second.display()
                    );
                    return;
                }
                let same_paths = new_paths == self.paths;
                let same_dropped = new_config.general.dropped_log
                    == self.config.general.dropped_log
                    && new_config.general.dropped_log_max_bytes
                        == self.config.general.dropped_log_max_bytes
                    && new_config.general.dropped_log_backups
                        == self.config.general.dropped_log_backups;
                let same_capacities =
                    capacities(&new_config, &new_active) == capacities(&self.config, &self.active);
                let new_dropped = if same_dropped || self.options.dry_run {
                    None
                } else {
                    let dropped = DroppedLog::open_with_policy(
                        &new_config.general.dropped_log,
                        dropped_policy(&new_config.general),
                    );
                    if let Some(collision) = dropped_collision(&dropped, &new_paths) {
                        eprintln!(
                            "log-notify: reload rejected: dropped log aliases source {}",
                            collision.display()
                        );
                        return;
                    }
                    Some(Arc::new(dropped.secure()))
                };
                if let Err(error) = self
                    .watcher
                    .reconfigure(&new_paths, new_config.general.line_cap_bytes)
                {
                    eprintln!("log-notify: reload failed: {error}");
                    return;
                }
                if same_paths {
                    self.cooldowns
                        .update_windows(cooldown_secs(&new_config, &new_active));
                } else {
                    self.cooldowns = CooldownSet::new(cooldown_secs(&new_config, &new_active));
                }

                if !(same_paths && same_dropped && same_capacities) {
                    let dropped = new_dropped.unwrap_or_else(|| Arc::clone(&self.dropped));
                    self.drain_server();
                    let new_server = match start_server(
                        self.options,
                        &new_config,
                        &new_active,
                        &dropped,
                        self.queue_path.as_deref(),
                        self.watcher.shutdown_handle(),
                        Arc::clone(&self.panic_flag),
                        Arc::clone(&self.delivery),
                    ) {
                        Ok(server) => server,
                        Err(error) => {
                            eprintln!("log-notify: queue reload failed: {error}");
                            return;
                        }
                    };
                    self.dropped = dropped;
                    self.server = new_server;
                }

                self.config = new_config;
                self.active = new_active;
                self.paths = new_paths;
                eprintln!("log-notify: config reloaded");
            }
            Err(error) => eprintln!("log-notify: reload failed: {error}"),
        }
    }

    fn stop_server(&mut self) {
        if let Some(mut server) = self.server.take() {
            server.worker.stop();
        }
    }

    fn drain_server(&mut self) {
        if let Some(mut server) = self.server.take() {
            server.worker.drain();
        }
    }

    fn print_warnings(&mut self) {
        for warning in self.watcher.take_warnings() {
            if self.options.verbose {
                eprintln!("log-notify: tail: {warning}");
            } else {
                eprintln!("log-notify: {warning}");
            }
        }
    }

    fn dropped_identity_collision(&self) -> Option<PathBuf> {
        let (dropped_dev, dropped_ino) = self.dropped.identity()?;
        let current = fs::metadata(&self.config.general.dropped_log).ok()?;
        if current.dev() != dropped_dev || current.ino() != dropped_ino {
            return None;
        }
        self.watcher
            .source_identities()
            .into_iter()
            .find_map(|(path, dev, ino)| (dev == dropped_dev && ino == dropped_ino).then_some(path))
    }
}

fn active_indices(config: &Config) -> Vec<usize> {
    config
        .sources
        .iter()
        .enumerate()
        .filter(|(_, source)| source.enabled)
        .map(|(index, _)| index)
        .collect()
}

fn source_paths(config: &Config, active: &[usize]) -> Vec<PathBuf> {
    active
        .iter()
        .filter_map(|&index| config.sources.get(index))
        .map(|source| source.path.clone())
        .collect()
}

fn cooldown_secs(config: &Config, active: &[usize]) -> Vec<u64> {
    active
        .iter()
        .filter_map(|&index| config.sources.get(index))
        .map(|source| source.cooldown_secs)
        .collect()
}

fn capacities(config: &Config, active: &[usize]) -> Vec<usize> {
    active
        .iter()
        .filter_map(|&index| config.sources.get(index))
        .map(|source| source.queue_capacity)
        .collect()
}

fn start_server(
    options: RuntimeOptions,
    config: &Config,
    active: &[usize],
    dropped: &Arc<DroppedLog>,
    queue_path: Option<&Path>,
    shutdown: ShutdownHandle,
    panic_flag: Arc<AtomicBool>,
    delivery: Arc<DeliveryState>,
) -> Result<Option<Server>, QueueError> {
    if options.dry_run || options.once {
        return Ok(None);
    }
    let Some(queue_path) = queue_path else {
        return Err(QueueError::NoStateDir);
    };
    let capacities = capacities(config, active);
    let active_paths = active
        .iter()
        .filter_map(|&index| config.sources.get(index))
        .map(|source| source.path.clone())
        .collect();
    let queue = Arc::new(EventQueue::open(
        queue_path.to_path_buf(),
        capacities,
        active_paths,
        Arc::clone(dropped),
    )?);
    let worker = Worker::spawn(
        Arc::clone(&queue),
        Box::new(ZbusNotifier::default()),
        Arc::clone(dropped),
        Arc::new(SystemSleep),
        delivery,
        Some(shutdown),
        panic_flag,
    );
    Ok(Some(Server { queue, worker }))
}

fn dropped_collision(dropped: &DroppedLog, paths: &[PathBuf]) -> Option<PathBuf> {
    let (dropped_dev, dropped_ino) = dropped.identity()?;
    paths.iter().find_map(|path| {
        let metadata = fs::metadata(path).ok()?;
        (metadata.dev() == dropped_dev && metadata.ino() == dropped_ino).then(|| path.clone())
    })
}

fn duplicate_source_identity(watcher: &Watcher) -> Option<(PathBuf, PathBuf)> {
    let mut seen = HashSet::new();
    for (path, dev, ino) in watcher.source_identities() {
        if !seen.insert((dev, ino)) {
            let first = watcher
                .source_identities()
                .into_iter()
                .find(|(_, first_dev, first_ino)| *first_dev == dev && *first_ino == ino)
                .map(|(first_path, _, _)| first_path)
                .unwrap_or_default();
            return Some((first, path));
        }
    }
    None
}

fn duplicate_path_identity(paths: &[PathBuf]) -> Option<(PathBuf, PathBuf)> {
    let mut seen: HashSet<(u64, u64)> = HashSet::new();
    for path in paths {
        let Ok(metadata) = fs::metadata(path) else {
            continue;
        };
        let identity = (metadata.dev(), metadata.ino());
        if !seen.insert(identity) {
            let first = paths
                .iter()
                .find(|candidate| {
                    fs::metadata(candidate)
                        .is_ok_and(|meta| meta.dev() == identity.0 && meta.ino() == identity.1)
                })
                .cloned()
                .unwrap_or_default();
            return Some((first, path.clone()));
        }
    }
    None
}

fn install_signal_handlers(watcher: &Watcher) -> Result<(), Box<dyn std::error::Error>> {
    let mut signals = Signals::new([SIGTERM, SIGINT, SIGHUP])?;
    let shutdown = watcher.shutdown_handle();
    let reload = watcher.reload_handle();
    let _signal_thread = thread::spawn(move || {
        for signal in signals.forever() {
            match signal {
                SIGTERM | SIGINT => {
                    shutdown.trigger();
                    return;
                }
                SIGHUP => reload.trigger(),
                _ => {}
            }
        }
    });
    Ok(())
}

fn log_event(event: &NotificationEvent) {
    eprintln!(
        "log-notify: {}: {} [{:?}]",
        one_line(&event.source_path.to_string_lossy()),
        one_line(&event.summary),
        event.urgency
    );
}
