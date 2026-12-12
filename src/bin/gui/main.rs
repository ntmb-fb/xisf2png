//! xisf2png desktop GUI (Iced). Same engine as the CLI; the batch runs on a
//! worker thread and streams progress back to the window.

// Hide the console window on Windows release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod instance;
mod shell;
mod style;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

use iced::futures::channel::mpsc as futures_mpsc;
use iced::futures::{SinkExt, StreamExt};
use iced::keyboard;
use iced::widget::{
    self, button, center, checkbox, column, container, image, opaque, operation, pick_list,
    progress_bar, row, rule, scrollable, space, stack, text, text_input, tooltip,
};
use iced::{
    Alignment, Color, Element, Event, Font, Length, Size, Subscription, Task, Theme, event, window,
};
use style::ThemeChoice;
use xisf2png::{FileStatus, Options, Progress, Summary};

const ICON_BYTES: &[u8] = include_bytes!("../../../assets/icon-256.png");
const WINDOW_SIZE: Size = Size::new(820.0, 680.0);
const MIN_WINDOW_SIZE: Size = Size::new(640.0, 480.0);

/// Monitor height (physical pixels) that the UI is designed for at 100%.
/// Taller monitors get a proportionally larger UI: 2160 (4K) → 150%,
/// 2880 (5K) → 200%.
const REFERENCE_MONITOR_HEIGHT: f32 = 1440.0;

const LABEL_WIDTH: f32 = 112.0;
const NAME_PROMPT_INPUT_ID: &str = "name-prompt-input";
const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

static INCOMING_RX: OnceLock<Mutex<Option<futures_mpsc::UnboundedReceiver<Vec<PathBuf>>>>> =
    OnceLock::new();

#[cfg(windows)]
fn attach_parent_console() {
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn AttachConsole(dw_process_id: u32) -> i32;
    }
    // SAFETY: standard Win32 call with no pointer arguments; failure simply
    // means there is no parent console (e.g., launched from Explorer).
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

#[cfg(not(windows))]
fn attach_parent_console() {}

fn main() -> iced::Result {
    // Scriptable desktop integration & info flags (also used by tests and installers).
    if let Some(flag) = std::env::args().nth(1).filter(|a| a.starts_with('-')) {
        attach_parent_console();
        let outcome = match flag.as_str() {
            "--install-context-menu" => shell::install(),
            "--uninstall-context-menu" => shell::uninstall(),
            "--context-menu-status" => shell::Outcome {
                ok: true,
                message: if shell::is_installed() {
                    "installed".into()
                } else {
                    "not installed".into()
                },
            },
            "--version" | "-V" => shell::Outcome {
                ok: true,
                message: format!("xisf2png-gui {}", xisf2png::VERSION),
            },
            "--help" | "-h" => shell::Outcome {
                ok: true,
                message: format!(
                    "xisf2png-gui {} - desktop GUI for xisf2png\n\n\
                     Usage:\n\
                     \x20 xisf2png-gui [file|folder ...]\n\
                     \x20 xisf2png-gui --install-context-menu | --uninstall-context-menu | --context-menu-status\n\
                     \x20 xisf2png-gui --version | --help",
                    xisf2png::VERSION
                ),
            },
            other => shell::Outcome {
                ok: false,
                message: format!(
                    "unknown option {other}; use --install-context-menu, --uninstall-context-menu, --context-menu-status, --version or --help"
                ),
            },
        };
        println!("{}", outcome.message);
        std::process::exit(i32::from(!outcome.ok));
    }

    // Files / folders given on the command line (Explorer "Open with",
    // right-click verb, `xisf2png-gui a.xisf b.fits`, `open --args` ...).
    let initial = instance::paths_from_args();

    // If another window is already open, hand the paths to it and quit.
    let listener = match instance::claim(&initial) {
        instance::Claim::Primary(l) => l,
        instance::Claim::Forwarded => return Ok(()),
    };

    let has_ipc = if let Some(l) = listener {
        let (tx, rx) = futures_mpsc::unbounded();
        let _ = INCOMING_RX.set(Mutex::new(Some(rx)));
        instance::serve(l, move |paths| tx.unbounded_send(paths).is_ok());
        true
    } else {
        false
    };

    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    let mut win = window::Settings {
        size: WINDOW_SIZE,
        min_size: Some(MIN_WINDOW_SIZE),
        icon: window::icon::from_file_data(ICON_BYTES, None).ok(),
        ..Default::default()
    };
    #[cfg(target_os = "linux")]
    {
        win.platform_specific.application_id = "xisf2png".into();
    }

    iced::application(
        move || App::new(initial.clone(), has_ipc),
        App::update,
        App::view,
    )
    .title(|_: &App| format!("xisf2png {}", xisf2png::VERSION))
    .window(win)
    .exit_on_close_request(false)
    .subscription(App::subscription)
    .theme(App::theme)
    .scale_factor(App::scale)
    .font(xisf2png::post::bundled_font_bytes())
    .run()
}

fn incoming_stream() -> impl iced::futures::Stream<Item = Message> {
    iced::stream::channel(16, |mut output: futures_mpsc::Sender<Message>| async move {
        let rx = INCOMING_RX
            .get()
            .and_then(|cell| cell.lock().ok().and_then(|mut guard| guard.take()));
        if let Some(mut rx) = rx {
            while let Some(paths) = rx.next().await {
                if output.send(Message::IncomingPaths(paths)).await.is_err() {
                    break;
                }
            }
        }
        std::future::pending::<()>().await;
    })
}

