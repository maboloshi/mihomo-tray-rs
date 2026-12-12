//! Application state and the worker thread that talks to the controller.
//!
//! The UI thread never performs HTTP: it renders from the shared snapshot and
//! posts commands to the worker, which refreshes the snapshot and pokes the UI
//! window when it is done.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::i18n;
use crate::icon::{Icons, Mode, State};
use crate::mihomo::{Client, Providers, discover, proc};
use crate::settings::Settings;
use crate::state::{self, KernelSlot, Shared, Snapshot};
use crate::win::{self, menu::Action};

#[derive(Debug, Clone)]
pub enum Command {
    SetMode(String),
    SetTun(bool),
    Select {
        group: String,
        member: String,
    },
    Unfix(String),
    Reload,
    /// Drop every connection the kernel is proxying.
    CloseConnections,
    /// Start the kernel this program knows, when none is running.
    StartKernel,
    /// Stop the running kernel without leaving the tray.
    StopKernel,
    /// Ask the kernel to restart itself through its own API.
    RestartKernel,
    /// End the running kernel and start the one `tray.yml` describes.
    ForceRestartKernel,
    /// Ask for the rights to stop a kernel that is not ours to end.
    StopKernelElevated,
    /// Measure node latency (`GET /group/{name}/delay`).
    SpeedTest(String),
    /// Download one subscription provider again
    /// (`PUT /providers/proxies/{name}`).
    RefreshProvider(String),
    /// Re-read everything (used after actions handled on the UI thread).
    Refresh,
}

/// How "exit and stop mihomo" can end.
enum StopResult {
    /// No `mihomo.exe` is left running.
    Gone,
    /// A kernel is still running that this process cannot end on its own: it runs
    /// with more rights, or it cannot even be recognised from here.
    NeedsAdmin,
    Refused(String),
}

pub struct App {
    pub settings: Settings,
    pub state: Shared,
    pub hwnd: HWND,
    pub icons: Icons,
    pub menu_open: bool,
    /// The `tray.yml` this run read, as resolved before the window existed (the
    /// portable one beside the executable, else `%APPDATA%`). Kept because the
    /// menu offers to open exactly that file, and re-resolving it at click time
    /// could name a different one after the executable moved.
    settings_path: PathBuf,
    /// The kernel this program may start or replace, as the worker found it: the
    /// path is what "exit and stop mihomo" matches against, and the handle is the
    /// instance this program launched itself.
    kernel: KernelSlot,
    tx: Option<Sender<Command>>,
    fatal: Option<String>,
    /// `NIM_ADD` can fail before the shell is ready (e.g. at logon), so keep
    /// retrying from the poll loop until it sticks.
    icon_ready: bool,
}

impl App {
    pub fn new(
        settings: Settings,
        state: Shared,
        settings_path: PathBuf,
        fatal: Option<String>,
    ) -> Self {
        Self {
            settings,
            state,
            hwnd: std::ptr::null_mut(),
            icons: Icons::new(),
            menu_open: false,
            settings_path,
            kernel: state::kernel_slot(),
            tx: None,
            fatal,
            icon_ready: false,
        }
    }

    /// Register the tray icon and start the worker; call once the window exists.
    ///
    /// The icon is the thing the user waits for, so it comes first and nothing
    /// about the kernel runs on this thread: finding the kernel, starting it and
    /// waiting for it to answer are the worker's first job. The status note the
    /// worker publishes is what the tooltip and the menu show while that happens.
    pub fn start(&mut self) {
        self.refresh_ui();
        match spawn_worker(
            self.state.clone(),
            self.hwnd as isize,
            self.settings.clone(),
            Arc::clone(&self.kernel),
            self.fatal.take(),
        ) {
            Ok(tx) => self.tx = Some(tx),
            Err(error) => self.set_error(error),
        }
    }

    pub fn refresh_ui(&mut self) {
        let snapshot = state::read(&self.state);
        let icon = self.icons.for_state(
            icon_state(&snapshot),
            Mode::from_str(snapshot.mode.as_str()),
        );
        if self.icon_ready {
            win::update_icon(self.hwnd, icon, &tooltip(&snapshot), false);
        } else {
            self.icon_ready = win::add_icon(self.hwnd, icon, &tooltip(&snapshot));
        }
    }

    /// Hand the keyboard focus back to the notification area after a menu that was
    /// opened with the keyboard, sending the icon again so the shell has data to
    /// act on. Without it the next space/Enter lands in whatever window had the
    /// focus before the menu.
    pub fn refocus_icon(&mut self) {
        if !self.icon_ready {
            return;
        }
        let snapshot = state::read(&self.state);
        let icon = self.icons.for_state(
            icon_state(&snapshot),
            Mode::from_str(snapshot.mode.as_str()),
        );
        win::update_icon(self.hwnd, icon, &tooltip(&snapshot), true);
    }

    pub fn on_taskbar_created(&mut self) {
        // Explorer restarting also re-broadcasts `TaskbarCreated` when the DPI of
        // the primary display changed, so the icons are measured again here rather
        // than kept at the size this process started with — a re-registered icon
        // rendered for the old DPI comes back blurry.
        if self.icons.refresh_size() {
            self.icons = Icons::new();
        }
        let snapshot = state::read(&self.state);
        let icon = self.icons.for_state(
            icon_state(&snapshot),
            Mode::from_str(snapshot.mode.as_str()),
        );
        self.icon_ready = win::add_icon(self.hwnd, icon, &tooltip(&snapshot));
    }

