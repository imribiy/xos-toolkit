use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use xos_core::host::{Buttons, FileFilter, Host, Icon, Page};
use xos_core::ui::*;
use xos_core::{app_state, detect, log};
use xos_playbook::host::{
    self, AppliedState, ApplyKind, ApplyRequest, EventKind as RunEventKind, Preflight, ProgressEvent, RunHandle,
    RunResult,
};
use xos_playbook::{PayloadSource, PlaybookConf};

use crate::logic;

const TITLE: &str = "XOS Setup";
const PAGE_ID: &str = "Setup";
const SECURITY_URI: &str = "windowsdefender://threatsettings";
const POLL: Duration = Duration::from_millis(400);

#[derive(Clone, Default)]
struct RunView {
    fraction: f32,
    status: String,
    step: String,
    warnings: u32,
    errors: u32,
    cancelling: bool,
}

#[derive(Clone)]
struct State {
    source: PayloadSource,
    file_name: Option<String>,
    conf: Option<PlaybookConf>,
    load_error: Option<String>,
    selection: Vec<String>,
    preflight: Option<Preflight>,
    kind: ApplyKind,
    applied: Option<AppliedState>,
    installed: bool,
    restart: bool,
    running: bool,
    view: RunView,
    last_result: Option<RunResult>,
    last_run_newest: bool,
    log_path: Option<PathBuf>,
    busy: Option<String>,
    checking: bool,
}

pub struct SetupPage {
    state: Mutex<State>,
    run: Mutex<Option<RunHandle>>,
}

impl Default for SetupPage {
    fn default() -> Self {
        Self::new()
    }
}

fn unique_probe_dir() -> PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("XOS-Setup-Probe-{}-{}", std::process::id(), stamp))
}

fn read_conf(source: &PayloadSource) -> anyhow::Result<PlaybookConf> {
    match source {
        PayloadSource::Embedded => xos_playbook::embedded_conf(),
        other => {
            let dir = unique_probe_dir();
            let outcome = xos_playbook::extract_to(other, &dir).and_then(|_| xos_playbook::load(&dir));
            let _ = std::fs::remove_dir_all(&dir);
            outcome.map(|loaded| loaded.conf)
        }
    }
}

fn same_log(a: Option<&std::path::Path>, b: Option<&std::path::Path>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy()),
        _ => false,
    }
}

fn latest_output_log() -> Option<PathBuf> {
    let base = std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
        .join("AME")
        .join("Logs");
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in std::fs::read_dir(base).ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.ends_with(" XOS") {
            continue;
        }
        let file = entry.path().join("Output.txt");
        let Ok(meta) = std::fs::metadata(&file) else { continue };
        let modified = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
        if best.as_ref().is_none_or(|(t, _)| modified > *t) {
            best = Some((modified, file));
        }
    }
    best.map(|(_, p)| p)
}

fn result_tone(result: RunResult) -> Tone {
    match result {
        RunResult::Complete => Tone::Green,
        RunResult::CompletedWithErrors | RunResult::Cancelled => Tone::Orange,
        RunResult::Failed => Tone::Red,
    }
}