#[derive(Debug, Clone, Copy)]
enum BrowseKind {
    InputFolder,
    OutputFolder,
    FontFile,
    AddFiles,
}

#[derive(Debug, Clone, Copy)]
enum ZoomKey {
    In,
    Out,
    Reset,
}

#[derive(Debug, Clone)]
enum Message {
    InputDirChanged(String),
    OutputDirChanged(String),
    FontFileChanged(String),
    Browse(BrowseKind),
    PickedFolder(BrowseKind, Option<PathBuf>),
    PickedFile(Option<PathBuf>),
    PickedFiles(Option<Vec<PathBuf>>),
    RemoveFile(usize),
    ClearFiles,
    SetRecursive(bool),
    SetOverwrite(bool),
    SetPngOnly(bool),
    SetResize4k(bool),
    SetLookup(bool),
    SetAskNames(bool),
    ToggleIntegration,
    RunShellAction,
    Start,
    Cancel,
    Tick,
    NameInputChanged(String),
    SubmitName,
    SkipName,
    SetTheme(ThemeChoice),
    IncomingPaths(Vec<PathBuf>),
    FileHovered,
    FilesHoveredLeft,
    FileDropped(PathBuf),
    AutoZoom(f32),
    Zoom(ZoomKey),
    CloseRequested(window::Id),
    FinishClose(window::Id),
    EscapePressed,
}

/// Messages from the worker thread.
enum Msg {
    Progress(Progress),
    /// An object has no nickname (or lookup failed): ask for one. The worker
    /// waits for the answer on `reply` (`None` = go without).
    AskName {
        designation: String,
        kind: String,
        reply: Sender<Option<String>>,
    },
    Done(Result<Summary, String>),
}

/// A nickname question waiting for the user.
struct NamePrompt {
    designation: String,
    kind: String,
    text: String,
    reply: Sender<Option<String>>,
}

struct Job {
    rx: Receiver<Msg>,
    cancel: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    png_only: bool,
    input_kind: &'static str,
}

/// Completed batch summary together with the mode that produced it, so
/// changing checkboxes afterwards does not rewrite the summary text.
struct RunSummary {
    summary: Summary,
    png_only: bool,
    input_kind: &'static str,
}

struct App {
    // Form
    input_dir: String,
    output_dir: String,
    recursive: bool,
    overwrite: bool,
    resize4k: bool,
    png_only: bool,
    lookup: bool,
    /// Ask for a nickname when none is found or lookup fails.
    ask_names: bool,
    font_file: String,
    /// Explicit files (right-click selection, drag and drop, "Add files…").
    /// When non-empty they are processed instead of scanning `input_dir`.
    files: Vec<PathBuf>,

    // IPC & drop state
    has_ipc: bool,
    pending_paths: Vec<PathBuf>,
    drop_hover: bool,
    picking: bool,

    // Desktop integration (right-click / Open with)
    integration_open: bool,
    integration_installed: bool,
    integration_msg: Option<(bool, String)>,

    // Run state
    job: Option<Job>,
    name_prompt: Option<NamePrompt>,
    log: Vec<Progress>,
    done: usize,
    total: usize,
    summary: Option<RunSummary>,
    error: Option<String>,
    spinner_tick: usize,

    // Appearance & zoom
    theme_choice: ThemeChoice,
    icon_handle: image::Handle,
    auto_zoom: f32,
    key_zoom: f32,
}

impl Default for App {
    fn default() -> Self {
        Self {
            input_dir: String::new(),
            output_dir: String::new(),
            recursive: false,
            overwrite: false,
            resize4k: true,
            png_only: false,
            lookup: true,
            ask_names: true,
            font_file: String::new(),
            files: Vec::new(),
            has_ipc: false,
            pending_paths: Vec::new(),
            drop_hover: false,
            picking: false,
            integration_open: false,
            integration_installed: false,
            integration_msg: None,
            job: None,
            name_prompt: None,
            log: Vec::new(),
            done: 0,
            total: 0,
            summary: None,
            error: None,
            spinner_tick: 0,
            theme_choice: ThemeChoice::Custom(style::LOOKS[0]),
            icon_handle: image::Handle::from_bytes(ICON_BYTES),
            auto_zoom: 1.0,
            key_zoom: 1.0,
        }
    }
}