    fn send(&self, command: Command) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(command);
        }
    }

    pub fn set_error(&self, message: impl Into<String>) {
        state::write_action_error(&self.state, message.into());
        post(self.hwnd as isize, win::WM_REFRESH);
    }

    /// Hand a configuration file to its default handler. This runs on the UI
    /// thread like the other shell calls; a refusal is reported in the menu's
    /// error line rather than in a dialog.
    fn open_file(&self, path: &Path) {
        if let Err(error) = win::shell::open_path(path) {
            self.set_error(error);
        }
    }

    pub fn dispatch(&mut self, action: &Action) {
        match action {
            Action::SetMode(mode) => self.send(Command::SetMode(mode.clone())),
            Action::ToggleTun => {
                let enable = !state::read(&self.state).tun;
                self.send(Command::SetTun(enable));
            }
            Action::Select { group, member } => self.send(Command::Select {
                group: group.clone(),
                member: member.clone(),
            }),
            Action::Unfix(group) => self.send(Command::Unfix(group.clone())),
            Action::Reload => self.send(Command::Reload),
            Action::CloseConnections => self.send(Command::CloseConnections),
            // Starting and stopping are process work: they need neither the
            // controller nor the client that talks to it.
            Action::StartKernel => self.send(Command::StartKernel),
            Action::StopKernel => self.send(Command::StopKernel),
            Action::RestartKernel => self.send(Command::RestartKernel),
            // The kernel is replaced by this process, so nothing about it needs the
            // controller: the command runs even when none could be resolved.
            Action::ForceRestartKernel => self.send(Command::ForceRestartKernel),
            Action::SpeedTest(group) => self.send(Command::SpeedTest(group.clone())),
            Action::RefreshProvider(provider) => {
                self.send(Command::RefreshProvider(provider.clone()))
            }
            Action::OpenWebUi => {
                // The entry is only clickable while the controller answers, and
                // the refresh that proves that is the one that published this
                // URL, so the two cannot disagree.
                let url = state::read(&self.state).web_ui_url;
                if let Err(error) = win::shell::open_url(&url) {
                    self.set_error(error);
                }
            }
            // Both configuration files are local: neither the kernel nor its
            // controller is needed to edit them, which is also why these are the
            // two entries that keep the "more" submenu reachable on their own.
            Action::OpenConfig => self.open_file(&self.settings_path),
            Action::OpenMihomoConfig => {
                // Resolved at startup by the same rule the kernel's own `-f`
                // comes from; grayed while nothing could be named.
                if let Some(path) = state::read(&self.state).mihomo_config {
                    self.open_file(&path);
                }
            }
            Action::ToggleSysProxy => {
                let snapshot = state::read(&self.state);
                let port = if snapshot.mixed_port > 0 {
                    snapshot.mixed_port
                } else {
                    7890
                };
                let result = if snapshot.sysproxy {
                    win::proxy::disable()
                } else {
                    win::proxy::enable(port, &self.settings.proxy_bypass)
                };
                if let Err(error) = result {
                    self.set_error(error);
                } else {
                    self.send(Command::Refresh);
                }
            }
            Action::ToggleAutostart => {
                let enabled = win::autostart::is_enabled();
                if let Err(error) = win::autostart::set(!enabled) {
                    self.set_error(error);
                } else {
                    self.send(Command::Refresh);
                }
            }
            Action::ExitStopKernel => match self.stop_kernel() {
                // Nothing is running any more: leave.
                StopResult::Gone => self.shutdown(),
                // A kernel is still running that this process has no rights over,
                // so the worker asks for them; the process stays alive until it
                // knows whether that worked.
                StopResult::NeedsAdmin => self.send(Command::StopKernelElevated),
                // Keeping the tray alive is the point: the user has to see why
                // nothing was stopped, and can still pick "exit only".
                StopResult::Refused(error) => self.set_error(error),
            },
            Action::ExitOnly => self.shutdown(),
        }
    }

    /// Stop only the kernel instance this program is responsible for. Fails
    /// closed: an unknown kernel path or an unknown process path is never
    /// treated as ours, so we cannot kill a mihomo the user started elsewhere.
    ///
    /// Two things are never reported as success, because only the elevated helper
    /// can settle them: a kernel this process may not end (it runs with more
    /// rights), and one whose image path cannot even be read (it might be ours).
    /// A kernel whose image is readable and different is somebody else's, and is
    /// left alone rather than dragged into an elevation prompt.
    fn stop_kernel(&mut self) -> StopResult {
        let child = state::take_kernel_child(&self.kernel);
        // The kernel this program replaced is known by PID, and it is the one case
        // that needs no guessing: an elevated process cannot be recognised from
        // here by path, and this process has no rights over it either — only the
        // helper can end it.
        if let Some(pid) = state::read(&self.state).kernel_pid {
            if proc::list_mihomo().iter().any(|process| process.pid == pid) {
                return StopResult::NeedsAdmin;
            }
            // The kernel it replaced is gone: the recorded PID is stale.
            state::write_kernel_pid(&self.state, None);
        }
        // The discovered path is the only path this program knows: the kernel it
        // started itself came from it, and `find_kernel` prefers a real binary over
        // a scoop shim.
        if let Some(path) = state::kernel_path(&self.kernel) {
            match proc::stop_kernel(None, &path) {
                Err(error) => return StopResult::Refused(error),
                Ok(outcome) if outcome.denied > 0 => return StopResult::NeedsAdmin,
                Ok(_) => {}
            }
        }
        // The handle is only evidence while the process it points at is running:
        // after an elevated restart it refers to a kernel that is already gone.
        if let Some(mut child) = child {
            if matches!(child.try_wait(), Ok(None)) {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        // Nothing of ours is left: anything still running either has a readable
        // image that is not ours, or was refused above.
        StopResult::Gone
    }

    pub fn shutdown(&mut self) {
        win::remove_icon(self.hwnd);
        win::quit(self.hwnd);
    }
}

/// What the last user action did, if anything: `None` means "no new action",
/// `Some(None)` a success (which clears the previous error) and `Some(Some(_))`
/// a failure.
type Outcome = Option<Option<String>>;

/// How long a just-restarted kernel may take to answer again.
const KERNEL_START_BUDGET: Duration = Duration::from_secs(10);

/// How long a kernel this program started gets to answer the controller.
const KERNEL_STARTUP_BUDGET: Duration = Duration::from_secs(5);

/// How long a group test may take from this side.
///
/// The kernel answers `GET /group/{name}/delay` within the `timeout` it was asked
/// for (`api::DELAY_QUERY_TIMEOUT_MS`, 3 s) plus a little for the round trip, so
/// this only has to be comfortably larger than that. It exists because the
/// controller's ordinary request timeout (2 s by default) is *smaller* than the
/// kernel's own deadline: without it, WinHTTP would give up while the kernel was
/// still testing and report a failure for a test that was about to succeed.
const DELAY_TEST_TIMEOUT_MS: u32 = 10_000;

/// What a group test probes. mihomo's own default (`constant.DefaultTestURL`) and
/// the URL its panels use: `https`, because its source warns that a plain-http
/// test address may be hijacked by a provider and then fails for reasons that
/// have nothing to do with latency. Not configurable yet; if it ever needs to be,
/// it belongs next to `ui.web_url` in `tray.yml`.
const DELAY_TEST_URL: &str = "https://www.gstatic.com/generate_204";

/// How often the subscription's node list (with their latency) is read.
///
/// `GET /providers/proxies` carries every node together with its whole `history`,
/// so it is far larger than `/proxies` and grows with the subscription — reading
/// it on every poll would spend the tray's request budget on data that only
/// changes when the kernel re-measures, which its own health check does every few
/// minutes. A group test resets the deadline, so the numbers the user just asked
/// for arrive with the very next refresh instead of up to this much later.
const PROVIDER_LATENCY_REFRESH: Duration = Duration::from_secs(30);

/// How long refreshing a subscription is given from this side.
///
/// mihomo downloads the subscription inside the request (`provider.Update()`),
/// and gives that download a 20 s budget of its own
/// (`resource.DefaultHttpTimeout`), so the configured request timeout — 2 s by
/// default — would abandon the refresh while the kernel was still fetching and
/// report a failure for an update that was about to succeed. This is the
/// kernel's own budget plus room for the round trip. The worker is blocked while
/// it waits, which is what the status note is for.
const PROVIDER_REFRESH_TIMEOUT_MS: u32 = 30_000;

/// Everything an action needs besides the command itself.
struct Worker<'a> {
    /// The controller to talk to. `None` while none could be resolved: the kernel
    /// can still be started and stopped, but nothing that needs the controller is.
    ///
    /// Owned rather than borrowed: a restarted kernel is a different process, and
    /// the controller has to be resolved again from the one running afterwards.
    /// A borrow of what startup found would pin the session to the first kernel.
    client: Option<Client>,
    /// The settings the worker was started with: resolving the controller again
    /// after a restart is a settings question, not a state one.
    settings: &'a Settings,
    state: &'a Shared,
    hwnd: isize,
    /// The kernel this program may start or replace.
    kernel: &'a KernelSlot,
    /// The kernel version, read once per client: a restarted kernel may be a new
    /// image, so the cache is dropped whenever the client is replaced.
    version: String,
    /// The subscription providers and their nodes' latency, and when they were
    /// last read. Kept here rather than in the snapshot because they are read on
    /// their own, slower cadence (`PROVIDER_LATENCY_REFRESH`) and reused by the
    /// polls in between.
    providers: Providers,
    providers_at: Option<Instant>,
}

/// What bringing the kernel up left behind for the poll loop.
struct Startup {
    /// The controller to poll, when one could be resolved.
    client: Option<Client>,
    /// The kernel was started here, so it is worth waiting for it to answer.
    started_kernel: bool,
    /// Why the kernel could not be brought up, or why no controller is known.
    error: Option<String>,
    /// What the status line says instead of "looking for the kernel" when nothing
    /// was started here: which binary the discovery chain picked. Otherwise the
    /// only way to find out is the process list.
    note: Option<String>,
}