impl SetupPage {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State {
                source: PayloadSource::Embedded,
                file_name: None,
                conf: None,
                load_error: None,
                selection: Vec::new(),
                preflight: None,
                kind: ApplyKind::Install,
                applied: None,
                installed: false,
                restart: true,
                running: false,
                view: RunView::default(),
                last_result: None,
                last_run_newest: false,
                log_path: None,
                busy: None,
                checking: false,
            }),
            run: Mutex::new(None),
        }
    }

    fn snapshot(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    fn update(&self, f: impl FnOnce(&mut State)) {
        f(&mut self.state.lock().unwrap());
    }

    fn set_busy(&self, host: &dyn Host, text: Option<&str>) {
        self.update(|s| s.busy = text.map(|t| t.to_string()));
        host.publish(self.model());
    }

    fn ensure_conf(&self) {
        let needs = {
            let s = self.state.lock().unwrap();
            s.conf.is_none() && s.load_error.is_none()
        };
        if !needs {
            return;
        }
        let source = self.snapshot().source;
        self.apply_loaded(read_conf(&source));
    }

    fn apply_loaded(&self, loaded: anyhow::Result<PlaybookConf>) {
        self.update(|s| match loaded {
            Ok(conf) => {
                s.selection = logic::initial_selection(&conf);
                s.conf = Some(conf);
                s.load_error = None;
            }
            Err(e) => {
                s.conf = None;
                s.selection.clear();
                s.load_error = Some(format!("{e:#}"));
            }
        });
    }

    fn recheck(&self) {
        let conf = self.snapshot().conf;
        let installed = detect::refresh();
        let applied = host::applied_state();
        let (kind, preflight) = match &conf {
            Some(c) => (host::apply_kind(c), Some(host::preflight(c))),
            None => (ApplyKind::Install, None),
        };
        self.update(|s| {
            s.installed = installed;
            s.applied = applied;
            s.kind = kind;
            s.preflight = preflight;
            s.checking = false;
        });
    }

    fn reload(&self, host: &dyn Host) {
        self.update(|s| s.checking = true);
        host.publish(self.model());
        self.ensure_conf();
        self.recheck();
        let log_path = {
            let known = self.snapshot().log_path;
            known.or_else(latest_output_log)
        };
        self.update(|s| s.log_path = log_path);
    }

    fn model_status(&self, s: &State) -> Card {
        let running = s.running;
        let incomplete = logic::incomplete(s.installed, s.applied.is_some(), s.last_result, s.last_run_newest);
        let badge = if running {
            Badge::new("Running", Tone::Blue)
        } else if incomplete {
            Badge::new("Incomplete", Tone::Orange)
        } else if s.installed {
            Badge::new("Installed", Tone::Green)
        } else {
            Badge::new("Not installed", Tone::Neutral)
        };
        let mut card = Card::new(
            "status",
            "Status",
            "Whether XOS is applied on this PC and how the last XOS Setup run ended.",
        )
        .badge(badge)
        .not_searchable();
        let installed_line = if incomplete {
            "The last XOS Setup run did not finish, so XOS is only partly applied. Install again to finish it.".to_string()
        } else if s.installed {
            match &s.applied {
                Some(a) if !a.version.is_empty() => format!("XOS is installed, playbook version {}.", a.version),
                _ => "XOS is installed (the playbook version was not recorded).".to_string(),
            }
        } else {
            "XOS is not installed on this PC.".to_string()
        };
        card = card.controls(vec![Control::label(installed_line)]);
        let last = match (&s.last_result, &s.applied) {
            (Some(r), _) => Some(format!("Last result: {}", r.label())),
            (None, Some(a)) if !a.result.is_empty() => {
                let when = if a.applied_utc.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", a.applied_utc)
                };
                Some(format!("Last result: {}{}", a.result, when))
            }
            _ => None,
        };
        card = card.controls(vec![Control::muted(
            last.unwrap_or_else(|| "No XOS Setup run has been recorded.".to_string()),
        )]);
        card.actions(vec![
            Control::button("open_log", "Open Output.txt", BtnStyle::Action)
                .enabled(s.log_path.is_some())
                .tooltip("Opens the session log of the last run in Notepad."),
        ])
    }

    fn model_playbook(&self, s: &State) -> Card {
        let mut card = Card::new(
            "playbook",
            "Playbook",
            "XOS Setup applies the playbook built into the Toolkit, or another .apbx archive you load.",
        )
        .not_searchable();
        match (&s.conf, &s.load_error) {
            (Some(c), _) => {
                card = card.controls(vec![Control::label(logic::source_label(&c.version, s.file_name.as_deref()))]);
                if !c.description.is_empty() {
                    card = card.controls(vec![Control::muted(c.description.clone())]);
                }
            }
            (None, Some(e)) => {
                card = card.controls(vec![Control::label("The playbook could not be read.").tone(Tone::Red)]);
                card = card.controls(vec![Control::muted(e.clone())]);
            }
            (None, None) => {
                card = card.controls(vec![Control::muted("Reading the playbook...")]);
            }
        }
        card.actions(vec![
            Control::button("load", "Load .apbx...", BtnStyle::Action).enabled(!s.running),
            Control::button("builtin", "Use built-in", BtnStyle::Action)
                .enabled(!s.running && !matches!(s.source, PayloadSource::Embedded)),
        ])
    }

    fn model_requirements(&self, s: &State) -> Card {
        let badge = if s.checking {
            Badge::checking()
        } else {
            match &s.preflight {
                Some(p) if p.passed(false) => Badge::new("Met", Tone::Green),
                Some(_) => Badge::new("Not met", Tone::Red),
                None => Badge::new("Unknown", Tone::Neutral),
            }
        };
        let mut card = Card::new(
            "requirements",
            "Requirements",
            "Install stays disabled until every requirement is met. Windows Defender real-time protection and Tamper Protection must be off, and no other antivirus may be registered.",
        )
        .badge(badge)
        .not_searchable();
        if let Some(p) = &s.preflight {
            for check in &p.checks {
                let chip = if check.ok {
                    Control::chip("OK", Tone::Green)
                } else {
                    Control::chip("Blocked", Tone::Red)
                };
                card = card.controls(vec![chip, Control::label(check.label.clone())]);
                if !check.detail.is_empty() {
                    card = card.controls(vec![Control::muted(check.detail.clone())]);
                }
            }
        }
        card.actions(vec![
            Control::button("security", "Open Windows Security", BtnStyle::Action),
            Control::button("recheck", "Re-check", BtnStyle::Action).enabled(!s.running),
        ])
    }

    fn model_options(&self, s: &State) -> Vec<Card> {
        let Some(conf) = &s.conf else { return Vec::new() };
        let editable = !s.running;
        conf.pages
            .iter()
            .enumerate()
            .map(|(i, page)| {
                let mut card = Card::new(format!("opt{i}"), logic::group_title(i), page.description.clone()).not_searchable();
                match page.kind {
                    xos_playbook::PageKind::Checkbox => {
                        for (j, opt) in page.options.iter().enumerate() {
                            let mut check = Control::check(
                                format!("opt{i}.{j}"),
                                opt.text.clone(),
                                logic::is_selected(&s.selection, &opt.name),
                            )
                            .enabled(editable);
                            if !opt.description.is_empty() {
                                check = check.tooltip(opt.description.clone());
                            }
                            card = card.controls(vec![check]);
                            if !opt.description.is_empty() {
                                card = card.controls(vec![Control::muted(opt.description.clone())]);
                            }
                        }
                    }
                    _ => {
                        let selected = logic::radio_index(page, &s.selection);
                        let texts: Vec<String> = page.options.iter().map(|o| o.text.clone()).collect();
                        card = card.controls(vec![Control::combo(
                            format!("opt{i}"),
                            texts,
                            selected.map(|v| v as i32).unwrap_or(-1),
                        )
                        .width(360.0)
                        .enabled(editable)]);
                        if let Some(d) = selected
                            .and_then(|v| page.options.get(v))
                            .map(|o| o.description.clone())
                            .filter(|d| !d.is_empty())
                        {
                            card = card.controls(vec![Control::muted(d)]);
                        }
                    }
                }
                card
            })
            .collect()
    }

    fn model_install(&self, s: &State) -> Card {
        let reason = logic::block_reason(s.preflight.as_ref(), s.conf.is_some(), s.running);
        let label = logic::button_label(s.kind);
        let badge = s.last_result.map(|r| Badge::new(r.label(), result_tone(r)));
        let mut card = Card::new(
            "install",
            "Install",
            "Applies the playbook with the options above. The run continues if you close the Toolkit.",
        )
        .badge_opt(badge)
        .not_searchable()
        .full_width();
        card = card.controls(vec![Control::check(
            "restart",
            "Restart automatically when finished",
            s.restart,
        )
        .enabled(!s.running)]);
        if s.running || s.view.fraction > 0.0 || !s.view.status.is_empty() {
            let text = if s.view.cancelling {
                "Cancelling after the current step...".to_string()
            } else if s.view.status.is_empty() {
                "Starting...".to_string()
            } else {
                s.view.status.clone()
            };
            card = card.controls(vec![Control::progress("progress", s.view.fraction, text)]);
            if !s.view.step.is_empty() {
                card = card.controls(vec![Control::muted(s.view.step.clone())]);
            }
            card = card.controls(vec![
                Control::stat("Warnings", s.view.warnings.to_string()),
                Control::stat("Errors", s.view.errors.to_string()),
            ]);
        }
        if let Some(r) = &reason {
            if !s.running {
                card = card.controls(vec![Control::muted(r.clone())]);
            }
        }
        let mut install = Control::button("install", label, BtnStyle::Warning).enabled(reason.is_none());
        if let Some(r) = reason {
            install = install.tooltip(r);
        }
        let cancel = Control::button("cancel", "Cancel", BtnStyle::Action)
            .enabled(s.running && !s.view.cancelling)
            .always_enabled();
        card.actions(vec![install, cancel])
    }

    fn open_log(&self) {
        let path = self.snapshot().log_path.or_else(latest_output_log);
        if let Some(p) = path {
            if !xos_sys::shell_start("notepad.exe", &format!("\"{}\"", p.display())) {
                log::log(&format!("[WARN] Setup: could not open {}", p.display()));
            }
        }
    }

    fn load_archive(&self, host: &dyn Host) {
        let filters = [FileFilter::new("XOS playbook archive", &["apbx"])];
        let Some(path) = host.open_file("Load playbook archive", &filters, None) else {
            return;
        };
        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        log::op(&format!("Setup: reading playbook archive {name}"));
        self.set_busy(host, Some("Reading the playbook archive..."));
        let source = PayloadSource::Apbx(path);
        let loaded = read_conf(&source);
        self.set_busy(host, None);
        match loaded {
            Ok(conf) => {
                let version = conf.version.clone();
                self.update(|s| {
                    s.source = source;
                    s.file_name = Some(name.clone());
                    s.selection = logic::initial_selection(&conf);
                    s.conf = Some(conf);
                    s.load_error = None;
                });
                log::result(true, "Setup/Load playbook", &format!("{name} v{version}"));
                host.set_status(&format!("Playbook loaded: {name} (v{version})."));
                self.reload(host);
            }
            Err(e) => {
                log::result(false, "Setup/Load playbook", &format!("{name}: {e:#}"));
                host.set_status("The playbook archive could not be loaded.");
                host.error(&format!("The archive could not be loaded.\n\n{e:#}"), TITLE);
            }
        }
    }

    fn use_builtin(&self, host: &dyn Host) {
        self.update(|s| {
            s.source = PayloadSource::Embedded;
            s.file_name = None;
            s.conf = None;
            s.load_error = None;
        });
        self.ensure_conf();
        host.set_status("Using the built-in playbook.");
        self.reload(host);
    }

    fn handle_option(&self, event: &Event) {
        let Some((page, option)) = logic::parse_option_id(&event.control) else {
            return;
        };
        self.update(|s| {
            let Some(conf) = s.conf.clone() else { return };
            match (&event.kind, option) {
                (EventKind::Select(i), None) if *i >= 0 => {
                    logic::select_radio(&conf, &mut s.selection, page, *i as usize)
                }
                (EventKind::Check(on), Some(j)) => logic::set_checkbox(&conf, &mut s.selection, page, j, *on),
                _ => {}
            }
        });
    }

    fn apply_events(&self, host: &dyn Host, events: &[ProgressEvent]) -> Option<RunResult> {
        let mut finished = None;
        let mut last_status: Option<String> = None;
        self.update(|s| {
            for ev in events {
                s.view.fraction = logic::fraction(ev.done_weight, ev.total_weight).max(s.view.fraction);
                s.view.warnings = s.view.warnings.max(ev.warnings);
                s.view.errors = s.view.errors.max(ev.errors);
                match ev.kind {
                    RunEventKind::Started => {
                        s.view.status = if ev.text.is_empty() { "Started".to_string() } else { ev.text.clone() };
                    }
                    RunEventKind::Status => {
                        s.view.status = ev.text.clone();
                        last_status = Some(ev.text.clone());
                    }
                    RunEventKind::Step => {
                        s.view.step = format!("Step {} of {}: {}", ev.step, ev.steps, ev.text);
                    }
                    RunEventKind::Warning => log::log(&format!("[WARN] Setup: {}", ev.text)),
                    RunEventKind::Error => log::log(&format!("[ERROR] Setup: {}", ev.text)),
                    RunEventKind::Finished => {
                        finished = ev.result;
                        s.view.fraction = if ev.result == Some(RunResult::Complete) { 1.0 } else { s.view.fraction };
                    }
                }
            }
        });
        if let Some(text) = last_status.filter(|t| !t.is_empty()) {
            host.set_status(&text);
        }
        finished
    }

    fn monitor(&self, host: &dyn Host) -> (Option<RunResult>, Option<PathBuf>) {
        let mut finished: Option<RunResult> = None;
        let mut log_path: Option<PathBuf> = None;
        loop {
            let (running, events, result, out) = {
                let mut guard = self.run.lock().unwrap();
                let Some(handle) = guard.as_mut() else { break };
                let running = handle.is_running();
                let events = handle.poll();
                (running, events, handle.result(), handle.output_log())
            };
            if out.is_some() {
                log_path = out;
            }
            if !events.is_empty() {
                if let Some(r) = self.apply_events(host, &events) {
                    finished = Some(r);
                }
                host.publish(self.model());
            }
            if !running {
                if finished.is_none() {
                    finished = result;
                }
                break;
            }
            std::thread::sleep(POLL);
        }
        *self.run.lock().unwrap() = None;
        (finished, log_path)
    }

    fn run_and_finish(&self, host: &dyn Host, started: Instant) {
        let (result, out) = self.monitor(host);
        let snap = self.snapshot();
        let ended_without_result = result.is_none();
        let result = result.unwrap_or(RunResult::Failed);
        let restart = snap.restart;
        self.update(|s| {
            s.running = false;
            s.last_result = Some(result);
            s.last_run_newest = true;
            s.view.cancelling = false;
            if out.is_some() {
                s.log_path = out.clone();
            }
        });
        let log_path = out.or_else(latest_output_log);
        self.update(|s| s.log_path = log_path.clone());
        detect::refresh();
        self.recheck();
        let failed = result == RunResult::Failed;
        let partial = result == RunResult::CompletedWithErrors || snap.view.errors > 0;
        let detail = format!(
            "{} | {} warning(s), {} error(s)",
            result.label(),
            snap.view.warnings,
            snap.view.errors
        );
        log::result(!failed && !partial, "Setup/Playbook run", &detail);
        log::action_done(PAGE_ID, failed, partial, Some(&detail));
        log::perf("Setup/Playbook run", started.elapsed().as_millis());
        let line = logic::result_line(result);
        host.set_status(&line);
        host.publish(self.model());
        let reboot_pending = matches!(result, RunResult::Complete | RunResult::CompletedWithErrors);
        if reboot_pending && !restart {
            app_state::require_reboot();
        }
        let mut text = match result {
            RunResult::Complete => "XOS setup finished.".to_string(),
            RunResult::CompletedWithErrors => {
                "XOS setup finished with errors. Check the log for the failed steps.".to_string()
            }
            RunResult::Failed => {
                if ended_without_result {
                    "XOS setup stopped without reporting a result. Check the log.".to_string()
                } else {
                    "XOS setup failed. Check the log for the reason.".to_string()
                }
            }
            RunResult::Cancelled => "XOS setup was cancelled before it finished. Some steps may already be applied.".to_string(),
        };
        if reboot_pending {
            if restart {
                text.push_str("\n\nWindows is restarting to finish the changes.");
            } else {
                text.push_str("\n\nRestart Windows to finish applying everything.");
            }
        }
        if let Some(p) = &log_path {
            text.push_str(&format!("\n\nLog:\n{}", p.display()));
        }
        let icon = if result == RunResult::Complete { Icon::Information } else { Icon::Warning };
        host.dialog(&text, TITLE, Buttons::Ok, icon);
    }

    fn install(&self, host: &dyn Host) {
        let snap = self.snapshot();
        let Some(conf) = snap.conf.clone() else {
            host.error("No playbook is loaded.", TITLE);
            return;
        };
        let fresh = host::preflight(&conf);
        let reason = logic::block_reason(Some(&fresh), true, false);
        self.update(|s| s.preflight = Some(fresh));
        if let Some(r) = reason {
            host.publish(self.model());
            host.warn(&r, TITLE);
            return;
        }
        let kind = host::apply_kind(&conf);
        self.update(|s| s.kind = kind);
        let message = format!(
            "Alpha: the Toolkit's own installer is new. AME Wizard remains the supported way to install XOS.\n\nThis will {} on this PC with the options you chose. Save any work you have open and close all running applications. The run can take a long time and should not be interrupted.\n\n{}\n\nContinue?",
            logic::kind_verb(kind),
            if snap.restart {
                "Windows restarts automatically when the run finishes."
            } else {
                "Windows does not restart by itself; restart it when the run finishes."
            }
        );
        if !host.confirm(&message, TITLE, Icon::Warning) {
            return;
        }
        let _op = app_state::operation();
        let started = Instant::now();
        let request = ApplyRequest {
            source: snap.source.clone(),
            options: logic::ordered_options(&conf, &snap.selection),
            reboot: snap.restart,
            skip_security_gate: false,
        };
        log::op(&format!(
            "Setup: {} playbook v{} with {} option(s), restart={}",
            logic::button_label(kind),
            conf.version,
            request.options.len(),
            request.reboot
        ));
        self.update(|s| {
            s.running = true;
            s.last_result = None;
            s.view = RunView::default();
        });
        host.publish(self.model());
        match host::start(&request) {
            Ok(handle) => {
                *self.run.lock().unwrap() = Some(handle);
                host.set_status("XOS Setup: started.");
                self.run_and_finish(host, started);
            }
            Err(e) => {
                self.update(|s| s.running = false);
                log::result(false, "Setup/Playbook run", &format!("could not start: {e:#}"));
                log::action_done(PAGE_ID, true, false, Some("could not start"));
                host.set_status("XOS Setup could not start.");
                host.publish(self.model());
                host.error(&format!("XOS Setup could not start.\n\n{e:#}"), TITLE);
            }
        }
    }

    fn cancel(&self, host: &dyn Host) {
        if !host.confirm(
            "Stop the run? The step that is running now finishes first, and the steps already applied stay applied.",
            TITLE,
            Icon::Warning,
        ) {
            return;
        }
        let outcome = {
            let guard = self.run.lock().unwrap();
            guard.as_ref().map(|h| h.cancel())
        };
        match outcome {
            Some(Ok(())) => {
                self.update(|s| s.view.cancelling = true);
                log::op("Setup: cancel requested");
                host.set_status("XOS Setup: cancelling after the current step.");
                host.publish(self.model());
            }
            Some(Err(e)) => {
                log::result(false, "Setup/Cancel", &format!("{e:#}"));
                host.error(&format!("The run could not be cancelled.\n\n{e:#}"), TITLE);
            }
            None => {}
        }
    }

    fn reattach(&self, host: &dyn Host) -> bool {
        let Some(handle) = host::attach_latest() else {
            return false;
        };
        if !handle.is_running() {
            let result = handle.result();
            let out = handle.output_log();
            let newest = same_log(out.as_deref(), latest_output_log().as_deref());
            self.update(|s| {
                if s.last_result.is_none() {
                    s.last_result = result;
                }
                s.last_run_newest = newest;
                if out.is_some() {
                    s.log_path = out;
                }
            });
            return false;
        }
        let _op = app_state::operation();
        log::op("Setup: reattached to a running playbook run");
        *self.run.lock().unwrap() = Some(handle);
        self.update(|s| {
            s.running = true;
            s.last_result = None;
            s.view = RunView::default();
        });
        host.set_status("XOS Setup: a run is in progress.");
        host.publish(self.model());
        self.run_and_finish(host, Instant::now());
        true
    }
}

