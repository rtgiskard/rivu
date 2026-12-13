use super::*;

/// Coalesced background audio output device enumeration; dropping its waiter never detaches work.
pub(super) struct InitialDevices {
    pub(super) finished: oneshot::Receiver<Result<Vec<String>>>,
    pub(super) report_global_error: bool,
    worker: Option<async_executor::Task<()>>,
}

impl InitialDevices {
    pub(super) fn start(
        executor: &async_executor::Executor<'static>,
        workers: Arc<BlockingExecutor>,
        enumerate: impl FnOnce() -> Result<Vec<String>> + Send + 'static,
    ) -> Self {
        Self::spawn(executor, workers, enumerate, true)
    }

    pub(super) fn start_refresh(
        executor: &async_executor::Executor<'static>,
        workers: Arc<BlockingExecutor>,
        enumerate: impl FnOnce() -> Result<Vec<String>> + Send + 'static,
    ) -> Self {
        Self::spawn(executor, workers, enumerate, false)
    }

    fn spawn(
        executor: &async_executor::Executor<'static>,
        workers: Arc<BlockingExecutor>,
        enumerate: impl FnOnce() -> Result<Vec<String>> + Send + 'static,
        report_global_error: bool,
    ) -> Self {
        let (completed, finished) = oneshot::channel();
        let worker = executor.spawn(async move {
            let result = workers.execute(enumerate).await.and_then(|result| result);
            // One completion slot cannot backpressure shutdown retirement.
            let _ = completed.send(result);
        });
        Self {
            finished,
            report_global_error,
            worker: Some(worker),
        }
    }

    pub(super) fn join(&mut self) -> Result<()> {
        retire_optional_worker(
            &mut self.worker,
            "Initial device enumeration worker panicked",
        )
    }
}

impl Drop for InitialDevices {
    fn drop(&mut self) {
        let _ = self.join();
    }
}

/// Runtime lifecycle control, separate from business requests and view wakeups.
#[derive(Clone)]
pub(crate) struct CoreLifecycle {
    shutdown: mpsc::Sender<()>,
    completion: Arc<Completion>,
}

#[derive(Default)]
struct Completion {
    state: Mutex<CompletionState>,
    acknowledged: Event,
}

#[derive(Default)]
struct CompletionState {
    ack: Option<CommandReceipt>,
    finished: bool,
    error: Option<anyhow::Error>,
    service_failure: Option<anyhow::Error>,
}

impl CoreLifecycle {
    pub(super) fn new() -> (Self, mpsc::Receiver<()>) {
        let (shutdown, receiver) = async_channel::bounded(1);
        (
            Self {
                shutdown,
                completion: Arc::new(Completion::default()),
            },
            receiver,
        )
    }

    pub(crate) fn request_shutdown(&self) -> Result<()> {
        // Closing wakes Core and keeps the intent visible after Core receives it.
        // A repeated request is still admitted while Core owns the receiver.
        if self.shutdown.close() || self.shutdown.receiver_count() > 0 {
            Ok(())
        } else {
            anyhow::bail!("Rivu is stopped")
        }
    }

    pub(crate) fn is_shutting_down(&self) -> bool {
        self.shutdown.is_closed()
    }

    pub(crate) fn fail_service(&self, error: anyhow::Error) {
        self.completion
            .state
            .lock()
            .service_failure
            .get_or_insert(error);
        let _ = self.request_shutdown();
    }

    pub(crate) fn take_service_failure(&self) -> Option<anyhow::Error> {
        self.completion.state.lock().service_failure.take()
    }

    /// Acknowledges the shutdown request, not completion of runtime teardown.
    pub(crate) async fn shutdown_ack_async(&self, revision: impl Fn() -> u64) -> CommandReceipt {
        let requested = self.request_shutdown();
        let waiting = async {
            loop {
                let notified = self.completion.acknowledged.listen();
                {
                    let state = self.completion.state.lock();
                    if state.ack.is_some() || state.finished || requested.is_err() {
                        return;
                    }
                }
                notified.await;
            }
        };
        let _ = rivu_protocol::transport::timeout(REPLY_TIMEOUT, waiting).await;
        self.completion.state.lock().ack.clone().unwrap_or_else(|| {
            let outcome = if requested.is_err() {
                CommandOutcome::NotAdmitted("Core stopped; shutdown request not admitted".into())
            } else {
                CommandOutcome::Unknown(
                    "Core shutdown outcome unknown; do not automatically retry".into(),
                )
            };
            CommandReceipt {
                revision: revision(),
                outcome,
            }
        })
    }