/// Bring the kernel up: say that it is being looked for, then look and start it.
///
/// This is the part of startup that talks to the outside world, and it runs on
/// the worker thread: the tray icon is registered before it, so a kernel that
/// needs seconds to come up no longer holds back what the user sees. The search
/// itself takes a moment on a machine where a dead address answers slowly, so it
/// says what it is doing before it starts — every later phase publishes a note of
/// its own, and the ones that do not (nothing found, a kernel already running) go
/// back to the status line and the error, which are the honest answer there.
fn startup(kernel: &KernelSlot, settings: &Settings, state: &Shared, hwnd: isize) -> Startup {
    show_note(
        state,
        hwnd,
        Some(i18n::t().status_looking_kernel.to_string()),
    );
    let startup = look_for_kernel(kernel, settings);
    // The configuration file the kernel is told to read, resolved by the same
    // rule its own `-f` comes from — one resolution, so the menu cannot open a
    // file the kernel is not using. Recorded here rather than at click time for
    // the same reason: the answer belongs to this run's kernel, and the UI thread
    // only opens what it is handed.
    let kernel_path = state::kernel_path(kernel);
    let mihomo_config = discover::kernel_config(settings, kernel_path.as_deref())
        .ok()
        .flatten();
    state::write_mihomo_config(state, mihomo_config);
    if !startup.started_kernel {
        // Either the discovery chain's answer or nothing: a declaration needs no
        // announcement, and a kernel started here has a note of its own.
        show_note(state, hwnd, startup.note.clone());
    }
    startup
}

/// The startup itself, and the decision to start the kernel this program owns.
fn look_for_kernel(kernel: &KernelSlot, settings: &Settings) -> Startup {
    // A path that is declared but unusable is a configuration problem, and it is
    // reported as one: "nothing found" and "configured wrongly" are different
    // answers, and neither is a search for whatever binary is around.
    let found = discover::find_kernel(settings);
    let path_error = found.as_ref().err().cloned();
    let found = found.unwrap_or(None);
    let note = match &found {
        Some(discover::Kernel::Discovered(path)) => {
            Some(i18n::t().status_kernel_discovered(&path.display().to_string()))
        }
        _ => None,
    };
    let path = found.map(|found| found.path().to_path_buf());
    // Recorded before anything runs: "exit and stop mihomo" matches the kernel it
    // may stop against this path, including one this program did not start.
    state::write_kernel_path(kernel, path.clone());
    // A controller that cannot be resolved is reported, but it does not stop the
    // kernel from being started: the system proxy and the elevated restart work
    // without one. The kernel is the one resolved above, so the configuration read
    // here is the one that kernel would read.
    let controller = discover::find_controller(settings, path.as_deref());
    let controller_error = controller.as_ref().err().cloned();
    let mut startup = Startup {
        client: controller.ok(),
        started_kernel: false,
        error: None,
        note,
    };
    if let Some(error) = path_error {
        startup.error = Some(error);
        return startup;
    }
    startup.error = controller_error;
    if startup.client.as_ref().is_some_and(Client::alive) || !settings.mihomo_auto_start {
        return startup;
    }
    let Some(path) = path else {
        startup.error = Some(i18n::t().error_kernel_not_found.to_string());
        return startup;
    };
    // A kernel this program did not start is not replaced on a guess: its own
    // controller may simply not be up yet.
    if !proc::list_mihomo().is_empty() {
        return startup;
    }
    let args = match discover::launch_args(settings, Some(&path)) {
        Ok(args) => args,
        Err(error) => {
            startup.error = Some(error);
            return startup;
        }
    };
    match proc::start(&path, &args) {
        Ok(child) => {
            state::write_kernel_child(kernel, child);
            startup.started_kernel = true;
        }
        Err(error) => startup.error = Some(error),
    }
    startup
}