impl Page for SetupPage {
    fn id(&self) -> &'static str {
        PAGE_ID
    }

    fn label(&self) -> &'static str {
        TITLE
    }

    fn model(&self) -> PageModel {
        let s = self.snapshot();
        let mut model = PageModel::new(
            PAGE_ID,
            TITLE,
            "Install, upgrade or re-run the XOS playbook from the Toolkit. Alpha: AME Wizard remains the supported way to install XOS.",
        )
        .overlay(s.busy.clone());
        model = model.card(self.model_status(&s));
        model = model.card(self.model_playbook(&s));
        model = model.card(self.model_requirements(&s));
        for card in self.model_options(&s) {
            model = model.card(card);
        }
        model.card(self.model_install(&s))
    }

    fn refresh(&self, host: &dyn Host) {
        if self.snapshot().running {
            return;
        }
        if self.reattach(host) {
            return;
        }
        self.reload(host);
    }

    fn handle(&self, host: &dyn Host, event: &Event) {
        if event.control.starts_with("opt") {
            self.handle_option(event);
            return;
        }
        match (event.control.as_str(), &event.kind) {
            ("restart", EventKind::Check(on)) => {
                let on = *on;
                self.update(|s| s.restart = on);
            }
            ("install", EventKind::Click) => self.install(host),
            ("cancel", EventKind::Click) => self.cancel(host),
            ("load", EventKind::Click) => self.load_archive(host),
            ("builtin", EventKind::Click) => self.use_builtin(host),
            ("open_log", EventKind::Click) => self.open_log(),
            ("security", EventKind::Click) => {
                if !xos_sys::shell_start(SECURITY_URI, "") {
                    host.warn("Windows Security could not be opened. Open it from the Start menu.", TITLE);
                }
            }
            ("recheck", EventKind::Click) => {
                self.update(|s| s.checking = true);
                host.publish(self.model());
                self.recheck();
                host.set_status("Requirements checked.");
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_model_has_core_cards() {
        let page = SetupPage::new();
        let model = page.model();
        assert_eq!(model.id, "Setup");
        let ids: Vec<&str> = model.cards.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["status", "playbook", "requirements", "install"]);
        assert_eq!(page.label(), "XOS Setup");
    }

    #[test]
    fn options_cards_follow_conf() {
        let page = SetupPage::new();
        page.ensure_conf();
        let model = page.model();
        let opt_cards: Vec<&Card> = model.cards.iter().filter(|c| c.id.starts_with("opt")).collect();
        assert_eq!(opt_cards.len(), 7);
        let combos = opt_cards
            .iter()
            .filter(|c| c.rows.iter().any(|r| r.controls.iter().any(|x| x.kind == Kind::Combo)))
            .count();
        assert_eq!(combos, 5);
        let checks: usize = opt_cards
            .iter()
            .map(|c| c.rows.iter().flat_map(|r| r.controls.iter()).filter(|x| x.kind == Kind::Check).count())
            .sum();
        assert_eq!(checks, 7);
    }

    #[test]
    fn option_events_change_selection() {
        let page = SetupPage::new();
        page.ensure_conf();
        let host = xos_core::host::NullHost;
        page.handle(
            &host,
            &Event { card: "opt0".into(), control: "opt0".into(), kind: EventKind::Select(1) },
        );
        page.handle(
            &host,
            &Event { card: "opt6".into(), control: "opt6.1".into(), kind: EventKind::Check(true) },
        );
        page.handle(
            &host,
            &Event { card: "install".into(), control: "restart".into(), kind: EventKind::Check(false) },
        );
        let s = page.snapshot();
        assert!(logic::is_selected(&s.selection, "enable-defender"));
        assert!(logic::is_selected(&s.selection, "remove-xbox"));
        assert!(!s.restart);
    }

    #[test]
    fn install_button_disabled_without_preflight() {
        let page = SetupPage::new();
        page.ensure_conf();
        let model = page.model();
        let install = model.cards.iter().find(|c| c.id == "install").unwrap();
        let button = install
            .rows
            .iter()
            .flat_map(|r| r.controls.iter())
            .find(|c| c.id == "install")
            .unwrap();
        assert!(!button.enabled);
        assert_eq!(button.text, "Install");
    }
}