fn canonical_or_self(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

fn detect_auto_zoom() -> Task<Message> {
    window::oldest().then(|id| {
        let Some(id) = id else {
            return Task::none();
        };
        window::monitor_size(id).then(move |monitor| {
            window::scale_factor(id).map(move |native| {
                let Some(monitor) = monitor else {
                    return Message::AutoZoom(1.0);
                };
                let physical_height = monitor.height * native;
                let wanted = ((physical_height / REFERENCE_MONITOR_HEIGHT) * 4.0).round() / 4.0;
                let zoom = (wanted.max(native) / native).clamp(1.0, 3.0);
                Message::AutoZoom(zoom)
            })
        })
    })
}

impl App {
    fn new(initial: Vec<PathBuf>, has_ipc: bool) -> (Self, Task<Message>) {
        let mut app = Self {
            has_ipc,
            integration_installed: shell::is_installed(),
            theme_choice: config::load_theme(),
            ..Self::default()
        };
        app.add_paths(initial);
        (app, detect_auto_zoom())
    }

    fn scale(&self) -> f32 {
        (self.auto_zoom * self.key_zoom).clamp(0.5, 4.0)
    }

    fn theme(&self) -> Theme {
        self.theme_choice.theme()
    }

    fn subscription(&self) -> Subscription<Message> {
        let events = event::listen_with(|event, status, _id| match event {
            Event::Window(window::Event::FileHovered(_)) => Some(Message::FileHovered),
            Event::Window(window::Event::FilesHoveredLeft) => Some(Message::FilesHoveredLeft),
            Event::Window(window::Event::FileDropped(path)) => Some(Message::FileDropped(path)),
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(keyboard::key::Named::Escape),
                ..
            }) => Some(Message::EscapePressed),
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Character(c),
                modifiers,
                ..
            }) if modifiers.command() && status == event::Status::Ignored => match c.as_str() {
                "+" | "=" => Some(Message::Zoom(ZoomKey::In)),
                "-" => Some(Message::Zoom(ZoomKey::Out)),
                "0" => Some(Message::Zoom(ZoomKey::Reset)),
                _ => None,
            },
            _ => None,
        });

        let mut subs = vec![
            events,
            window::close_requests().map(Message::CloseRequested),
        ];
        if self.has_ipc {
            subs.push(Subscription::run(incoming_stream));
        }
        if self.job.is_some() {
            subs.push(iced::time::every(Duration::from_millis(50)).map(|_| Message::Tick));
        }
        Subscription::batch(subs)
    }

    fn options(&self) -> Options {
        let input = self.input_dir.trim();
        let output = self.output_dir.trim();
        let font = self.font_file.trim();
        let file_mode = !self.files.is_empty();
        Options {
            input_dir: PathBuf::from(if input.is_empty() { "." } else { input }),
            output_dir: (!output.is_empty()).then(|| PathBuf::from(output)),
            recursive: !file_mode && self.recursive,
            overwrite: self.overwrite,
            resize4k: self.resize4k,
            png_only: !file_mode && self.png_only,
            font: (!font.is_empty()).then(|| PathBuf::from(font)),
            lookup: self.lookup,
            files: self.files.clone(),
            concurrency: 0,
        }
    }

    /// Take in paths from the command line, another instance, or a drop:
    /// files join the file list; dropping a folder alone switches back to
    /// folder mode with that folder as `input_dir`.
    fn add_paths(&mut self, paths: Vec<PathBuf>) {
        let mut added_file = false;
        let mut last_dir: Option<PathBuf> = None;
        for p in paths {
            if p.is_dir() {
                last_dir = Some(p);
            } else if p.is_file() {
                let canon = canonical_or_self(&p);
                let already = self
                    .files
                    .iter()
                    .any(|existing| canonical_or_self(existing) == canon);
                if !already {
                    self.files.push(p);
                }
                added_file = true;
            }
        }
        if let Some(dir) = last_dir {
            self.input_dir = dir.display().to_string();
            if !added_file {
                self.files.clear();
            }
        }
    }

    fn start(&mut self) {
        let opts = self.options();
        let png_only = opts.png_only;
        let input_kind = opts.input_kind();
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();

        self.log.clear();
        self.done = 0;
        self.total = 0;
        self.summary = None;
        self.error = None;
        self.spinner_tick = 0;

        let cancel_flag = Arc::clone(&cancel);
        let ask_names = self.ask_names;
        let handle = std::thread::spawn(move || {
            // Hand the question to the UI thread and wait for the answer.
            let ask = |designation: &str, kind: &str| {
                if cancel_flag.load(Ordering::Relaxed) {
                    return None;
                }
                let (reply, answer) = mpsc::channel();
                tx.send(Msg::AskName {
                    designation: designation.to_string(),
                    kind: kind.to_string(),
                    reply,
                })
                .ok()?;
                answer.recv().ok().flatten()
            };
            let ask: Option<&xisf2png::AskName> = if ask_names { Some(&ask) } else { None };
            let result = xisf2png::run_asking(&opts, &cancel_flag, ask, &mut |p| {
                let _ = tx.send(Msg::Progress(p.clone()));
            });
            let _ = tx.send(Msg::Done(result));
        });

        self.job = Some(Job {
            rx,
            cancel,
            handle: Some(handle),
            png_only,
            input_kind,
        });
    }

    /// Pull everything the worker has sent so far. Returns `true` if a
    /// nickname prompt was just opened and needs keyboard focus.
    fn poll(&mut self) -> bool {
        let Some(job) = &mut self.job else {
            return false;
        };
        let mut finished = false;
        let mut disconnected = false;
        let mut opened_prompt = false;
        loop {
            match job.rx.try_recv() {
                Ok(Msg::Progress(p)) => {
                    self.done = p.index;
                    self.total = p.total;
                    self.log.push(p);
                }
                Ok(Msg::AskName {
                    designation,
                    kind,
                    reply,
                }) => {
                    self.name_prompt = Some(NamePrompt {
                        designation,
                        kind,
                        text: String::new(),
                        reply,
                    });
                    opened_prompt = true;
                }
                Ok(Msg::Done(Ok(s))) => {
                    self.total = s.total;
                    self.summary = Some(RunSummary {
                        summary: s,
                        png_only: job.png_only,
                        input_kind: job.input_kind,
                    });
                    finished = true;
                }
                Ok(Msg::Done(Err(e))) => {
                    self.error = Some(e);
                    finished = true;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
        if finished || disconnected {
            if disconnected && !finished && self.error.is_none() && self.summary.is_none() {
                self.error = Some("Worker thread ended unexpectedly.".to_string());
            }
            if let Some(h) = job.handle.take() {
                let _ = h.join();
            }
            self.job = None;
            self.name_prompt = None;
            if !self.pending_paths.is_empty() {
                let queued = std::mem::take(&mut self.pending_paths);
                self.add_paths(queued);
            }
        }
        opened_prompt
    }

    fn browse(&mut self, kind: BrowseKind) -> Task<Message> {
        if self.picking || self.job.is_some() {
            return Task::none();
        }
        self.picking = true;
        match kind {
            BrowseKind::InputFolder | BrowseKind::OutputFolder => {
                let start = match kind {
                    BrowseKind::InputFolder => self.input_dir.trim().to_string(),
                    BrowseKind::OutputFolder => {
                        let out = self.output_dir.trim();
                        if out.is_empty() {
                            self.input_dir.trim().to_string()
                        } else {
                            out.to_string()
                        }
                    }
                    _ => String::new(),
                };
                let mut dlg = rfd::AsyncFileDialog::new();
                if !start.is_empty() && Path::new(&start).is_dir() {
                    dlg = dlg.set_directory(&start);
                }
                Task::perform(
                    async move { dlg.pick_folder().await.map(|h| h.path().to_path_buf()) },
                    move |picked| Message::PickedFolder(kind, picked),
                )
            }
            BrowseKind::FontFile => {
                let dlg = rfd::AsyncFileDialog::new().add_filter("Fonts", &["ttf", "otf"]);
                Task::perform(
                    async move { dlg.pick_file().await.map(|h| h.path().to_path_buf()) },
                    Message::PickedFile,
                )
            }
            BrowseKind::AddFiles => {
                let mut exts: Vec<&str> = shell::EXTENSIONS.to_vec();
                exts.push("png");
                let dlg = rfd::AsyncFileDialog::new()
                    .add_filter("Astro images", &exts)
                    .add_filter("All files", &["*"]);
                Task::perform(
                    async move {
                        dlg.pick_files().await.map(|handles| {
                            handles
                                .into_iter()
                                .map(|h| h.path().to_path_buf())
                                .collect()
                        })
                    },
                    Message::PickedFiles,
                )
            }
        }
    }

    fn update(&mut self, msg: Message) -> Task<Message> {
        let running = self.job.is_some();
        match msg {
            Message::InputDirChanged(s) if !running => {
                self.input_dir = s;
            }
            Message::OutputDirChanged(s) if !running => {
                self.output_dir = s;
            }
            Message::FontFileChanged(s) if !running => {
                self.font_file = s;
            }
            Message::Browse(kind) => return self.browse(kind),
            Message::PickedFolder(kind, picked) => {
                self.picking = false;
                if let Some(p) = picked {
                    let s = p.display().to_string();
                    match kind {
                        BrowseKind::InputFolder => self.input_dir = s,
                        BrowseKind::OutputFolder => self.output_dir = s,
                        _ => {}
                    }
                }
            }
            Message::PickedFile(picked) => {
                self.picking = false;
                if let Some(p) = picked {
                    self.font_file = p.display().to_string();
                }
            }
            Message::PickedFiles(picked) => {
                self.picking = false;
                if let Some(paths) = picked {
                    self.add_paths(paths);
                }
            }
            Message::RemoveFile(idx) if !running => {
                if idx < self.files.len() {
                    self.files.remove(idx);
                }
            }
            Message::ClearFiles if !running => {
                self.files.clear();
            }
            Message::SetRecursive(v) if !running => self.recursive = v,
            Message::SetOverwrite(v) if !running => self.overwrite = v,
            Message::SetPngOnly(v) if !running => self.png_only = v,
            Message::SetResize4k(v) if !running => self.resize4k = v,
            Message::SetLookup(v) if !running => self.lookup = v,
            Message::SetAskNames(v) if !running => self.ask_names = v,
            Message::ToggleIntegration => {
                self.integration_open = !self.integration_open;
            }
            Message::RunShellAction => {
                let outcome = if self.integration_installed {
                    shell::uninstall()
                } else {
                    shell::install()
                };
                self.integration_installed = shell::is_installed();
                self.integration_msg = Some((outcome.ok, outcome.message));
            }
            Message::Start if !running => {
                self.start();
            }
            Message::Cancel => {
                if let Some(job) = &self.job {
                    job.cancel.store(true, Ordering::Relaxed);
                }
                self.name_prompt = None;
            }
            Message::Tick => {
                self.spinner_tick = (self.spinner_tick + 1) % SPINNER_FRAMES.len();
                if self.poll() {
                    return operation::focus(widget::Id::new(NAME_PROMPT_INPUT_ID));
                }
            }
            Message::NameInputChanged(s) => {
                if let Some(prompt) = &mut self.name_prompt {
                    prompt.text = s;
                }
            }
            Message::SubmitName => {
                if let Some(prompt) = self.name_prompt.take() {
                    let _ = prompt.reply.send(Some(prompt.text));
                }
            }
            Message::SkipName | Message::EscapePressed => {
                if let Some(prompt) = self.name_prompt.take() {
                    let _ = prompt.reply.send(None);
                }
            }
            Message::SetTheme(choice) => {
                config::save_theme(&choice);
                self.theme_choice = choice;
            }
            Message::IncomingPaths(paths) => {
                if !paths.is_empty() {
                    if running {
                        self.pending_paths.extend(paths);
                    } else {
                        self.add_paths(paths);
                    }
                }
                return window::oldest().and_then(window::gain_focus);
            }
            Message::FileHovered if !running => {
                self.drop_hover = true;
            }
            Message::FilesHoveredLeft => {
                self.drop_hover = false;
            }
            Message::FileDropped(path) => {
                self.drop_hover = false;
                if !running {
                    self.add_paths(vec![path]);
                }
            }
            Message::AutoZoom(z) => {
                let first = (self.auto_zoom - z).abs() > f32::EPSILON;
                self.auto_zoom = z;
                if first && z > 1.0 {
                    return window::oldest().then(move |id| match id {
                        Some(id) => window::monitor_size(id).then(move |m| {
                            let mut w = WINDOW_SIZE.width * z;
                            let mut h = WINDOW_SIZE.height * z;
                            if let Some(m) = m {
                                w = w.min(m.width * 0.9);
                                h = h.min(m.height * 0.9);
                            }
                            window::resize(id, Size::new(w, h))
                        }),
                        None => Task::none(),
                    });
                }
            }
            Message::Zoom(k) => match k {
                ZoomKey::In => self.key_zoom = (self.key_zoom + 0.1).min(2.5),
                ZoomKey::Out => self.key_zoom = (self.key_zoom - 0.1).max(0.5),
                ZoomKey::Reset => self.key_zoom = 1.0,
            },
            Message::CloseRequested(id) => {
                if let Some(mut job) = self.job.take() {
                    job.cancel.store(true, Ordering::Relaxed);
                    self.name_prompt = None;
                    let handle = job.handle.take();
                    let (done_tx, done_rx) = iced::futures::channel::oneshot::channel();
                    std::thread::spawn(move || {
                        if let Some(h) = handle {
                            let _ = h.join();
                        }
                        let _ = done_tx.send(());
                    });
                    return Task::perform(
                        async move {
                            let _ = done_rx.await;
                        },
                        move |()| Message::FinishClose(id),
                    );
                }
                return window::close(id);
            }
            Message::FinishClose(id) => {
                return window::close(id);
            }
            _ => {}
        }
        Task::none()
    }

    fn view(&self) -> Element<'_, Message> {
        let theme = self.theme();
        let running = self.job.is_some();
        let file_mode = !self.files.is_empty();
        let effective_png_only = !file_mode && self.png_only;
        let muted = style::muted_text(&theme);

        // ---- Header ---------------------------------------------------------
        let header = container(
            row![
                image(self.icon_handle.clone()).width(32).height(32),
                column![
                    row![
                        text("xisf2png").size(18),
                        container(text(format!("v{}", xisf2png::VERSION)).size(11))
                            .padding([2, 8])
                            .style(style::pill_badge),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                    text("XISF / FITS → PNG batch converter")
                        .size(12)
                        .color(muted),
                ]
                .spacing(2),
                space().width(Length::Fill),
                theme_picker(&self.theme_choice),
            ]
            .spacing(12)
            .align_y(Alignment::Center),
        )
        .padding([10, 14])
        .width(Length::Fill)
        .style(style::header);

        // ---- Inputs & Options card ------------------------------------------
        let mut inputs = column![].spacing(8);

        if file_mode {
            let count = self.files.len();
            let add_btn = button("Add files…")
                .padding([5, 12])
                .style(style::tonal)
                .on_press_maybe((!running).then_some(Message::Browse(BrowseKind::AddFiles)));
            let clear_btn = button("Clear")
                .padding([5, 12])
                .style(style::danger)
                .on_press_maybe((!running).then_some(Message::ClearFiles));

            inputs = inputs.push(
                row![
                    text("Files").width(LABEL_WIDTH),
                    container(text(format!("{count} selected")).size(12))
                        .padding([3, 10])
                        .style(style::pill_badge),
                    add_btn,
                    clear_btn,
                ]
                .spacing(8)
                .align_y(Alignment::Center),
            );

            let mut file_rows = column![].spacing(3);
            for (idx, f) in self.files.iter().enumerate() {
                let name = f
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let remove_btn = button(text("×").size(13))
                    .padding([1, 7])
                    .style(style::ghost)
                    .on_press_maybe((!running).then_some(Message::RemoveFile(idx)));
                let name_label = tip(
                    text(name).font(Font::MONOSPACE).size(12),
                    f.display().to_string(),
                );
                file_rows = file_rows.push(
                    row![tip(remove_btn, "Remove file"), name_label,]
                        .spacing(6)
                        .align_y(Alignment::Center),
                );
            }
            inputs = inputs.push(
                container(
                    scrollable(file_rows)
                        .width(Length::Fill)
                        .height(Length::Shrink),
                )
                .padding(8)
                .max_height(115)
                .width(Length::Fill)
                .style(style::inner_panel),
            );
        } else {
            inputs = inputs.push(path_row(
                "Input folder",
                &self.input_dir,
                "current folder",
                running,
                Message::InputDirChanged,
                BrowseKind::InputFolder,
            ));
            let add_btn = button("Add files…")
                .padding([5, 12])
                .style(style::tonal)
                .on_press_maybe((!running).then_some(Message::Browse(BrowseKind::AddFiles)));
            inputs = inputs.push(
                row![
                    space().width(LABEL_WIDTH),
                    add_btn,
                    text("or drop files / a folder onto this window")
                        .size(12)
                        .color(muted),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
            );
        }

        let output_hint = if file_mode {
            "next to each source file"
        } else if self.png_only {
            "same as input (edit PNGs in place)"
        } else {
            "same as input (PNGs next to sources)"
        };
        inputs = inputs.push(path_row(
            "Output folder",
            &self.output_dir,
            output_hint,
            running,
            Message::OutputDirChanged,
            BrowseKind::OutputFolder,
        ));
        inputs = inputs.push(path_row(
            "Stamp font",
            &self.font_file,
            "bundled DejaVu Sans Condensed Bold",
            running,
            Message::FontFileChanged,
            BrowseKind::FontFile,
        ));

        let can_recursive = !running && !file_mode;
        let can_overwrite = !running;
        let can_png_only = !running && !file_mode;
        let can_resize4k = !running && !effective_png_only;
        let can_lookup = !running && (self.resize4k || effective_png_only);
        let can_ask = !running && self.lookup && (self.resize4k || effective_png_only);

        let options_row = row![
            checkbox(self.recursive)
                .label("Recurse into subfolders")
                .style(style::checkbox)
                .text_size(13)
                .on_toggle_maybe(can_recursive.then_some(Message::SetRecursive)),
            checkbox(self.overwrite)
                .label("Overwrite existing PNGs")
                .style(style::checkbox)
                .text_size(13)
                .on_toggle_maybe(can_overwrite.then_some(Message::SetOverwrite)),
            tip(
                checkbox(self.png_only)
                    .label("PNG only (no XISF/FITS conversion)")
                    .style(style::checkbox)
                    .text_size(13)
                    .on_toggle_maybe(can_png_only.then_some(Message::SetPngOnly)),
                "Take existing .png files and only resize/stamp them. \
                 Implies 4K resize. (With an explicit file list, each file \
                 is handled by its extension.)",
            ),
            checkbox(self.resize4k)
                .label("Resize to 3840×2160 and stamp object name")
                .style(style::checkbox)
                .text_size(13)
                .on_toggle_maybe(can_resize4k.then_some(Message::SetResize4k)),
            tip(
                checkbox(self.lookup)
                    .label("Stamp object name (SIMBAD lookup); unticked = file name")
                    .style(style::checkbox)
                    .text_size(13)
                    .on_toggle_maybe(can_lookup.then_some(Message::SetLookup)),
                "Ticked: identify the target from the header OBJECT keyword, the \
                 image coordinates and/or a catalogue id in the file name (M31, \
                 NGC_7000, Sh2-155…) and stamp its proper name, other catalogue \
                 ids, type and coordinates; falls back to the file name when \
                 nothing is found or offline.\n\
                 Unticked: stamp the plain file name (same as --filename in the CLI).",
            ),
            tip(
                checkbox(self.ask_names)
                    .label("Ask for a nickname when none is found")
                    .style(style::checkbox)
                    .text_size(13)
                    .on_toggle_maybe(can_ask.then_some(Message::SetAskNames)),
                "When an object has no common name or online lookup fails, \
                 ask for one (optional). Names you enter are saved to your names file.",
            ),
        ]
        .spacing(12)
        .wrap()
        .vertical_spacing(6);

        let mut integration_col = column![
            button(
                text(if self.integration_open {
                    "▾ Right-click / \"Open with\" integration"
                } else {
                    "▸ Right-click / \"Open with\" integration"
                })
                .size(13),
            )
            .padding([3, 8])
            .style(style::ghost)
            .on_press(Message::ToggleIntegration),
        ]
        .spacing(6);

        if self.integration_open {
            let mut details = column![text(shell::HINT).size(12).color(muted)].spacing(6);
            if shell::supported() {
                let (label, btn_style): (&str, fn(&Theme, button::Status) -> button::Style) =
                    if self.integration_installed {
                        (shell::UNINSTALL_LABEL, style::danger)
                    } else {
                        (shell::INSTALL_LABEL, style::tonal)
                    };
                let mut action_row = row![
                    button(label)
                        .padding([5, 12])
                        .style(btn_style)
                        .on_press(Message::RunShellAction),
                ]
                .spacing(10)
                .align_y(Alignment::Center);
                if let Some((ok, msg)) = &self.integration_msg {
                    let color = if *ok {
                        style::status_ok(&theme)
                    } else {
                        style::status_err(&theme)
                    };
                    action_row = action_row.push(text(msg.as_str()).size(12).color(color));
                }
                details = details.push(action_row);
            }
            integration_col = integration_col.push(
                container(details)
                    .padding(10)
                    .width(Length::Fill)
                    .style(style::inner_panel),
            );
        }

        let form_card = container(
            column![
                inputs,
                rule::horizontal(1),
                options_row,
                rule::horizontal(1),
                integration_col,
            ]
            .spacing(10),
        )
        .padding(12)
        .width(Length::Fill)
        .style(style::card);

        // ---- Run / Cancel + warnings ----------------------------------------
        let mut action_section = column![].spacing(6);
        if running {
            #[allow(clippy::cast_precision_loss)]
            let frac = if self.total > 0 {
                (self.done as f32 / self.total as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let spinner = SPINNER_FRAMES[self.spinner_tick % SPINNER_FRAMES.len()];
            action_section = action_section.push(
                row![
                    button("Cancel")
                        .padding([7, 16])
                        .style(style::danger)
                        .on_press(Message::Cancel),
                    text(spinner).size(16).color(theme.palette().primary),
                    progress_bar(0.0..=1.0, frac)
                        .length(Length::Fill)
                        .girth(12)
                        .style(style::progress),
                    text(format!("{} / {}", self.done, self.total))
                        .font(Font::MONOSPACE)
                        .size(13),
                ]
                .spacing(10)
                .align_y(Alignment::Center),
            );
        } else {
            let label = if file_mode {
                format!(
                    "Convert {} file{}",
                    self.files.len(),
                    if self.files.len() == 1 { "" } else { "s" }
                )
            } else if self.png_only {
                "Resize & stamp PNGs".to_string()
            } else {
                "Convert".to_string()
            };
            let mut status_row = row![
                button(text(label).size(14))
                    .padding([8, 20])
                    .style(style::primary)
                    .on_press(Message::Start),
            ]
            .spacing(12)
            .align_y(Alignment::Center);

            if let Some(run) = &self.summary {
                let s = &run.summary;
                let verb = if run.png_only {
                    "Processed"
                } else {
                    "Converted"
                };
                let summary_text = if s.total == 0 {
                    format!("No {} files found.", run.input_kind)
                } else {
                    format!(
                        "{verb}: {}   Skipped: {}   Failed: {}{}",
                        s.converted,
                        s.skipped,
                        s.failed,
                        if s.cancelled { "   (cancelled)" } else { "" }
                    )
                };
                let color = if s.failed > 0 {
                    style::status_err(&theme)
                } else {
                    theme.palette().text
                };
                status_row = status_row.push(text(summary_text).size(13).color(color));
            }
            if let Some(e) = &self.error {
                status_row =
                    status_row.push(text(e.as_str()).size(13).color(style::status_err(&theme)));
            }
            action_section = action_section.push(status_row);
        }

        if let Some(run) = &self.summary {
            for w in &run.summary.warnings {
                action_section = action_section.push(
                    text(format!("⚠ {w}"))
                        .size(12)
                        .color(style::status_warn(&theme)),
                );
            }
        }

        // ---- Log card -------------------------------------------------------
        let mut log_rows = column![].spacing(2);
        if self.log.is_empty() && !running {
            log_rows = log_rows.push(
                text("Conversion log will appear here.")
                    .size(12)
                    .color(muted),
            );
        } else {
            for p in &self.log {
                let (tag, tag_color) = match &p.status {
                    FileStatus::Ok => ("OK   ", style::status_ok(&theme)),
                    FileStatus::Skipped => ("SKIP ", muted),
                    FileStatus::Failed(_) => ("ERROR", style::status_err(&theme)),
                };
                let mut line = p.rel.display().to_string();
                if let FileStatus::Failed(e) = &p.status {
                    line.push_str(": ");
                    line.push_str(e);
                }
                let mut entry = row![
                    text(tag).font(Font::MONOSPACE).size(12).color(tag_color),
                    text(line).font(Font::MONOSPACE).size(12),
                ]
                .spacing(8)
                .align_y(Alignment::Center);
                if let Some(label) = &p.label {
                    entry = entry.push(
                        text(format!("→ {label}"))
                            .font(Font::MONOSPACE)
                            .size(12)
                            .color(style::status_label(&theme)),
                    );
                }
                log_rows = log_rows.push(entry);

                if let Some(note) = &p.note {
                    log_rows = log_rows.push(
                        row![
                            text("     ").font(Font::MONOSPACE).size(12),
                            text(format!("note: {note}"))
                                .font(Font::MONOSPACE)
                                .size(12)
                                .color(style::status_warn(&theme)),
                        ]
                        .spacing(8),
                    );
                }
            }
        }

        let log_card = container(
            scrollable(log_rows)
                .anchor_bottom()
                .width(Length::Fill)
                .height(Length::Fill),
        )
        .padding(10)
        .width(Length::Fill)
        .height(Length::Fill)
        .style(style::card);

        let page = container(
            column![header, form_card, action_section, log_card]
                .spacing(10)
                .width(Length::Fill)
                .height(Length::Fill),
        )
        .padding(12)
        .width(Length::Fill)
        .height(Length::Fill);

        // ---- Overlays (nickname modal & drag-and-drop) ----------------------
        if let Some(prompt) = &self.name_prompt {
            return stack![page, name_prompt_modal(prompt, &theme)].into();
        }
        if !running && self.drop_hover {
            let overlay = opaque(
                center(
                    container(text("Drop to add files (or a folder)").size(22))
                        .padding([20, 32])
                        .style(style::card),
                )
                .style(|_| container::background(Color::from_rgba(0.0, 0.0, 0.0, 0.48))),
            );
            return stack![page, overlay].into();
        }
        page.into()
    }
}

fn path_row<'a>(
    label: &'a str,
    value: &'a str,
    hint: &'a str,
    running: bool,
    on_change: fn(String) -> Message,
    browse_kind: BrowseKind,
) -> Element<'a, Message> {
    let input = text_input(hint, value)
        .padding([6, 10])
        .size(13)
        .style(style::input)
        .width(Length::Fill)
        .on_input_maybe((!running).then_some(on_change));
    let browse = button("Browse…")
        .padding([5, 12])
        .style(style::tonal)
        .on_press_maybe((!running).then_some(Message::Browse(browse_kind)));
    row![text(label).size(13).width(LABEL_WIDTH), input, browse]
        .spacing(8)
        .align_y(Alignment::Center)
        .into()
}

fn theme_picker<'a>(current: &ThemeChoice) -> Element<'a, Message> {
    let mut r = row![].spacing(6).align_y(Alignment::Center);
    for look in style::LOOKS {
        let choice = ThemeChoice::Custom(*look);
        let on = *current == choice;
        let hint = format!(
            "{} ({})",
            look.label,
            if look.dark { "dark" } else { "light" }
        );
        let swatch_btn = button(space().width(18).height(18))
            .padding(0)
            .style(style::swatch(*look, on))
            .on_press(Message::SetTheme(choice));
        r = r.push(tooltip(
            swatch_btn,
            container(text(hint).size(12))
                .padding([4, 8])
                .style(style::card),
            tooltip::Position::Bottom,
        ));
    }
    let dropdown = pick_list(
        style::all_themes(),
        Some(current.clone()),
        Message::SetTheme,
    )
    .width(168)
    .padding([5, 10])
    .text_size(12)
    .style(style::pick_list)
    .menu_style(style::menu);
    r.push(space().width(4)).push(dropdown).into()
}

fn tip<'a>(
    content: impl Into<Element<'a, Message>>,
    hint: impl iced::widget::text::IntoFragment<'a>,
) -> Element<'a, Message> {
    tooltip(
        content,
        container(text(hint).size(12))
            .padding([6, 8])
            .style(style::card),
        tooltip::Position::Bottom,
    )
    .into()
}

fn name_prompt_modal<'a>(prompt: &'a NamePrompt, theme: &Theme) -> Element<'a, Message> {
    let what = if prompt.kind.is_empty() {
        prompt.designation.clone()
    } else {
        format!("{} ({})", prompt.designation, prompt.kind)
    };
    let card = container(
        column![
            text("No nickname found").size(18),
            text(format!(
                "{what} has no nickname. Enter one to stamp it on the image and \
                 remember it, or skip."
            ))
            .size(13)
            .color(style::muted_text(theme)),
            text_input("optional", &prompt.text)
                .id(widget::Id::new(NAME_PROMPT_INPUT_ID))
                .padding([7, 10])
                .size(13)
                .style(style::input)
                .width(Length::Fill)
                .on_input(Message::NameInputChanged)
                .on_submit(Message::SubmitName),
            row![
                button("Use name")
                    .padding([6, 16])
                    .style(style::primary)
                    .on_press(Message::SubmitName),
                button("Skip")
                    .padding([6, 14])
                    .style(style::tonal)
                    .on_press(Message::SkipName),
            ]
            .spacing(8),
        ]
        .spacing(12),
    )
    .padding(18)
    .max_width(420)
    .style(style::card);

    opaque(center(card).style(|_| container::background(Color::from_rgba(0.0, 0.0, 0.0, 0.5))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_ignore_png_only_and_recursive_in_file_mode() {
        let app = App {
            png_only: true,
            recursive: true,
            resize4k: false,
            files: vec![PathBuf::from("a.xisf")],
            ..App::default()
        };
        let opts = app.options();
        assert!(!opts.png_only);
        assert!(!opts.recursive);
        assert_eq!(opts.files, vec![PathBuf::from("a.xisf")]);
    }

    #[test]
    fn dropping_folder_exits_file_mode_and_deduplicates_files() {
        let dir = std::env::temp_dir().join(format!("xisf2png-gui-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("sub.fits");
        std::fs::write(&file, b"").unwrap();

        let mut app = App::default();
        app.add_paths(vec![file.clone(), dir.join("./sub.fits")]);
        assert_eq!(app.files.len(), 1, "equivalent paths should deduplicate");

        app.add_paths(vec![dir.clone()]);
        assert!(
            app.files.is_empty(),
            "dropping a folder should exit file mode"
        );
        assert_eq!(app.input_dir, dir.display().to_string());

        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn new_sets_expected_defaults() {
        let (app, _) = App::new(vec![], false);
        assert!(app.resize4k);
        assert!(app.lookup);
        assert!(app.ask_names);
    }
}