/// Spawn the worker: it brings the kernel up, then keeps the snapshot fresh and
/// carries out the commands the UI thread posts.
fn spawn_worker(
    state: Shared,
    hwnd: isize,
    settings: Settings,
    kernel: KernelSlot,
    fatal: Option<String>,
) -> Result<Sender<Command>, String> {
    let (tx, rx) = mpsc::channel::<Command>();
    let poll = Duration::from_millis(settings.poll_interval_ms as u64);
    std::thread::Builder::new()
        .name("mihomo-poll".into())
        .stack_size(256 * 1024)
        .spawn(move || {
            // This thread shows confirmation boxes (`win::confirm`), so it needs
            // the same IME opt-out as the UI thread.
            win::disable_ime();
            let startup = startup(&kernel, &settings, &state, hwnd);
            let mut worker = Worker {
                client: startup.client,
                settings: &settings,
                state: &state,
                hwnd,
                kernel: &kernel,
                version: String::new(),
                providers: Providers::default(),
                providers_at: None,
            };
            // The kernel's own failure is the more specific one, so it wins over
            // a settings file that could not be read.
            let mut outcome: Outcome = startup.error.map(Some).or_else(|| fatal.map(Some));
            // Set while the kernel this program started has not answered yet: the
            // note stays up until it does, so a kernel that needs longer than the
            // budget does not look like a tray that never came up.
            let mut waiting_for_kernel = false;
            // The note naming the kernel the discovery chain picked gets one poll
            // interval on screen: long enough to read, and gone before it turns into
            // a permanent line of the tooltip. `status_note` is a single slot, so the
            // clear only happens while that note is still the one showing.
            let discovery_note = startup.note;
            let mut clear_note_at = discovery_note.is_some().then(|| Instant::now() + poll);
            // Nothing to wait for without a controller: "the kernel has not
            // answered" would be a claim about a question that was never asked,
            // and the controller error already says what is missing.
            if startup.started_kernel && worker.client.is_some() {
                // Say what is going on before the bounded wait: the icon is
                // registered already, and this is what the user sees until the
                // kernel answers.
                state::write_kernel_started(&state, i18n::t().status_starting_kernel.to_string());
                post(hwnd, win::WM_REFRESH);
                if wait_for_controller(worker.client.as_ref()) {
                    show_note(&state, hwnd, None);
                } else {
                    show_note(
                        &state,
                        hwnd,
                        Some(i18n::t().status_kernel_silent.to_string()),
                    );
                    waiting_for_kernel = true;
                }
            }
            loop {
                // Refresh first so the very first menu the user opens already has
                // real data, then wait either for a command or the poll interval.
                refresh(
                    worker.client.as_ref(),
                    &settings.web_url,
                    &state,
                    &mut worker.version,
                    &mut worker.providers,
                    &mut worker.providers_at,
                    outcome.take(),
                );
                post(hwnd, win::WM_REFRESH);
                if waiting_for_kernel {
                    // Over as soon as there is an answer — or as soon as the kernel
                    // is gone, in which case "still waiting" would be a lie.
                    let snapshot = state::read(&state);
                    if snapshot.controller_ok || !snapshot.kernel_running {
                        show_note(&state, hwnd, None);
                        waiting_for_kernel = false;
                    }
                }
                if let Some(deadline) = clear_note_at {
                    if Instant::now() >= deadline {
                        if state::read(&state).status_note.as_deref() == discovery_note.as_deref() {
                            show_note(&state, hwnd, None);
                        }
                        clear_note_at = None;
                    }
                }
                match rx.recv_timeout(poll) {
                    Ok(command) => outcome = Some(execute(&mut worker, &command)),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        })
        .map(|_| tx)
        .map_err(|error| i18n::t().error_spawn_worker(&error.to_string()))
}

fn execute(worker: &mut Worker, command: &Command) -> Option<String> {
    // A restart replaces the client itself, so it cannot run behind a borrow of
    // the client it replaces. Starting and stopping replace it too — a stopped
    // kernel's controller must not stay, and a started one has to be resolved
    // again — so they run before it is borrowed.
    if matches!(command, Command::RestartKernel) {
        return restart_kernel(worker);
    }
    if matches!(command, Command::StartKernel) {
        return start_kernel_process(worker);
    }
    if matches!(command, Command::StopKernel) {
        return stop_kernel_process(worker);
    }
    // The kernel now has fresh measurements for the nodes that were tested, so
    // the slower provider cadence is skipped for the refresh that follows: what
    // the user just asked for shows up on the next poll instead of up to
    // `PROVIDER_LATENCY_REFRESH` later. Done before the client is borrowed below.
    //
    // A refresh is the same story from the other side: the provider's `updatedAt`
    // and its node list both change, and the menu label has to say so at once.
    if matches!(command, Command::SpeedTest(_) | Command::RefreshProvider(_)) {
        worker.providers_at = None;
    }
    let Some(client) = worker.client.as_ref() else {
        // Without a controller the process commands are still worth carrying out;
        // everything else can only answer that there is nothing to talk to.
        return match command {
            Command::StopKernelElevated => stop_kernel_elevated(worker),
            Command::ForceRestartKernel => force_restart_kernel(worker),
            // Handled before the client is borrowed: neither needs one.
            Command::StartKernel | Command::StopKernel => None,
            Command::Refresh => None,
            _ => Some(i18n::t().error_controller_unset.to_string()),
        };
    };
    let result = match command {
        Command::SetMode(mode) => client.set_mode(mode),
        // TUN is not a plain request: see `set_tun`.
        Command::SetTun(enable) => return set_tun(worker, *enable),
        Command::Select { group, member } => client.select(group, member),
        Command::Unfix(group) => client.unfix(group),
        Command::Reload => client.reload(),
        Command::CloseConnections => client.close_connections(),
        Command::StopKernelElevated => return stop_kernel_elevated(worker),
        Command::Refresh => Ok(()),
        // A group test has the kernel's own deadline inside it, so it gets a
        // request budget of its own: the configured one is sized for single
        // requests and would cut the answer off before the kernel had finished.
        //
        // Nothing about the result is published here. The measurements land in
        // each node's `history` inside the kernel, and the refresh that follows
        // reads them back through `/proxies` — so the numbers survive on their
        // own and there is no second copy of them to go stale.
        Command::SpeedTest(group) => {
            let probe = Client {
                timeout_ms: DELAY_TEST_TIMEOUT_MS,
                ..client.clone()
            };
            show_note(
                worker.state,
                worker.hwnd,
                Some(i18n::t().status_speed_testing(group)),
            );
            let result = probe.delay(group, DELAY_TEST_URL);
            show_note(worker.state, worker.hwnd, None);
            result
        }
        // A subscription download has the kernel's own fetch budget inside it
        // (`PROVIDER_REFRESH_TIMEOUT_MS`), so it gets a request budget of its
        // own for the same reason a group test does.
        //
        // As with a group test, nothing is published here: the new nodes and the
        // new `updatedAt` are read back by the refresh that follows, which is
        // also what makes the menu label true again.
        Command::RefreshProvider(name) => {
            let probe = Client {
                timeout_ms: PROVIDER_REFRESH_TIMEOUT_MS,
                ..client.clone()
            };
            show_note(
                worker.state,
                worker.hwnd,
                Some(i18n::t().status_refreshing_provider(name)),
            );
            let result = probe.refresh_provider(name);
            show_note(worker.state, worker.hwnd, None);
            result
        }
        // Handled before this point, so that the client can be replaced while it
        // happens.
        Command::RestartKernel | Command::StartKernel | Command::StopKernel => Ok(()),
        // Process work, not a controller call.
        Command::ForceRestartKernel => return force_restart_kernel(worker),
    };
    result.err()
}

/// Restart the kernel through its own API (`POST /restart`).
///
/// The acknowledgement is not the restart: mihomo answers `{"status":"ok"}` and
/// shuts the old process down afterwards, so everything past the request is about
/// finding out whether a kernel is really there again. The replacement process is
/// created from the old one's image and argv, which is why this path keeps an
/// elevated kernel elevated and needs no administrator rights of its own.
///
/// What it cannot do is make the settings known: the replacement is created from
/// the old process's own command line, so a kernel somebody else started keeps
/// running the way they started it.
fn restart_kernel(worker: &mut Worker) -> Option<String> {
    let Some(client) = worker.client.as_ref() else {
        return Some(i18n::t().error_controller_unset.to_string());
    };
    show_note(
        worker.state,
        worker.hwnd,
        Some(i18n::t().status_restarting_kernel.to_string()),
    );
    if let Err(error) = client.restart() {
        show_note(worker.state, worker.hwnd, None);
        return Some(error);
    }
    // Everything recorded about the old process describes a kernel that is on its
    // way out. The handle is dropped, which does not kill anything; the PID would
    // otherwise be read as "our kernel is still running" by the exit path, which
    // asks for administrator rights and then finds nothing to stop.
    forget_kernel_process(worker);
    // The kernel this program is talking to answered the request, so the address is
    // valid — but it may have been changed by the configuration the restart picked
    // up, and resolving it again is what notices. A resolution that fails keeps the
    // client that works, rather than turning a restart that succeeded into "no
    // controller". The answer is looked for on the client that is current now.
    let path = state::kernel_path(worker.kernel);
    if let Ok(client) = discover::find_controller(worker.settings, path.as_deref()) {
        worker.client = Some(client);
    }
    let answered = wait_for_controller(worker.client.as_ref());
    show_note(worker.state, worker.hwnd, None);
    // A restart may be how a new binary is picked up — and with it a different set
    // of subscriptions, so a cached provider read is no longer evidence about the
    // kernel that answered.
    worker.version.clear();
    worker.providers_at = None;
    if answered {
        None
    } else {
        Some(i18n::t().error_restart_kernel_silent.to_string())
    }
}

/// Forget the process behind the kernel, because it is not the kernel any more.
///
/// Used after a restart and after a replacement: both leave a recorded PID and a
/// child handle pointing at a process that is gone, and a recorded PID that
/// outlives its process is what makes the exit path demand administrator rights
/// for nothing. Dropping the handle does not end the process it refers to.
fn forget_kernel_process(worker: &Worker) {
    state::write_kernel_pid(worker.state, None);
    let _ = state::take_kernel_child(worker.kernel);
}

/// Forget everything that described the kernel that has just stopped: the PID and
/// the handle refer to no process now, and the controller was resolved against a
/// kernel that is gone. Keeping the client would make every refresh report the
/// deliberate stop as "controller unreachable", because `Snapshot::error` prefers
/// the controller's error over the action's.
fn forget_stopped_kernel(worker: &mut Worker) {
    forget_kernel_process(worker);
    worker.client = None;
    worker.version.clear();
    worker.providers = Providers::default();
    worker.providers_at = None;
}

/// Whether the process behind a kernel is still running: the direct evidence a
/// stop is judged by, instead of what a kill loop reported.
fn kernel_still_running(pid: u32) -> bool {
    proc::list_mihomo().iter().any(|process| process.pid == pid)
}

/// Start the kernel `tray.yml` describes, when none is running.
///
/// The counterpart of "stop kernel": `mihomo.auto_start` is consulted once, when
/// the worker starts, so without a start entry a stop would be a one-way trip
/// while the tray is alive. The arguments come from `tray.yml` rather than from
/// the process that was stopped — that is what makes this a start of the
/// program's own — and it is also why an elevated kernel cannot come back
/// elevated: its token went with the process, so TUN has to be enabled again.
fn start_kernel_process(worker: &mut Worker) -> Option<String> {
    // A kernel that appeared between the menu being built and the click would be
    // bound to the same ports: refuse rather than start a second one.
    if !proc::list_mihomo().is_empty() {
        return Some(i18n::t().error_kernel_already_running.to_string());
    }
    let Some(path) = state::kernel_path(worker.kernel) else {
        return Some(i18n::t().error_no_kernel_path.to_string());
    };
    let args = match discover::launch_args(worker.settings, Some(&path)) {
        Ok(args) => args,
        Err(error) => return Some(error),
    };
    show_note(
        worker.state,
        worker.hwnd,
        Some(i18n::t().status_starting_kernel.to_string()),
    );
    let child = match proc::start(&path, &args) {
        Ok(child) => child,
        Err(error) => {
            show_note(worker.state, worker.hwnd, None);
            return Some(error);
        }
    };
    // The new process is not the kernel that was stopped, so the recorded PID
    // describes nothing any more.
    state::write_kernel_pid(worker.state, None);
    state::write_kernel_child(worker.kernel, child);
    let result = adopt_new_kernel(worker, &i18n::t().error_start_kernel_silent);
    show_note(worker.state, worker.hwnd, None);
    result
}

/// Stop the kernel this program is responsible for, and stay in the tray.
///
/// The kernel is identified the way "force restart" identifies it: the PID the
/// elevated helper reported, then the configured image, then a process whose
/// image cannot be read at all. The last kind proves nothing, so ending it is
/// confirmed; the first two are ours. An elevated kernel can only be ended by the
/// helper, so that is the fallback when this process is refused.
fn stop_kernel_process(worker: &mut Worker) -> Option<String> {
    let known = state::kernel_path(worker.kernel);
    let Some(picked) = pick_running_kernel(worker, known.as_deref()) else {
        return Some(i18n::t().error_no_matching_kernel.to_string());
    };
    if !kernel_is_ours(worker, &picked, known.as_deref())
        && !confirm_foreign_end(worker, &picked, &i18n::t().menu_stop_kernel, |path, pid| {
            i18n::t().confirm_stop_kernel(path, pid)
        })
    {
        return None;
    }
    show_note(
        worker.state,
        worker.hwnd,
        Some(i18n::t().status_stopping_kernel.to_string()),
    );
    let outcome = match proc::stop_kernel(Some(picked.pid), &picked.path) {
        Ok(outcome) => outcome,
        Err(error) => {
            show_note(worker.state, worker.hwnd, None);
            return Some(error);
        }
    };
    // Refusal is what an elevated kernel looks like from here; the helper is the
    // only process that can end it, and it is asked even though the local stop
    // reported nothing else wrong.
    if kernel_still_running(picked.pid) && (picked.denied || outcome.denied > 0) {
        show_note(
            worker.state,
            worker.hwnd,
            Some(i18n::t().status_elevating_stop.to_string()),
        );
        let elevated =
            win::elevate::run_self_elevated(&win::elevate::kernel_stop_params(picked.pid));
        let code = match elevated {
            Ok(code) => code,
            Err(error) => {
                show_note(worker.state, worker.hwnd, None);
                return Some(error);
            }
        };
        // `HELPER_NOT_STOPPED` means the helper found no kernel of ours; the
        // presence check below is what tells that apart from a failed stop.
        if code < 0 && code != proc::HELPER_NOT_STOPPED {
            show_note(worker.state, worker.hwnd, None);
            return Some(helper_failure(code));
        }
    }
    // The direct evidence, never the stop report: a `stopped > 0` count has said
    // "stopped" about a kernel that was still running (ROADMAP, constraint 11).
    let remaining = kernel_still_running(picked.pid);
    show_note(worker.state, worker.hwnd, None);
    if remaining {
        return Some(i18n::t().error_kernel_not_stopped.to_string());
    }
    forget_stopped_kernel(worker);
    None
}

/// Stop the running kernel and start the one `tray.yml` describes.
///
/// This is the answer to "the kernel that is running is not the one this program
/// would start": another launcher's kernel, one left by an older session, or one
/// started by hand with its own `-d`/`-f`. Nothing can make such a process adopt
/// the settings in `tray.yml` — a command line is handed over when the process is
/// created — so it is ended and replaced, which is what makes every later answer
/// about the kernel come from `tray.yml`.
///
/// The kernel that gets ended is not necessarily one this program started, so it
/// is identified first: one whose image is not the configured one is replaced only
/// after the user confirms, and one whose image cannot be read at all — a kernel
/// with more rights than this process has — is ended and replaced by the elevated
/// helper. `taskkill /IM` is never used: only the process that was picked and the
/// launcher family around it.
fn force_restart_kernel(worker: &mut Worker) -> Option<String> {
    // Without a configured path there is nothing to start, and nothing to match the
    // running kernel against either.
    let Some(path) = state::kernel_path(worker.kernel) else {
        return Some(i18n::t().error_no_kernel_path.to_string());
    };
    let Some(picked) = pick_running_kernel(worker, Some(path.as_path())) else {
        // The entry is only clickable while a kernel is running: this is the race
        // between that and the click.
        return Some(i18n::t().error_no_matching_kernel.to_string());
    };
    if !kernel_is_ours(worker, &picked, Some(path.as_path()))
        && !confirm_foreign_end(
            worker,
            &picked,
            &i18n::t().menu_force_restart_kernel,
            |image, pid| i18n::t().confirm_force_restart(image, pid),
        )
    {
        // Saying no is not a failure: nothing happened, and the menu goes on
        // showing the kernel that is still running.
        return None;
    }
    show_note(
        worker.state,
        worker.hwnd,
        Some(i18n::t().status_force_restarting.to_string()),
    );
    let outcome = replace_kernel(worker, &path, &picked);
    show_note(worker.state, worker.hwnd, None);
    outcome
}

/// The replacement itself, with the "what is going on" note already up.
fn replace_kernel(worker: &mut Worker, path: &Path, picked: &proc::Process) -> Option<String> {
    // The command line the replacement gets is resolved before anything is ended:
    // a setting this program cannot use has to leave the running kernel alone
    // rather than end it and then report that nothing can be started.
    let args = match discover::launch_args(worker.settings, Some(path)) {
        Ok(args) => args,
        Err(error) => return Some(error),
    };
    // A kernel whose image cannot be read runs with more rights than this process
    // has, so the helper is the only thing that can end it — and it has to start
    // the replacement as well, or the new kernel would come back without the rights
    // the old one had.
    if picked.denied {
        return elevate_replacement(worker, picked.pid, &args);
    }
    match proc::stop_kernel(Some(picked.pid), path) {
        Err(error) => return Some(error),
        // The image was readable and the permission to end it was not there: the
        // same answer as above, reached from the other side.
        Ok(outcome) if outcome.denied > 0 => return elevate_replacement(worker, picked.pid, &args),
        Ok(_) => {}
    }
    // A kernel that survived a stop which looked successful would end up next to
    // the replacement, both of them bound to the same ports.
    if kernel_still_running(picked.pid) {
        return Some(i18n::t().error_kernel_still_running.to_string());
    }
    // The process is gone, so what was recorded for it is not evidence about the
    // kernel that is about to run.
    forget_kernel_process(worker);
    match proc::start(path, &args) {
        Ok(child) => state::write_kernel_child(worker.kernel, child),
        Err(error) => return Some(error),
    }
    adopt_new_kernel(worker, &i18n::t().error_restart_kernel_silent)
}

/// Have the elevated helper do both halves of the replacement.
///
/// The helper is handed the PID of the kernel to end and the command line the
/// replacement is to be started with. The image is not in the message: the helper
/// reads it from that process, so it can never be talked into starting an image of
/// the caller's choosing (`docs/ROADMAP.md`, hard constraint 9). The arguments are
/// handed in because they are the ones this program resolved from `tray.yml` — the
/// copy runs under another account, where that settings file is not necessarily
/// visible.
fn elevate_replacement(worker: &mut Worker, pid: u32, args: &[String]) -> Option<String> {
    let params = win::elevate::kernel_replace_params(pid, args);
    let code = match win::elevate::run_self_elevated(&params) {
        Ok(code) => code,
        Err(error) => return Some(error),
    };
    if code < 0 {
        return Some(helper_failure(code));
    }
    // The answer is the kernel the helper started: an elevated kernel's image path
    // cannot be read from here, so the PID is the identity this process keeps.
    forget_kernel_process(worker);
    state::write_kernel_pid(worker.state, (code > 0).then_some(code as u32));
    adopt_new_kernel(worker, &i18n::t().error_restart_kernel_silent)
}

/// Talk to the kernel that is running now: resolve the controller from it, and wait
/// briefly for it to answer.
///
/// The resolution is the point of a replacement — the kernel is this program's own
/// now, so the controller comes from `tray.yml` and from the kernel itself. A
/// controller the new kernel does not serve must not be kept: it belonged to the
/// kernel that was just replaced.
///
/// `silent` is the report for "started but did not answer": a restart and a manual
/// start are the same wait but not the same sentence.
fn adopt_new_kernel(worker: &mut Worker, silent: &str) -> Option<String> {
    // A replacement may be how a new binary is picked up, and it is certainly a
    // kernel with its own subscriptions: neither the version nor the providers
    // read from the old one describe this one.
    worker.version.clear();
    worker.providers_at = None;
    let path = state::kernel_path(worker.kernel);
    match discover::find_controller(worker.settings, path.as_deref()) {
        Ok(client) => worker.client = Some(client),
        // The kernel is up but there is nothing to ask it. Reporting why is more
        // useful than a replacement that reports success and cannot be used — and
        // the old client must go with the kernel it was resolved for.
        Err(error) => {
            worker.client = None;
            return Some(error);
        }
    }
    if wait_for_controller(worker.client.as_ref()) {
        None
    } else {
        Some(silent.to_string())
    }
}

/// Ask before a kernel this program did not start is ended. `title` names the
/// action and `question` is rendered against the image — or the words that stand
/// in for one that could not be read — and the PID.
fn confirm_foreign_end(
    worker: &Worker,
    process: &proc::Process,
    title: &str,
    question: impl Fn(&str, &str) -> String,
) -> bool {
    let messages = i18n::t();
    // There is no path to name for a process whose image could not be read, and
    // saying so is more honest than an empty path in the question.
    let path = if process.denied {
        messages.confirm_image_unreadable.to_string()
    } else {
        process.path.display().to_string()
    };
    win::confirm(
        worker.hwnd as HWND,
        title,
        &question(&path, &process.pid.to_string()),
    )
}

/// Turn TUN on or off.
///
/// The controller answers `204` even when the kernel could not create the
/// adapter — it only writes a log line — so the request itself proves nothing
/// and the read-back decides. A kernel that answers while TUN stays off is a
/// kernel without administrator rights, which is the one thing TUN needs: it is
/// replaced by an elevated one (a second, short-lived process of this program,
/// started through the UAC prompt) and the request is repeated.
fn set_tun(worker: &Worker, enable: bool) -> Option<String> {
    // TUN is a controller setting and is read back from the controller, so
    // without one there is nothing here that could be told it worked.
    let Some(client) = worker.client.as_ref() else {
        return Some(i18n::t().error_controller_unset.to_string());
    };
    if !enable {
        return client.set_tun(false).err();
    }
    if let Err(error) = client.set_tun(true) {
        return Some(error);
    }
    if read_tun(client) == Some(true) {
        return None;
    }
    let Some(pid) = our_kernel(worker) else {
        return Some(i18n::t().error_no_kernel_path.to_string());
    };
    let params = win::elevate::kernel_start_params(pid);

    // The helper blocks until it is done, and the UAC prompt is part of that, so
    // say what is happening before waiting; the note is cleared right after.
    show_note(
        worker.state,
        worker.hwnd,
        Some(i18n::t().status_elevating_kernel.to_string()),
    );
    let elevated = win::elevate::run_self_elevated(&params);
    show_note(worker.state, worker.hwnd, None);
    let code = match elevated {
        Ok(code) => code,
        Err(error) => return Some(error),
    };
    if code < 0 {
        return Some(helper_failure(code));
    }
    // A positive answer is the kernel the helper started: the tray cannot read an
    // elevated process's image path, so this PID is the identity it keeps — and
    // what "exit and stop mihomo" hands back to the helper later.
    state::write_kernel_pid(worker.state, (code > 0).then_some(code as u32));

    wait_for_kernel(client);
    if let Err(error) = client.set_tun(true) {
        return Some(error);
    }
    match read_tun(client) {
        Some(true) => None,
        _ => Some(i18n::t().error_tun_ineffective.to_string()),
    }
}

/// The TUN flag as the controller reports it, `None` while it cannot be read.
fn read_tun(client: &Client) -> Option<bool> {
    client.configs().ok().map(|(_, _, tun)| tun)
}

/// Ask for the rights to stop the kernel, and tell the UI thread to leave once it
/// is gone. The UAC prompt blocks this thread, exactly like the TUN restart.
fn stop_kernel_elevated(worker: &Worker) -> Option<String> {
    let Some(pid) = our_kernel(worker) else {
        return Some(i18n::t().error_no_kernel_path.to_string());
    };
    let params = win::elevate::kernel_stop_params(pid);

    show_note(
        worker.state,
        worker.hwnd,
        Some(i18n::t().status_elevating_stop.to_string()),
    );
    let elevated = win::elevate::run_self_elevated(&params);
    show_note(worker.state, worker.hwnd, None);
    match elevated {
        Err(error) => Some(error),
        // `HELPER_NOT_STOPPED` means the helper, which can see every kernel,
        // found none of ours: the process still running is somebody else's, and
        // the user asked to leave.
        Ok(proc::HELPER_OK | proc::HELPER_NOT_STOPPED) => {
            unsafe {
                PostMessageW(worker.hwnd as HWND, win::WM_EXIT, 0, 0);
            }
            None
        }
        Ok(code) => Some(helper_failure(code)),
    }
}

/// What a failed helper run means to the user. The helper names the reason, so it
/// does not have to be guessed from the exit code at every call site.
fn helper_failure(code: i32) -> String {
    let messages = i18n::t();
    match code {
        proc::HELPER_DENIED => messages.error_kernel_needs_admin.to_string(),
        proc::HELPER_UNREADABLE => messages.error_kernel_args.to_string(),
        proc::HELPER_NOT_STOPPED => messages.error_no_matching_kernel.to_string(),
        _ => messages.error_elevated_kernel_failed.to_string(),
    }
}

/// The kernel this program is responsible for, out of everything that is running.
///
/// One answer, two purposes (replacing it for TUN, ending it): the identity is the
/// same either way, and a wrong answer would be equally wrong for both.
///
/// * the PID the elevated helper reported comes first — an elevated process's
///   image path cannot be read from here, so a PID is the only identity the tray
///   holds — and a PID that is no longer in the process list is stale;
/// * then the path this program knows, compared through `proc::same_image` so a
///   scoop junction and the versioned directory it points at count as one kernel,
///   and preferring a real binary over the shim that carries the same name;
/// * then a kernel whose image cannot be read at all, which is what an elevated
///   kernel replaced by an earlier TUN enable looks like after a tray restart.
///
/// A *readable* kernel with a different image is somebody else's and is never
/// guessed at: replacing or ending it would be worse than reporting that ours was
/// not found.
fn pick_kernel(
    running: &[proc::Process],
    recorded: Option<u32>,
    known: Option<&Path>,
) -> Option<u32> {
    let matches = |path: &Path, skip_shims: bool| {
        running
            .iter()
            .find(|process| {
                !process.denied
                    && !(skip_shims && proc::is_shim(&process.path))
                    && proc::same_image(&process.path, path)
            })
            .map(|process| process.pid)
    };
    recorded
        .filter(|pid| running.iter().any(|process| process.pid == *pid))
        .or_else(|| known.and_then(|path| matches(path, true).or_else(|| matches(path, false))))
        .or_else(|| {
            running
                .iter()
                .find(|process| process.denied)
                .map(|process| process.pid)
        })
}

/// The kernel this program is responsible for right now, as a process snapshot.
///
/// `known` is the path discovery recorded at startup; `None` still lets
/// [`pick_kernel`] fall back to a recorded PID or an unreadable kernel.
fn pick_running_kernel(worker: &Worker, known: Option<&Path>) -> Option<proc::Process> {
    let running = proc::list_mihomo();
    let recorded = state::read(worker.state).kernel_pid;
    pick_kernel(&running, recorded, known)
        .and_then(|pid| running.into_iter().find(|process| process.pid == pid))
}

/// Whether a running kernel is one this program may end without asking: the PID
/// the elevated helper reported, or an image this program would start. An image
/// that cannot be read proves neither, so such a kernel is not ours.
fn kernel_is_ours(worker: &Worker, picked: &proc::Process, known: Option<&Path>) -> bool {
    state::read(worker.state).kernel_pid == Some(picked.pid)
        || (!picked.denied && known.is_some_and(|path| proc::same_image(&picked.path, path)))
}

/// The kernel this program is responsible for right now.
fn our_kernel(worker: &Worker) -> Option<u32> {
    let path = state::kernel_path(worker.kernel);
    pick_running_kernel(worker, path.as_deref()).map(|process| process.pid)
}

/// Wait, bounded, for a kernel that was just restarted to answer again.
fn wait_for_kernel(client: &Client) {
    let deadline = std::time::Instant::now() + KERNEL_START_BUDGET;
    while std::time::Instant::now() < deadline {
        if client.alive() {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Wait, bounded, for a kernel this program just started to answer.
///
/// Returns whether it answered within the budget. The kernel is probed where its
/// own configuration says it listens — the client that was resolved — with
/// `Client::alive` asking its own short question, so one iteration cannot take
/// the configured request timeout while the kernel is still coming up. Without a
/// controller there is nothing to wait for.
fn wait_for_controller(client: Option<&Client>) -> bool {
    let Some(client) = client else {
        return false;
    };
    let deadline = std::time::Instant::now() + KERNEL_STARTUP_BUDGET;
    while std::time::Instant::now() < deadline {
        if client.alive() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

/// Poke the UI window with a message it handles on its own thread.
fn post(hwnd: isize, message: u32) {
    unsafe {
        PostMessageW(hwnd as HWND, message, 0, 0);
    }
}

/// Publish what the worker is doing right now, so a menu the user opens while it
/// blocked says something.
fn show_note(state: &Shared, hwnd: isize, message: Option<String>) {
    state::write_status_note(state, message);
    post(hwnd, win::WM_REFRESH);
}

/// Rebuild the snapshot from the outside world.
///
/// Error ownership is split on purpose: the controller error is set and cleared
/// here (it must disappear once the controller answers again), while an action
/// error carries over until the next action replaces or clears it.
///
/// `web_url` is the panel template from `tray.yml`; the snapshot carries what it
/// resolves to against the controller, so the UI thread never needs the address.
fn refresh(
    client: Option<&Client>,
    web_url: &str,
    shared: &Shared,
    version: &mut String,
    providers: &mut Providers,
    providers_at: &mut Option<Instant>,
    outcome: Outcome,
) {
    let previous = state::read(shared);
    let mut snapshot = Snapshot {
        kernel_running: !proc::list_mihomo().is_empty(),
        sysproxy: win::proxy::is_enabled(),
        autostart: win::autostart::is_enabled(),
        action_error: previous.action_error,
        status_note: previous.status_note,
        kernel_pid: previous.kernel_pid,
        // Resolved once at startup, from the same settings and the same kernel
        // path this loop is still using: a refresh must not drop it, and has
        // nothing newer to say about it.
        mihomo_config: previous.mihomo_config,
        ..Default::default()
    };

    // With no controller to talk to the snapshot stays empty and the reason is
    // already in the error channel — the startup report or the last action. An
    // address invented here would only report an error about the wrong kernel.
    if let Some(client) = client {
        snapshot.web_ui_url = client.web_ui_url(web_url);
        match client.configs() {
            Ok((mode, port, tun)) => {
                snapshot.controller_ok = true;
                snapshot.mode = mode;
                snapshot.mixed_port = port;
                snapshot.tun = tun;
                if version.is_empty() {
                    // One extra request, only until it succeeds.
                    *version = client.version().unwrap_or_default();
                }
                snapshot.version = version.clone();
                if let Ok(proxies) = client.proxies() {
                    snapshot.groups = proxies.groups;
                    snapshot.node_latency = proxies.latency;
                }
                // The subscription's providers — their nodes, their latency and
                // when each was last updated — are only listed by
                // `/providers/proxies`, which is far larger than `/proxies` and
                // only changes when the kernel re-measures or a subscription is
                // fetched again, so it is read on its own slower cadence and
                // reused in between. A failed read keeps the last good answer
                // rather than emptying the menu: the previous one described the
                // same providers, seconds ago.
                if providers_at.is_none_or(|at| at.elapsed() >= PROVIDER_LATENCY_REFRESH) {
                    if let Ok(read) = client.providers() {
                        *providers = read;
                    }
                    *providers_at = Some(Instant::now());
                }
                snapshot.providers = providers.providers.clone();
                snapshot
                    .node_latency
                    .extend(providers.latency.iter().cloned());
            }
            Err(error) => {
                snapshot.controller_ok = false;
                snapshot.controller_error =
                    Some(i18n::t().error_controller_unreachable(&client.address(), &error));
            }
        }
    }

    if let Some(result) = outcome {
        snapshot.action_error = result;
    }

    state::write(shared, snapshot);
}

/// What the icon's ring shows, from what the last refresh saw.
///
/// TUN beats the system proxy and both beat a kernel that only answers. A kernel
/// that does not answer beats everything: a registry entry claiming the system
/// proxy is on while nothing serves it is exactly what the user has to see. The
/// proxy mode is the icon's centre and an independent axis — see `icon::Mode`.
fn icon_state(snapshot: &Snapshot) -> State {
    if !snapshot.controller_ok {
        State::Unreachable
    } else if snapshot.tun {
        State::Tun
    } else if snapshot.sysproxy {
        State::SystemProxy
    } else {
        State::Ready
    }
}

fn tooltip(snapshot: &Snapshot) -> String {
    let messages = i18n::t();
    let mut text = String::from("mihomo-tray\n");
    text.push_str(&snapshot.status_line());
    if let Some(note) = snapshot.status_note.as_deref() {
        text.push_str(&format!("\n{note}"));
    }
    if snapshot.controller_ok {
        if !snapshot.version.is_empty() {
            text.push_str(&format!("\n{}", messages.tooltip_kernel(&snapshot.version)));
        }
        text.push_str(&format!(
            "\n{}",
            messages.tooltip_proxy_tun(
                if snapshot.sysproxy {
                    &messages.state_on
                } else {
                    &messages.state_off
                },
                if snapshot.tun {
                    &messages.state_on
                } else {
                    &messages.state_off
                }
            )
        ));
        if snapshot.mixed_port > 0 {
            text.push_str(&format!("\n{}", messages.tooltip_port(snapshot.mixed_port)));
        }
    }
    if let Some(error) = snapshot.error() {
        text.push_str(&format!("\n⚠ {error}"));
    }
    // `szTip` is 128 UTF-16 units *including* the terminator, so truncate by
    // code units rather than scalar values and keep one unit free.
    let units: Vec<u16> = text.encode_utf16().take(127).collect();
    String::from_utf16_lossy(&units)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    /// A controller that stays up: it acknowledges `POST /restart` the way mihomo
    /// does and answers every later probe with a body [`Client::alive`] accepts.
    ///
    /// The single-shot server in `mihomo::api` cannot play this part — the restart
    /// flow asks the controller more than once and has to see it come back.
    fn spawn_controller() -> String {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind fake controller");
        let port = listener
            .local_addr()
            .expect("fake controller address")
            .port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                // Read the request head (neither route sends a body), then answer.
                let mut head = Vec::new();
                let mut chunk = [0u8; 256];
                while let Ok(read) = stream.read(&mut chunk) {
                    if read == 0 {
                        break;
                    }
                    head.extend_from_slice(&chunk[..read]);
                    if head.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let payload = r#"{"status":"ok","version":"mihomo v1.19.31"}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        format!("127.0.0.1:{port}")
    }

    #[test]
    fn restarting_the_kernel_drops_the_old_process_and_replaces_the_client() {
        let address = spawn_controller();
        // The controller is what the client talks to, so it has to resolve from the
        // settings; a kernel is not needed for the restart request itself.
        let settings = Settings {
            controller_address: address.clone(),
            ..Settings::default()
        };
        let state = state::shared();
        let kernel = state::kernel_slot();
        state::write_kernel_pid(&state, Some(4321));
        let child = proc::KernelChild::adopt(
            std::process::Command::new("cmd")
                .args(["/c", "exit"])
                .stdout(std::process::Stdio::null())
                .spawn()
                .expect("start a stand-in for the kernel process"),
        );
        state::write_kernel_child(&kernel, child);
        let mut worker = Worker {
            client: Some(Client::new(&address, "", 2000).expect("client")),
            settings: &settings,
            state: &state,
            hwnd: 0,
            kernel: &kernel,
            version: "mihomo v1.19.30 (old image)".to_string(),
            providers: Providers::default(),
            providers_at: None,
        };

        assert_eq!(restart_kernel(&mut worker), None);

        // The restarted kernel is a new process: the PID and the handle describe one
        // that is gone, and keeping the PID is what makes the exit path ask for
        // administrator rights for nothing.
        assert_eq!(state::read(&state).kernel_pid, None);
        assert!(state::take_kernel_child(&kernel).is_none());
        // A different image may be running now, and the version is read once.
        assert!(worker.version.is_empty());
        assert!(
            worker.providers_at.is_none(),
            "the providers read from the old kernel are not this kernel's"
        );
        assert!(worker.client.is_some(), "the controller stays usable");
    }

    #[test]
    fn stopping_the_kernel_forgets_its_process_and_controller() {
        let address = spawn_controller();
        let settings = Settings {
            controller_address: address.clone(),
            ..Settings::default()
        };
        let state = state::shared();
        let kernel = state::kernel_slot();
        state::write_kernel_pid(&state, Some(4321));
        let child = proc::KernelChild::adopt(
            std::process::Command::new("cmd")
                .args(["/c", "exit"])
                .stdout(std::process::Stdio::null())
                .spawn()
                .expect("start a stand-in for the kernel process"),
        );
        state::write_kernel_child(&kernel, child);
        let mut worker = Worker {
            client: Some(Client::new(&address, "", 2000).expect("client")),
            settings: &settings,
            state: &state,
            hwnd: 0,
            kernel: &kernel,
            version: "mihomo v1.19.31".to_string(),
            providers: Providers::default(),
            providers_at: Some(Instant::now()),
        };

        forget_stopped_kernel(&mut worker);

        // The kernel is gone: its PID and handle would make the exit path ask for
        // administrator rights for nothing.
        assert_eq!(state::read(&state).kernel_pid, None);
        assert!(state::take_kernel_child(&kernel).is_none());
        // The controller was resolved against the kernel that is gone. Keeping it
        // would turn the deliberate stop into "controller unreachable" on every
        // refresh.
        assert!(worker.client.is_none());
        assert!(worker.version.is_empty());
        assert!(worker.providers_at.is_none());
    }

    #[test]
    fn the_icon_shows_the_strongest_state() {
        let dead = Snapshot::default();
        assert_eq!(icon_state(&dead), State::Unreachable);

        let ready = Snapshot {
            controller_ok: true,
            ..Default::default()
        };
        assert_eq!(icon_state(&ready), State::Ready);

        let proxied = Snapshot {
            controller_ok: true,
            sysproxy: true,
            ..Default::default()
        };
        assert_eq!(icon_state(&proxied), State::SystemProxy);

        let tunnelled = Snapshot {
            controller_ok: true,
            sysproxy: true,
            tun: true,
            ..Default::default()
        };
        assert_eq!(icon_state(&tunnelled), State::Tun);

        // What the registry says proves nothing while the kernel is not answering.
        let lying = Snapshot {
            sysproxy: true,
            tun: true,
            ..Default::default()
        };
        assert_eq!(icon_state(&lying), State::Unreachable);
    }

    fn process(pid: u32, path: &str, denied: bool) -> proc::Process {
        proc::Process {
            pid,
            parent: 0,
            path: PathBuf::from(path),
            denied,
        }
    }

    const KERNEL: &str = r"D:\App\Scoop\apps\mihomo-v3\current\mihomo.exe";
    const STRANGER: &str = r"C:\other\mihomo.exe";
    const SHIM: &str = r"D:\App\Scoop\shims\mihomo.exe";

    #[test]
    fn the_kernel_is_picked_by_pid_then_by_path_then_by_being_unreadable() {
        let running = vec![process(1, KERNEL, false), process(2, STRANGER, false)];
        let ours = Some(Path::new(KERNEL));
        assert_eq!(pick_kernel(&running, None, ours), Some(1));

        // Nothing of ours is running: a readable stranger is never picked, not
        // even when it is the only kernel there is.
        let elsewhere = Some(Path::new(r"C:\nowhere\mihomo.exe"));
        assert_eq!(pick_kernel(&running, None, elsewhere), None);
        let single = vec![process(4, STRANGER, false)];
        assert_eq!(pick_kernel(&single, None, elsewhere), None);
        assert_eq!(pick_kernel(&single, None, None), None);

        // A kernel whose image cannot be read might be ours: that is what an
        // elevated one replaced by TUN looks like after a tray restart.
        let unreadable = vec![process(3, "", true)];
        assert_eq!(pick_kernel(&unreadable, None, elsewhere), Some(3));
        assert_eq!(pick_kernel(&unreadable, None, None), Some(3));

        // A launcher is used when the real kernel under it is not running.
        let launcher = vec![process(5, SHIM, false), process(6, STRANGER, false)];
        assert_eq!(pick_kernel(&launcher, None, Some(Path::new(SHIM))), Some(5));
    }

    #[test]
    fn the_kernel_the_helper_started_wins_by_pid() {
        let running = vec![process(1, KERNEL, false), process(2, STRANGER, false)];
        let ours = Some(Path::new(KERNEL));
        // The PID the helper reported is the kernel this program owns, even when
        // its image path points somewhere else entirely.
        assert_eq!(pick_kernel(&running, Some(2), ours), Some(2));
        // A PID that is no longer running is stale and must be ignored.
        assert_eq!(pick_kernel(&running, Some(99), ours), Some(1));
        assert_eq!(pick_kernel(&running, Some(0), ours), Some(1));
    }
}