    pub(super) fn acknowledge(&self, ack: CommandReceipt) {
        self.completion.state.lock().ack = Some(ack);
        self.completion.acknowledged.notify(usize::MAX);
    }

    pub(super) fn record_result(&self, result: Result<()>) {
        self.completion.state.lock().error = result.err();
    }

    #[cfg(test)]
    pub(super) fn is_complete(&self) -> bool {
        self.completion.state.lock().finished
    }

    pub(super) fn take_error(&self) -> Option<anyhow::Error> {
        self.completion.state.lock().error.take()
    }

    fn complete(&self) {
        self.shutdown.close();
        self.completion.state.lock().finished = true;
        self.completion.acknowledged.notify(usize::MAX);
    }
}

// Runs on normal return and panic, including failure before Core::run starts.
pub(super) struct CompletionGuard(pub(super) CoreLifecycle);
impl Drop for CompletionGuard {
    fn drop(&mut self) {
        self.0.complete();
    }
}

pub(crate) struct StartupConfig {
    pub(crate) settings: crate::config::ValidatedConfig,
    from_disk: bool,
}

pub struct CoreRuntime {
    pub handle: CoreHandle,
    pub(crate) control: CoreLifecycle,
    worker: Option<JoinHandle<()>>,
    // Standalone test fixtures own execution; production ownership stays in App.
    #[cfg(any(test, feature = "test-support"))]
    _test_tasks: Option<TaskRuntime>,
}
impl CoreRuntime {
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn test_executor(&self) -> &Arc<async_executor::Executor<'static>> {
        &self
            ._test_tasks
            .as_ref()
            .expect("standalone test runtime")
            .handle
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn test_workers(&self) -> &Arc<BlockingExecutor> {
        &self
            ._test_tasks
            .as_ref()
            .expect("standalone test runtime")
            .workers
    }

    /// Load host configuration only when its path can be published over IPC.
    pub(crate) fn load_startup_config(config_path: &Path) -> Result<StartupConfig> {
        config_path
            .to_str()
            .context("Configuration path is not valid UTF-8; IPC requires UTF-8 paths")?;
        let loaded =
            crate::config::load_if_present(config_path, crate::config::ValidatedConfig::from_toml)?;
        Ok(StartupConfig {
            from_disk: loaded.is_some(),
            settings: match loaded {
                Some(settings) => settings,
                None => Config::default().into_validated()?,
            },
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    /// Start a standalone core without process logging or host device enumeration.
    pub fn start(data_dir: &Path, config_path: &Path) -> Result<Self> {
        let tasks = TaskRuntime::start()?;
        let mut runtime = Self::start_inner(
            data_dir,
            config_path,
            Self::load_startup_config(config_path)?,
            None,
            Arc::clone(&tasks.handle),
            Arc::clone(&tasks.workers),
            Core::initialize_state,
        )?;
        runtime._test_tasks = Some(tasks);
        Ok(runtime)
    }

    // App loads through load_startup_config before configuring file logging.
    pub(crate) fn start_with_logging(
        data_dir: &Path,
        config_path: &Path,
        config: StartupConfig,
        logging: rivu_utils::logging::Control,
        executor: Arc<async_executor::Executor<'static>>,
        workers: Arc<BlockingExecutor>,
    ) -> Result<Self> {
        Self::start_inner(
            data_dir,
            config_path,
            config,
            Some(logging),
            executor,
            workers,
            Core::initialize,
        )
    }

    fn start_inner(
        data_dir: &Path,
        config_path: &Path,
        config: StartupConfig,
        logging: Option<rivu_utils::logging::Control>,
        executor: Arc<async_executor::Executor<'static>>,
        workers: Arc<BlockingExecutor>,
        initialize: fn(&mut Core),
    ) -> Result<Self> {
        let StartupConfig {
            settings,
            from_disk,
        } = config;
        std::fs::create_dir_all(data_dir)?;
        tracing::info!(path = %config_path.display(), "configuration_loaded");
        // Keep the handle usable with a config-only snapshot. Core loads its
        // database projections independently of optional device enumeration,
        // which runs through the application's bounded blocking executor.
        let store = Store::open(&data_dir.join("library.db"))?;
        store.set_track_cache_query_batch_size(settings.config().query_batch_size);
        tracing::debug!("store_ready");
        let engine = AudioEngine::new(settings.config().media_read_buffer_mib)?;
        tracing::info!("audio_engine_ready");
        let (sender, receiver) = async_channel::bounded(64);
        let (control, shutdown_receiver) = CoreLifecycle::new();
        let shared = Arc::new(RwLock::new(CoreState::default()));
        let preferences = settings::Preferences::new(settings, from_disk);
        let initial = {
            let mut state = CoreState::default();
            state.configuration.config_path = config_path.to_path_buf();
            preferences.project(&mut state);
            state
        };
        *shared.write() = initial.clone();
        let revision_updates = Arc::new(RwLock::new(Vec::new()));
        let task_waiters = Arc::new(Mutex::new(TaskWaiters::default()));
        let mpris_status = Arc::new(MprisStatusInbox::default());
        let handle = CoreHandle {
            state: shared.clone(),
            pcm: Arc::clone(&engine.pcm),
            sender,
            revision_updates: Arc::clone(&revision_updates),
            task_waiters: Arc::clone(&task_waiters),
            mpris_status: Arc::clone(&mpris_status),
        };
        let (scan_tx, scan_rx) = async_channel::bounded(3);
        let (relocation_tx, relocation_rx) = async_channel::bounded(1);
        let core = Core {
            store,
            engine,
            logging,
            executor: executor.clone(),
            workers,
            read_queries: None,
            initial_devices: None,
            awaiting_ffmpeg: false,
            encoder_probe: None,
            revision_updates,
            mpris_status,
            state: initial,
            shared,
            #[cfg(test)]
            publication_observer: None,
            task_waiters,
            task_completions_pending: false,
            transport: playback::PlaybackOwner::new(0),
            projections: projections::ProjectionRecovery::default(),
            output_settings_request: 0,
            next_playlist_token: 0,
            database_unavailable: false,
            active_export: None,
            active_external_admission: None,
            active_optimization: None,
            active_source_tags: None,
            pending_written_source: None,
            processing: rivu_processing::Service::with_spill_directory(data_dir.to_owned()),
            pending_processing_audition: None,
            pending_processing_resume: None,
            neural_activations: processing::NeuralActivations::default(),
            scan_tx,
            scan_rx,
            active_scan: None,
            scan_results: VecDeque::new(),
            next_scan_id: 1,
            relocation_tx,
            relocation_rx,
            active_relocation: None,
            relocation_results: VecDeque::new(),
            next_relocation_id: 1,
            preferences,
            #[cfg(test)]
            _test_tasks: None,
        };
        let worker_control = control.clone();
        let worker = thread::Builder::new()
            .name("rivu-core".into())
            .spawn(move || {
                let _completion = CompletionGuard(worker_control.clone());
                // Local ownership ensures unwind drops Core before publishing
                // completion, on this thread rather than the shared reactor.
                let mut core = core;
                initialize(&mut core);
                core.run(receiver, shutdown_receiver, &worker_control);
            })?;
        Ok(Self {
            handle,
            control,
            worker: Some(worker),
            #[cfg(any(test, feature = "test-support"))]
            _test_tasks: None,
        })
    }
    pub fn is_finished(&self) -> bool {
        self.worker
            .as_ref()
            .is_none_or(|worker| worker.is_finished())
    }
    pub fn join(&mut self) -> Result<()> {
        if let Some(worker) = self.worker.take() {
            worker.join().map_err(|panic| {
                let message = panic
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| panic.downcast_ref::<&str>().copied())
                    .unwrap_or("non-string panic payload");
                anyhow::anyhow!("Rivu core worker panicked: {message}")
            })?;
        }
        // Only expose finalization failures after Core and its owned resources
        // have physically retired; shutdown acknowledgement remains admission.
        match self.control.take_error() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}
impl Drop for CoreRuntime {
    fn drop(&mut self) {
        if self
            .worker
            .as_ref()
            .is_some_and(|worker| !worker.is_finished())
        {
            let _ = self.control.request_shutdown();
        }
        let _ = self.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unchanged_exit_does_not_recreate_config_removed_after_loading() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("config.toml");
        std::fs::write(&path, "[playback]\nvolume_percent = 75\n")?;
        let config = CoreRuntime::load_startup_config(&path)?;
        std::fs::remove_file(&path)?;

        let tasks = TaskRuntime::start()?;
        let mut runtime = CoreRuntime::start_inner(
            directory.path(),
            &path,
            config,
            None,
            Arc::clone(&tasks.handle),
            Arc::clone(&tasks.workers),
            Core::initialize_state,
        )?;
        assert_eq!(runtime.handle.state_snapshot().playback.volume, 0.75);
        runtime.control.request_shutdown()?;
        runtime.join()?;
        assert!(!path.exists());
        Ok(())
    }
}
