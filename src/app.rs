//! The window: pick drives, scan, review the findings, remove what is ticked.

use crate::ai::{self, Opinion, Verdict};
use crate::analyze::{self, Candidate, Cat, Context, Settings};
use crate::model::{NO_PARENT, Store};
use crate::platform::{self, Drive};
use crate::scan::{self, Method, Progress, RootReport};
use crate::{delete, dupes, fmt};
use crossbeam_channel::{Receiver, Sender, unbounded};
use eframe::egui::{self, Color32, RichText};
use egui_extras::{Column, TableBuilder};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const DANGER: Color32 = Color32::from_rgb(200, 50, 50);

struct Data {
    store: Store,
    cx: Context,
    reports: Vec<RootReport>,
    errors: u64,
    cancelled: bool,
}

enum JobOut {
    Scanned(Box<Data>),
    Dupes(HashMap<u32, u32>),
    Deleted(Vec<(usize, Result<(), String>)>, bool),
    /// Opinions for some items, by path. More may follow.
    AiBatch(Vec<(String, Opinion)>),
    /// Review finished: how many items got an opinion, and the last error if any.
    AiDone(usize, Option<String>),
}

impl JobOut {
    fn is_final(&self) -> bool {
        !matches!(self, JobOut::AiBatch(_))
    }
}

enum AiState {
    Checking,
    Ready,
    Unavailable(String),
}

struct Job {
    progress: Arc<Progress>,
    cancel: Arc<AtomicBool>,
    rx: Receiver<JobOut>,
    started: Instant,
}

#[derive(Clone, Copy, PartialEq)]
enum SortCol {
    Name,
    Size,
    Modified,
    Why,
    Folder,
    Ai,
}

#[derive(Default)]
struct CatStat {
    count: usize,
    size: u64,
}

pub struct App {
    drives: Vec<(Drive, bool)>,
    folders: Vec<String>,
    admin: bool,
    settings: Settings,
    applied: Settings,
    settings_changed_at: Option<Instant>,
    data: Option<Arc<Data>>,
    dups: HashMap<u32, u32>,
    /// Settings the current duplicate results were computed with (min size, AppData).
    dups_key: Option<(u64, bool)>,
    removed: HashSet<u32>,
    cands: Vec<Candidate>,
    stats: HashMap<Option<Cat>, CatStat>,
    dup_copies: HashMap<u32, usize>,
    /// Per duplicate group: how many copies belong to an environment or app.
    dup_in_use: HashMap<u32, usize>,
    view: Vec<usize>,
    view_dirty: bool,
    filter: Option<Cat>,
    search: String,
    sort: (SortCol, bool),
    job: Option<Job>,
    permanent: bool,
    confirm: bool,
    status: String,
    failures: Vec<(String, String)>,
    show_failures: bool,
    now: i64,
    ai_url: String,
    ai_models: Vec<String>,
    ai_model: String,
    ai_state: AiState,
    ai_check: Option<Receiver<Result<Vec<String>, String>>>,
    /// Model opinions by path.
    opinions: HashMap<String, Opinion>,
    /// Path whose "Ask AI" window is open.
    explain: Option<String>,
    ai_error: Option<String>,
}

impl App {
    pub fn new() -> Self {
        let mut app = Self::build();
        app.check_ai();
        app
    }

    /// Looks for LM Studio in the background.
    fn check_ai(&mut self) {
        let (tx, rx) = unbounded();
        let url = self.ai_url.clone();
        std::thread::spawn(move || {
            let _ = tx.send(ai::Client::new(&url, Duration::from_secs(10)).models());
        });
        self.ai_check = Some(rx);
        self.ai_state = AiState::Checking;
    }

    fn poll_ai_check(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.ai_check else { return };
        match rx.try_recv() {
            Ok(Ok(models)) if !models.is_empty() => {
                if !models.contains(&self.ai_model) {
                    self.ai_model = models[0].clone();
                }
                self.ai_models = models;
                self.ai_state = AiState::Ready;
                self.ai_check = None;
            }
            Ok(Ok(_)) => {
                self.ai_state = AiState::Unavailable("LM Studio is running but no model is loaded".into());
                self.ai_check = None;
            }
            Ok(Err(e)) => {
                self.ai_state = AiState::Unavailable(e);
                self.ai_check = None;
            }
            Err(_) => ctx.request_repaint_after(Duration::from_millis(200)),
        }
    }

    fn ai_ready(&self) -> bool {
        matches!(self.ai_state, AiState::Ready)
    }

    /// Asks the model about the given candidates (by index), in batches.
    fn start_ai(&mut self, ctx: &egui::Context, idxs: Vec<usize>, detailed: bool) {
        let items: Vec<(String, ai::Item)> = idxs
            .iter()
            .enumerate()
            .map(|(k, &i)| {
                let c = &self.cands[i];
                let mut because = self.why(c);
                if c.locked {
                    because.push_str(" (locked: an environment or app needs it)");
                }
                let item = ai::Item {
                    id: k,
                    path: c.path.clone(),
                    kind: if c.is_dir { "folder" } else { "file" },
                    size: fmt::size(c.size),
                    modified: fmt::date(c.mtime),
                    flagged_because: because,
                };
                (c.path.clone(), item)
            })
            .collect();
        let (url, model) = (self.ai_url.clone(), self.ai_model.clone());
        self.ai_error = None;
        self.spawn_job(ctx, move |p, c, tx| {
            p.set_phase(format!("Asking {model}"));
            p.total.store(items.len() as u64, Ordering::Relaxed);
            let client = ai::Client::new(&url, Duration::from_secs(300));
            let (mut answered, mut failures, mut last_err) = (0usize, 0usize, None);
            let size = if detailed { 1 } else { ai::BATCH };
            for chunk in items.chunks(size) {
                if c.load(Ordering::Relaxed) {
                    break;
                }
                let batch: Vec<ai::Item> = chunk.iter().map(|(_, it)| it.clone()).collect();
                match client.review(&model, &batch, detailed) {
                    Ok(ops) => {
                        failures = 0;
                        answered += ops.len();
                        let by_path = ops.into_iter().map(|(id, o)| (items[id].0.clone(), o)).collect();
                        let _ = tx.send(JobOut::AiBatch(by_path));
                    }
                    Err(e) => {
                        failures += 1;
                        last_err = Some(e);
                        if failures >= 2 {
                            break; // the server is gone or the model keeps failing
                        }
                    }
                }
                p.done.fetch_add(chunk.len() as u64, Ordering::Relaxed);
            }
            JobOut::AiDone(answered, last_err)
        });
    }

    fn build() -> Self {
        let drives: Vec<(Drive, bool)> = platform::drives()
            .into_iter()
            .map(|d| {
                let on = if cfg!(windows) {
                    d.root.eq_ignore_ascii_case("C:\\")
                } else {
                    d.root != "/"
                };
                (d, on)
            })
            .collect();
        App {
            drives,
            folders: Vec::new(),
            admin: platform::is_admin(),
            settings: Settings::default(),
            applied: Settings::default(),
            settings_changed_at: None,
            data: None,
            dups: HashMap::new(),
            dups_key: None,
            removed: HashSet::new(),
            cands: Vec::new(),
            stats: HashMap::new(),
            dup_copies: HashMap::new(),
            dup_in_use: HashMap::new(),
            view: Vec::new(),
            view_dirty: true,
            filter: None,
            search: String::new(),
            sort: (SortCol::Size, true),
            job: None,
            permanent: false,
            confirm: false,
            status: String::new(),
            failures: Vec::new(),
            show_failures: false,
            now: fmt::now(),
            ai_url: ai::DEFAULT_URL.to_string(),
            ai_models: Vec::new(),
            ai_model: String::new(),
            ai_state: AiState::Checking,
            ai_check: None,
            opinions: HashMap::new(),
            explain: None,
            ai_error: None,
        }
    }

    fn busy(&self) -> bool {
        self.job.is_some()
    }

    fn spawn_job(
        &mut self,
        ctx: &egui::Context,
        work: impl FnOnce(&Progress, &AtomicBool, &Sender<JobOut>) -> JobOut + Send + 'static,
    ) {
        let progress = Arc::new(Progress::default());
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = unbounded();
        let (p, c, ctx2) = (progress.clone(), cancel.clone(), ctx.clone());
        std::thread::spawn(move || {
            let out = work(&p, &c, &tx);
            let _ = tx.send(out);
            ctx2.request_repaint();
        });
        self.job = Some(Job {
            progress,
            cancel,
            rx,
            started: Instant::now(),
        });
    }

    fn start_scan(&mut self, ctx: &egui::Context) {
        let mut roots: Vec<String> = self.drives.iter().filter(|d| d.1).map(|d| d.0.root.clone()).collect();
        roots.extend(self.folders.iter().cloned());
        // A folder inside a ticked drive would otherwise be indexed twice and look like duplicates of itself.
        let roots = scan::prune_nested_roots(roots);
        if roots.is_empty() {
            self.status = "Tick at least one drive or add a folder to scan.".into();
            return;
        }
        self.data = None;
        self.cands.clear();
        self.view.clear();
        self.dups.clear();
        self.dups_key = None;
        self.removed.clear();
        self.failures.clear();
        self.status.clear();
        self.spawn_job(ctx, move |p, c, _| {
            let r = scan::scan(&roots, p, c);
            p.set_phase("Analyzing");
            let cx = Context::compute(&r.store);
            JobOut::Scanned(Box::new(Data {
                store: r.store,
                cx,
                reports: r.reports,
                errors: r.errors,
                cancelled: r.cancelled,
            }))
        });
    }

    fn start_dupes(&mut self, ctx: &egui::Context) {
        let Some(data) = self.data.clone() else { return };
        let s = self.settings.clone();
        self.dups_key = Some((s.dup_min_mb, s.include_app_data));
        self.spawn_job(ctx, move |p, c, _| {
            let eligible = analyze::dup_eligible(&data.store, &data.cx, &s);
            JobOut::Dupes(dupes::find(&data.store, &eligible, p, c))
        });
    }

    fn start_delete(&mut self, ctx: &egui::Context) {
        let items: Vec<delete::Item> = self
            .cands
            .iter()
            .enumerate()
            .filter(|(_, c)| c.checked && !c.locked)
            .map(|(i, c)| delete::Item {
                cand: i,
                path: c.path.clone(),
                is_dir: c.is_dir,
            })
            .collect();
        let permanent = self.permanent;
        self.spawn_job(ctx, move |p, c, _| {
            JobOut::Deleted(delete::run(&items, permanent, p, c), permanent)
        });
    }

    fn poll_job(&mut self, ctx: &egui::Context) {
        loop {
            let Some(job) = &self.job else { return };
            let Ok(out) = job.rx.try_recv() else {
                ctx.request_repaint_after(Duration::from_millis(100));
                return;
            };
            let elapsed = job.started.elapsed();
            if out.is_final() {
                self.job = None;
            }
            self.handle_job_out(ctx, out, elapsed);
        }
    }

    fn handle_job_out(&mut self, ctx: &egui::Context, out: JobOut, elapsed: Duration) {
        match out {
            JobOut::AiBatch(ops) => {
                self.opinions.extend(ops);
                if self.sort.0 == SortCol::Ai {
                    self.view_dirty = true;
                }
            }
            JobOut::AiDone(n, err) => {
                self.status = match (n, &err) {
                    (0, Some(e)) => format!("Could not get an answer from the model: {e}"),
                    (_, Some(e)) => format!(
                        "Got AI opinions for {} items. Some requests failed: {e}",
                        fmt::count(n as u64)
                    ),
                    _ => format!("Got AI opinions for {} items.", fmt::count(n as u64)),
                };
                if let Some(e) = err {
                    if n == 0 {
                        // Most likely LM Studio was closed: show it as disconnected so the user can reconnect.
                        self.ai_state = AiState::Unavailable(e.clone());
                    }
                    self.ai_error = Some(e);
                }
                self.view_dirty = true;
            }
            JobOut::Scanned(data) => {
                let items: usize = data.reports.iter().map(|r| r.items).sum();
                self.status = format!(
                    "{}Indexed {} items in {:.1} s.",
                    if data.cancelled { "Scan cancelled. " } else { "" },
                    fmt::count(items as u64),
                    elapsed.as_secs_f32()
                );
                let cancelled = data.cancelled;
                self.data = Some(Arc::from(data));
                self.now = fmt::now();
                self.reclassify();
                if self.settings.find_dupes && !cancelled {
                    self.start_dupes(ctx);
                }
            }
            JobOut::Dupes(d) => {
                let groups: HashSet<u32> = d.values().copied().collect();
                self.status = format!(
                    "{} Found {} duplicate groups.",
                    self.status,
                    fmt::count(groups.len() as u64)
                );
                self.dups = d;
                self.reclassify();
            }
            JobOut::Deleted(results, permanent) => {
                let (mut ok, mut bytes) = (0usize, 0u64);
                self.failures.clear();
                for (i, r) in results {
                    let c = &self.cands[i];
                    match r {
                        Ok(()) => {
                            ok += 1;
                            bytes += c.size;
                            self.removed.insert(c.node);
                        }
                        Err(e) => self.failures.push((c.path.clone(), e)),
                    }
                }
                self.status = format!(
                    "{} {} items ({}).{}",
                    if permanent { "Deleted" } else { "Moved to Recycle Bin:" },
                    fmt::count(ok as u64),
                    fmt::size(bytes),
                    if self.failures.is_empty() {
                        String::new()
                    } else {
                        format!(" {} failed.", self.failures.len())
                    }
                );
                if !permanent && ok > 0 {
                    self.status.push_str(" Empty the Recycle Bin to free the space.");
                }
                self.show_failures = !self.failures.is_empty();
                // Permanent deletion is opt-in for each removal.
                self.permanent = false;
                for d in &mut self.drives {
                    d.0.free = platform::free_space(&d.0.root);
                }
                self.reclassify();
            }
        }
    }

    /// Rebuilds the candidate list from the scan data and current settings, keeping ticks.
    fn reclassify(&mut self) {
        let Some(data) = self.data.clone() else { return };
        self.applied = self.settings.clone();
        let checked: HashSet<u32> = self.cands.iter().filter(|c| c.checked).map(|c| c.node).collect();

        // Duplicate groups with fewer than two remaining copies are no longer duplicates.
        let use_dups = self.settings.find_dupes;
        let mut copies: HashMap<u32, usize> = HashMap::new();
        if use_dups {
            for (n, g) in &self.dups {
                if !self.is_removed(&data.store, *n) {
                    *copies.entry(*g).or_default() += 1;
                }
            }
        }
        let dups: HashMap<u32, u32> = if use_dups {
            self.dups
                .iter()
                .filter(|(_, g)| copies.get(g).copied().unwrap_or(0) > 1)
                .map(|(n, g)| (*n, *g))
                .collect()
        } else {
            HashMap::new()
        };

        let mut cands = analyze::classify(&data.store, &data.cx, &self.settings, &dups, self.now);
        if !self.removed.is_empty() {
            cands.retain(|c| !self.is_removed(&data.store, c.node));
        }
        for c in &mut cands {
            c.checked = checked.contains(&c.node) && !c.locked;
        }
        let mut stats: HashMap<Option<Cat>, CatStat> = HashMap::new();
        let mut in_use: HashMap<u32, usize> = HashMap::new();
        for c in &cands {
            if c.has(Cat::InUseDuplicate) {
                *in_use.entry(c.dup_group).or_default() += 1;
            }
            if c.bulk {
                let all = stats.entry(None).or_default();
                all.count += 1;
                all.size += c.size;
            }
            for cat in Cat::ALL {
                if c.has(cat) {
                    let s = stats.entry(Some(cat)).or_default();
                    s.count += 1;
                    s.size += c.size;
                }
            }
        }
        self.cands = cands;
        self.stats = stats;
        self.dup_copies = copies;
        self.dup_in_use = in_use;
        self.view_dirty = true;
    }

    fn is_removed(&self, store: &Store, mut n: u32) -> bool {
        if self.removed.is_empty() {
            return false;
        }
        while n != NO_PARENT {
            if self.removed.contains(&n) {
                return true;
            }
            n = store.nodes[n as usize].parent;
        }
        false
    }

    fn rebuild_view(&mut self) {
        let needle = self.search.to_lowercase();
        let filter = self.filter;
        let mut view: Vec<usize> = (0..self.cands.len())
            .filter(|&i| {
                let c = &self.cands[i];
                filter.map_or(c.bulk, |f| c.has(f)) && (needle.is_empty() || c.path.to_lowercase().contains(&needle))
            })
            .collect();
        let (col, desc) = self.sort;
        let cands = &self.cands;
        view.sort_by(|&a, &b| {
            let (x, y) = (&cands[a], &cands[b]);
            let o = match col {
                SortCol::Name => x.name().to_lowercase().cmp(&y.name().to_lowercase()),
                SortCol::Size => x.size.cmp(&y.size),
                SortCol::Modified => x.mtime.cmp(&y.mtime),
                SortCol::Why => x.cats.cmp(&y.cats).then(x.dup_group.cmp(&y.dup_group)),
                SortCol::Folder => x.path.to_lowercase().cmp(&y.path.to_lowercase()),
                SortCol::Ai => {
                    let r = |c: &Candidate| self.opinions.get(&c.path).map_or(3, |o| o.verdict.rank());
                    r(x).cmp(&r(y))
                }
            };
            if desc { o.reverse() } else { o }
        });
        // In the duplicates view, keep each group's copies together.
        if filter == Some(Cat::Duplicate) && col == SortCol::Size {
            view.sort_by(|&a, &b| {
                let (x, y) = (&cands[a], &cands[b]);
                let o = x.size.cmp(&y.size);
                let o = if desc { o.reverse() } else { o };
                o.then(x.dup_group.cmp(&y.dup_group)).then(x.mtime.cmp(&y.mtime))
            });
        }
        self.view = view;
        self.view_dirty = false;
    }

    fn why(&self, c: &Candidate) -> String {
        let mut parts = Vec::new();
        for cat in Cat::ALL {
            if !c.has(cat) {
                continue;
            }
            parts.push(match cat {
                Cat::Large => "Large".to_string(),
                Cat::Old => format!("Old ({})", fmt::age(c.mtime, self.now)),
                Cat::Duplicate => {
                    let copies = self.dup_copies.get(&c.dup_group).copied().unwrap_or(0);
                    match self.dup_in_use.get(&c.dup_group).copied().unwrap_or(0) {
                        0 => format!("Duplicate #{} ({copies} copies)", c.dup_group),
                        n => format!("Duplicate #{} ({copies} copies, {n} in use elsewhere)", c.dup_group),
                    }
                }
                Cat::InUseDuplicate => format!(
                    "Needed by {} (duplicate #{}, {} copies)",
                    c.note.as_deref().unwrap_or("an app"),
                    c.dup_group,
                    self.dup_copies.get(&c.dup_group).copied().unwrap_or(0)
                ),
                Cat::Redownload => format!("Re-downloadable cache (last changed {})", fmt::age(c.mtime, self.now)),
                Cat::BigFolder => match (&c.note, c.locked) {
                    (Some(owner), true) => format!("Big folder, part of {owner}"),
                    _ => "Big folder, not explained by other rules".to_string(),
                },
                Cat::Environment => format!(
                    "{} (last changed {})",
                    c.note.as_deref().unwrap_or("Environment"),
                    fmt::age(c.mtime, self.now)
                ),
                Cat::TempCache => "Temp/cache".into(),
                Cat::OldDownload => "Old download".into(),
                Cat::DevArtifact => "Dev build folder".into(),
                Cat::LogDump => "Log/dump".into(),
            });
        }
        parts.join(", ")
    }

    /// Ticks every copy but one in each duplicate group (keeps the oldest).
    fn tick_extra_copies(&mut self) {
        let mut groups: HashMap<u32, Vec<usize>> = HashMap::new();
        for (i, c) in self.cands.iter().enumerate() {
            if c.has(Cat::Duplicate) && c.dup_group != 0 {
                groups.entry(c.dup_group).or_default().push(i);
            }
        }
        for (_, mut g) in groups {
            g.sort_by(|&a, &b| {
                let (x, y) = (&self.cands[a], &self.cands[b]);
                x.mtime.cmp(&y.mtime).then(x.path.len().cmp(&y.path.len()))
            });
            for (k, &i) in g.iter().enumerate() {
                self.cands[i].checked = k > 0;
            }
        }
    }

    fn ticked(&self) -> (usize, u64) {
        self.cands
            .iter()
            .filter(|c| c.checked)
            .fold((0, 0), |(n, s), c| (n + 1, s + c.size))
    }

    /// Duplicate groups where every remaining copy is ticked.
    fn fully_ticked_groups(&self) -> usize {
        let mut per: HashMap<u32, (usize, usize)> = HashMap::new();
        for c in &self.cands {
            if c.dup_group != 0 && (c.has(Cat::Duplicate) || c.has(Cat::InUseDuplicate)) {
                let e = per.entry(c.dup_group).or_default();
                e.0 += 1;
                if c.checked {
                    e.1 += 1;
                }
            }
        }
        per.values().filter(|(n, t)| *n > 1 && n == t).count()
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_job(&ctx);
        self.poll_ai_check(&ctx);

        // Re-apply settings shortly after the user stops changing them.
        if self.settings != self.applied && !self.busy() {
            let t = *self.settings_changed_at.get_or_insert_with(Instant::now);
            if t.elapsed() > Duration::from_millis(300) {
                self.settings_changed_at = None;
                self.reclassify();
            } else {
                ctx.request_repaint_after(Duration::from_millis(100));
            }
        }
        if self.view_dirty {
            self.rebuild_view();
        }

        self.top_panel(ui, &ctx);
        self.bottom_panel(ui, &ctx);
        self.side_panel(ui, &ctx);
        egui::CentralPanel::default().show(ui, |ui| self.central(ui));
        self.confirm_dialog(&ctx);
        self.failures_window(&ctx);
        self.explain_window(&ctx);
    }
}

impl App {
    fn top_panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        egui::Panel::top("top").show(ui, |ui| {
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.heading("DiskTidy");
                ui.separator();
                ui.label("Scan:");
                let busy = self.busy();
                for (d, on) in &mut self.drives {
                    let mut text = d.root.clone();
                    if let Some((free, total)) = d.free {
                        text = format!("{text}  ({} free of {})", fmt::size(free), fmt::size(total));
                    }
                    if d.removable {
                        text.push_str("  removable");
                    }
                    ui.add_enabled(!busy, egui::Checkbox::new(on, text));
                }
                let mut remove = None;
                for (i, f) in self.folders.iter().enumerate() {
                    ui.label(RichText::new(f).monospace());
                    if ui.add_enabled(!busy, egui::Button::new("x").small()).on_hover_text("Remove folder").clicked() {
                        remove = Some(i);
                    }
                }
                if let Some(i) = remove {
                    self.folders.remove(i);
                }
                if ui.add_enabled(!busy, egui::Button::new("Add folder...")).clicked()
                    && let Some(p) = rfd::FileDialog::new().pick_folder()
                {
                    self.folders.push(p.to_string_lossy().into_owned());
                }
                ui.separator();
                if let Some(job) = &self.job {
                    if ui.button("Cancel").clicked() {
                        job.cancel.store(true, Ordering::Relaxed);
                    }
                } else if ui.add(egui::Button::new(RichText::new("Scan").strong()).min_size(egui::vec2(80.0, 0.0))).clicked() {
                    self.start_scan(ctx);
                }
            });
            if cfg!(windows) && !self.admin {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Fast NTFS scanning needs administrator rights. Without them, scanning walks every folder (slower).")
                            .color(ui.visuals().warn_fg_color),
                    );
                    if ui.add_enabled(!self.busy(), egui::Button::new("Restart as administrator")).clicked()
                        && platform::restart_as_admin()
                    {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                });
            }
            if let Some(job) = &self.job {
                let p = &job.progress;
                ui.horizontal(|ui| {
                    ui.spinner();
                    let items = p.items.load(Ordering::Relaxed);
                    let mut text = format!("{}  ({:.0} s", p.phase(), job.started.elapsed().as_secs_f32());
                    if items > 0 {
                        text.push_str(&format!(", {} items", fmt::count(items)));
                    }
                    text.push(')');
                    ui.label(text);
                    if let Some(f) = p.fraction() {
                        ui.add(egui::ProgressBar::new(f).show_percentage().desired_width(240.0));
                    }
                });
            }
            ui.add_space(4.0);
        });
    }

    fn side_panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        egui::Panel::left("side").resizable(true).default_size(270.0).show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.add_space(6.0);
                ui.strong("Findings");
                ui.add_space(2.0);
                let mut entries: Vec<(Option<Cat>, &str, &str)> = vec![(None, "Everything", "All findings.")];
                entries.extend(Cat::ALL.iter().map(|c| (Some(*c), c.label(), c.help())));
                for (cat, label, help) in entries {
                    let st = self.stats.get(&cat);
                    let (n, s) = st.map(|s| (s.count, s.size)).unwrap_or((0, 0));
                    let right = RichText::new(format!("{}  {}", fmt::count(n as u64), fmt::size(s))).weak();
                    let btn = egui::Button::selectable(self.filter == cat, label)
                        .right_text(right)
                        .min_size(egui::vec2(ui.available_width(), 26.0));
                    let r = ui.add(btn);
                    if r.on_hover_text(help).clicked() {
                        self.filter = cat;
                        self.view_dirty = true;
                    }
                }

                ui.add_space(10.0);
                ui.separator();
                ui.strong("Criteria");
                let s = &mut self.settings;
                egui::Grid::new("criteria").num_columns(2).spacing([8.0, 6.0]).show(ui, |ui| {
                    ui.label("Large file").on_hover_text(Cat::Large.help());
                    ui.add(egui::DragValue::new(&mut s.large_mb).range(1..=1_000_000).prefix(">= ").suffix(" MB"));
                    ui.end_row();
                    ui.label("Old: untouched for").on_hover_text(Cat::Old.help());
                    ui.add(egui::DragValue::new(&mut s.old_days).range(1..=36500).suffix(" days"));
                    ui.end_row();
                    ui.label("Old: at least");
                    ui.add(egui::DragValue::new(&mut s.old_min_mb).range(0..=1_000_000).suffix(" MB"));
                    ui.end_row();
                    ui.label("Duplicates: at least");
                    ui.add(egui::DragValue::new(&mut s.dup_min_mb).range(1..=1_000_000).suffix(" MB"));
                    ui.end_row();
                    ui.label("Downloads older than");
                    ui.add(egui::DragValue::new(&mut s.download_days).range(0..=36500).suffix(" days"));
                    ui.end_row();
                    ui.label("Dev folders unused for");
                    ui.add(egui::DragValue::new(&mut s.dev_days).range(0..=36500).suffix(" days"));
                    ui.end_row();
                    ui.label("Temp items older than");
                    ui.add(egui::DragValue::new(&mut s.temp_days).range(0..=3650).suffix(" days"));
                    ui.end_row();
                    ui.label("Big folders: at least").on_hover_text(Cat::BigFolder.help());
                    ui.add(egui::DragValue::new(&mut s.big_folder_gb).range(1..=100_000).suffix(" GB"));
                    ui.end_row();
                    ui.label("Logs older than");
                    ui.add(egui::DragValue::new(&mut s.log_days).range(0..=36500).suffix(" days"));
                    ui.end_row();
                });
                ui.checkbox(&mut s.find_dupes, "Find duplicates (reads file contents)");
                ui.checkbox(&mut s.include_app_data, "Include app data (AppData) in large, old and duplicates")
                    .on_hover_text("AppData holds program settings and data. Off by default because removing files there can break apps.");

                let key = (self.settings.dup_min_mb, self.settings.include_app_data);
                if self.settings.find_dupes
                    && self.data.is_some()
                    && self.dups_key != Some(key)
                    && ui.add_enabled(!self.busy(), egui::Button::new("Find duplicates with these settings")).clicked()
                {
                    self.start_dupes(ctx);
                }
                if ui.small_button("Reset to defaults").clicked() {
                    self.settings = Settings::default();
                }

                ui.add_space(10.0);
                ui.separator();
                self.ai_section(ui);

                if let Some(data) = &self.data {
                    ui.add_space(10.0);
                    ui.separator();
                    ui.strong("Last scan");
                    for r in &data.reports {
                        let how = match r.method {
                            Method::Mft => "fast NTFS read".to_string(),
                            Method::Walk => "folder walk".to_string(),
                        };
                        ui.label(format!(
                            "{}: {} items in {:.1} s ({how})",
                            r.root,
                            fmt::count(r.items as u64),
                            r.elapsed.as_secs_f32()
                        ));
                        if let Some(n) = &r.note
                            && cfg!(windows)
                        {
                            ui.label(RichText::new(format!("Fast scan not used: {n}")).small().weak());
                        }
                    }
                    if data.errors > 0 {
                        ui.label(
                            RichText::new(format!("{} folders could not be read (access denied).", fmt::count(data.errors)))
                                .small()
                                .weak(),
                        );
                    }
                }
                ui.add_space(10.0);
                ui.label(
                    RichText::new(
                        "Never offered: Windows, Program Files, ProgramData, system and hidden system files, \
                         cloud-only (OneDrive) files, links and junctions.",
                    )
                    .small()
                    .weak(),
                );
            });
        });
    }

    fn bottom_panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        egui::Panel::bottom("bottom").show(ui, |ui| {
            ui.add_space(6.0);
            let (n, size) = self.ticked();
            ui.horizontal(|ui| {
                ui.strong(format!("Ticked: {} items, {}", fmt::count(n as u64), fmt::size(size)));
                ui.separator();
                let busy = self.busy();
                if ui.add_enabled(!busy, egui::Button::new("Tick all shown")).clicked() {
                    for &i in &self.view {
                        let c = &mut self.cands[i];
                        c.checked = c.bulk;
                    }
                }
                if ui.add_enabled(!busy, egui::Button::new("Untick all shown")).clicked() {
                    for &i in &self.view {
                        self.cands[i].checked = false;
                    }
                }
                if ui
                    .add_enabled(!busy && self.stats.contains_key(&Some(Cat::Duplicate)), egui::Button::new("Tick extra duplicate copies"))
                    .on_hover_text("In every duplicate group, ticks all copies except the oldest one.")
                    .clicked()
                {
                    self.tick_extra_copies();
                }
                if self.ai_ready() {
                    ui.separator();
                    let pending: Vec<usize> =
                        self.view.iter().copied().filter(|&i| !self.opinions.contains_key(&self.cands[i].path)).take(200).collect();
                    ui.label("Ask AI about:");
                    let label = format!("{} shown", pending.len());
                    if ui
                        .add_enabled(!busy && !pending.is_empty(), egui::Button::new(label))
                        .on_hover_text(
                            "Sends the shown items without an opinion yet (up to 200, from the top of the list) to the \
                             local model. It only gives opinions: nothing is ticked or removed.",
                        )
                        .clicked()
                    {
                        self.start_ai(ctx, pending, false);
                    }
                    let ticked: Vec<usize> = (0..self.cands.len())
                        .filter(|&i| self.cands[i].checked && !self.opinions.contains_key(&self.cands[i].path))
                        .collect();
                    if ui
                        .add_enabled(
                            !busy && !ticked.is_empty(),
                            egui::Button::new(format!("{} ticked", ticked.len())),
                        )
                        .on_hover_text(
                            "Sends every ticked item without an opinion yet, in all categories, to the local model. \
                             Use Cancel at the top to stop early.",
                        )
                        .clicked()
                    {
                        self.start_ai(ctx, ticked, false);
                    }
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let mut btn = egui::Button::new(RichText::new(if self.permanent { "Delete permanently" } else { "Remove" }).strong())
                        .min_size(egui::vec2(140.0, 28.0));
                    if self.permanent {
                        btn = btn.fill(DANGER);
                    }
                    if ui.add_enabled(n > 0 && !busy, btn).clicked() {
                        self.confirm = true;
                    }
                    ui.checkbox(&mut self.permanent, "Delete permanently (skip Recycle Bin)")
                        .on_hover_text("Ticked: files are erased right away and cannot be restored. Unticked: they go to the Recycle Bin.");
                });
            });
            ui.horizontal(|ui| {
                ui.label(&self.status);
                if !self.failures.is_empty() && ui.small_button(format!("Show {} failures", self.failures.len())).clicked() {
                    self.show_failures = true;
                }
            });
            let _ = ctx;
            ui.add_space(4.0);
        });
    }

    fn central(&mut self, ui: &mut egui::Ui) {
        if self.data.is_none() {
            ui.centered_and_justified(|ui| {
                ui.label(if self.busy() {
                    "Scanning..."
                } else {
                    "Tick the drives to scan (or add a folder) and press Scan.\n\n\
                     Nothing is removed until you review the list, tick items and confirm."
                });
            });
            return;
        }
        ui.horizontal(|ui| {
            ui.label("Filter:");
            if ui
                .add(
                    egui::TextEdit::singleline(&mut self.search)
                        .hint_text("part of a name or path")
                        .desired_width(320.0),
                )
                .changed()
            {
                self.view_dirty = true;
            }
            ui.label(format!("{} shown", fmt::count(self.view.len() as u64)));
            if let Some(cat) = self.filter {
                ui.label(RichText::new(cat.help()).weak());
            }
        });
        ui.add_space(4.0);

        let mut sort_clicked = None;
        let mut reveal = None;
        let mut copy = None;
        let mut ask = None;
        let row_h = 22.0;
        let show_ai = self.ai_ready() || !self.opinions.is_empty();
        let ai_ready = self.ai_ready() && !self.busy();
        let mut headers = vec![
            (SortCol::Name, "Name"),
            (SortCol::Size, "Size"),
            (SortCol::Modified, "Modified"),
            (SortCol::Why, "Why"),
        ];
        let mut table = TableBuilder::new(ui)
            .striped(true)
            .resizable(true)
            .auto_shrink(false)
            .column(Column::exact(26.0))
            .column(Column::initial(220.0).at_least(80.0).clip(true))
            .column(Column::initial(80.0).at_least(60.0))
            .column(Column::initial(90.0).at_least(70.0))
            .column(Column::initial(190.0).at_least(80.0).clip(true));
        if show_ai {
            table = table.column(Column::initial(210.0).at_least(80.0).clip(true));
            headers.push((SortCol::Ai, "AI opinion"));
        }
        headers.push((SortCol::Folder, "Location"));
        table
            .column(Column::remainder().at_least(100.0).clip(true))
            .header(24.0, |mut h| {
                h.col(|_| {});
                for (col, label) in headers {
                    h.col(|ui| {
                        let arrow = if self.sort.0 == col {
                            if self.sort.1 { "↓" } else { "↑" }
                        } else {
                            ""
                        };
                        // The arrows come from the monospace font, which has them.
                        let mut job = egui::text::LayoutJob::default();
                        let style = ui.style().clone();
                        RichText::new(format!("{label} ")).strong().append_to(
                            &mut job,
                            &style,
                            egui::FontSelection::Default,
                            egui::Align::Center,
                        );
                        RichText::new(arrow).monospace().strong().append_to(
                            &mut job,
                            &style,
                            egui::FontSelection::Default,
                            egui::Align::Center,
                        );
                        if ui.add(egui::Button::new(job).frame(false)).clicked() {
                            sort_clicked = Some(col);
                        }
                    });
                }
            })
            .body(|body| {
                body.rows(row_h, self.view.len(), |mut row| {
                    let i = self.view[row.index()];
                    let why = self.why(&self.cands[i]);
                    let c = &mut self.cands[i];
                    row.col(|ui| {
                        let tip = if c.locked {
                            "Needed by an environment or app: cannot be removed here"
                        } else {
                            ""
                        };
                        let r = ui.add_enabled(!c.locked, egui::Checkbox::without_text(&mut c.checked));
                        if c.locked {
                            r.on_disabled_hover_text(tip);
                        }
                    });
                    row.col(|ui| {
                        let name = if c.is_dir {
                            format!("{}{}", c.name(), std::path::MAIN_SEPARATOR)
                        } else {
                            c.name().to_string()
                        };
                        let r = ui.add(egui::Label::new(name).truncate().sense(egui::Sense::click()));
                        if r.double_clicked() {
                            reveal = Some(c.path.clone());
                        }
                        r.context_menu(|ui| {
                            if ui.button("Show in folder").clicked() {
                                reveal = Some(c.path.clone());
                                ui.close();
                            }
                            if ui.button("Copy path").clicked() {
                                copy = Some(c.path.clone());
                                ui.close();
                            }
                            if ui
                                .add_enabled(ai_ready, egui::Button::new("Ask AI about this"))
                                .clicked()
                            {
                                ask = Some(i);
                                ui.close();
                            }
                        });
                        r.on_hover_text(&c.path);
                    });
                    row.col(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(fmt::size(c.size));
                        });
                    });
                    row.col(|ui| {
                        ui.label(fmt::date(c.mtime));
                    });
                    row.col(|ui| {
                        ui.add(egui::Label::new(why.as_str()).truncate())
                            .on_hover_text(why.as_str());
                    });
                    if show_ai {
                        row.col(|ui| match self.opinions.get(&c.path) {
                            Some(o) => {
                                let mut job = egui::text::LayoutJob::default();
                                let style = ui.style().clone();
                                RichText::new(format!("{} ", o.verdict.label()))
                                    .strong()
                                    .color(verdict_color(o.verdict))
                                    .append_to(&mut job, &style, egui::FontSelection::Default, egui::Align::Center);
                                RichText::new(&o.reason).append_to(
                                    &mut job,
                                    &style,
                                    egui::FontSelection::Default,
                                    egui::Align::Center,
                                );
                                ui.add(egui::Label::new(job).truncate()).on_hover_text(&o.reason);
                            }
                            None => {
                                ui.label(RichText::new("-").weak());
                            }
                        });
                    }
                    row.col(|ui| {
                        ui.add(egui::Label::new(RichText::new(c.folder()).weak()).truncate());
                    });
                });
            });

        if let Some(col) = sort_clicked {
            self.sort = if self.sort.0 == col {
                (col, !self.sort.1)
            } else {
                (col, col == SortCol::Size)
            };
            self.view_dirty = true;
        }
        if let Some(p) = reveal {
            platform::reveal(&p);
        }
        if let Some(p) = copy {
            ui.ctx().copy_text(p);
        }
        if let Some(i) = ask {
            let path = self.cands[i].path.clone();
            // Drop the short batch answer so the window waits for the detailed one.
            self.opinions.remove(&path);
            self.explain = Some(path);
            let ctx = ui.ctx().clone();
            self.start_ai(&ctx, vec![i], true);
        }
    }

    fn ai_section(&mut self, ui: &mut egui::Ui) {
        ui.strong("AI advisor (LM Studio)");
        match &self.ai_state {
            AiState::Checking => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Looking for LM Studio...");
                });
            }
            AiState::Ready => {
                ui.label(RichText::new("Connected").color(verdict_color(Verdict::Safe)));
            }
            AiState::Unavailable(e) => {
                ui.label(RichText::new("Not available").weak());
                ui.label(RichText::new(e.as_str()).small().color(ui.visuals().warn_fg_color));
            }
        }
        ui.horizontal(|ui| {
            ui.add(egui::TextEdit::singleline(&mut self.ai_url).desired_width(170.0))
                .on_hover_text(
                    "Address of an OpenAI-compatible server. File paths are sent to it, so keep it on this computer.",
                );
            if ui
                .add_enabled(
                    !matches!(self.ai_state, AiState::Checking),
                    egui::Button::new("Connect"),
                )
                .clicked()
            {
                self.check_ai();
            }
        });
        if self.ai_ready() {
            egui::ComboBox::from_id_salt("ai_model")
                .selected_text(self.ai_model.clone())
                .width(ui.available_width() - 8.0)
                .show_ui(ui, |ui| {
                    for m in &self.ai_models {
                        ui.selectable_value(&mut self.ai_model, m.clone(), m);
                    }
                });
            ui.label(
                RichText::new(
                    "Right-click an item and choose \"Ask AI\", or ask about all shown items below. \
                               The model only gives opinions: it never ticks or removes anything.",
                )
                .small()
                .weak(),
            );
        }
        if let Some(e) = &self.ai_error {
            ui.label(
                RichText::new(format!("Last error: {e}"))
                    .small()
                    .color(ui.visuals().warn_fg_color),
            );
        }
    }

    fn explain_window(&mut self, ctx: &egui::Context) {
        let Some(path) = self.explain.clone() else { return };
        let mut open = true;
        egui::Window::new("AI opinion")
            .open(&mut open)
            .default_width(520.0)
            .show(ctx, |ui| {
                ui.label(RichText::new(&path).monospace().small());
                ui.add_space(6.0);
                match self.opinions.get(&path) {
                    Some(o) => {
                        ui.label(
                            RichText::new(o.verdict.label())
                                .strong()
                                .size(18.0)
                                .color(verdict_color(o.verdict)),
                        );
                        ui.label(&o.reason);
                    }
                    None if self.busy() => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(format!("Asking {}...", self.ai_model));
                        });
                    }
                    None => {
                        ui.label(self.ai_error.as_deref().unwrap_or("No answer."));
                    }
                }
                ui.add_space(6.0);
                ui.label(
                    RichText::new(
                        "This is a guess by a local model from the path, size and date. Check before removing.",
                    )
                    .small()
                    .weak(),
                );
            });
        if !open {
            self.explain = None;
        }
    }

    fn confirm_dialog(&mut self, ctx: &egui::Context) {
        if !self.confirm {
            return;
        }
        let (n, size) = self.ticked();
        let all_copies = self.fully_ticked_groups();
        let ai_count = |v: Verdict| {
            self.cands
                .iter()
                .filter(|c| c.checked && self.opinions.get(&c.path).is_some_and(|o| o.verdict == v))
                .count()
        };
        let (ai_keep, ai_caution) = (ai_count(Verdict::Keep), ai_count(Verdict::Caution));
        let ticked: Vec<&str> = self
            .cands
            .iter()
            .filter(|c| c.checked)
            .take(8)
            .map(|c| c.path.as_str())
            .collect();
        let mut go = false;
        let mut cancel = false;
        let resp = egui::Modal::new(egui::Id::unique("confirm")).show(ctx, |ui| {
            ui.set_width(560.0);
            if self.permanent {
                ui.heading(
                    RichText::new(format!(
                        "Permanently delete {} items ({})?",
                        fmt::count(n as u64),
                        fmt::size(size)
                    ))
                    .color(DANGER),
                );
                ui.label(
                    RichText::new("They will not go to the Recycle Bin. This cannot be undone.")
                        .color(DANGER)
                        .strong(),
                );
            } else {
                ui.heading(format!(
                    "Move {} items ({}) to the Recycle Bin?",
                    fmt::count(n as u64),
                    fmt::size(size)
                ));
                ui.label("You can restore them from the Recycle Bin. The disk space is freed when you empty it.");
            }
            if all_copies > 0 {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!(
                        "Warning: in {all_copies} duplicate group(s) every copy is ticked, so no copy will be left."
                    ))
                    .color(ui.visuals().warn_fg_color),
                );
            }
            if ai_keep + ai_caution > 0 {
                ui.add_space(4.0);
                let mut parts = Vec::new();
                if ai_keep > 0 {
                    parts.push(format!("Keep for {ai_keep}"));
                }
                if ai_caution > 0 {
                    parts.push(format!("Caution for {ai_caution}"));
                }
                ui.label(
                    RichText::new(format!(
                        "The AI advisor said {} of the ticked items. Sort by \"AI opinion\" to see them.",
                        parts.join(" and ")
                    ))
                    .color(ui.visuals().warn_fg_color),
                );
            }
            ui.add_space(6.0);
            for p in &ticked {
                ui.label(RichText::new(*p).monospace().small());
            }
            if n > ticked.len() {
                ui.label(RichText::new(format!("...and {} more", fmt::count((n - ticked.len()) as u64))).small());
            }
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                let label = if self.permanent {
                    "Delete permanently"
                } else {
                    "Move to Recycle Bin"
                };
                let mut b = egui::Button::new(RichText::new(label).strong());
                if self.permanent {
                    b = b.fill(DANGER);
                }
                if ui.add(b).clicked() {
                    go = true;
                }
                if ui.button("Cancel").clicked() {
                    cancel = true;
                }
            });
        });
        if resp.should_close() {
            cancel = true;
        }
        if go {
            self.confirm = false;
            self.start_delete(ctx);
        } else if cancel {
            self.confirm = false;
        }
    }

    fn failures_window(&mut self, ctx: &egui::Context) {
        if !self.show_failures {
            return;
        }
        let mut open = true;
        egui::Window::new("Could not remove")
            .open(&mut open)
            .default_size([700.0, 300.0])
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    for (p, e) in &self.failures {
                        ui.label(RichText::new(p).monospace().small());
                        ui.label(RichText::new(format!("    {e}")).small().weak());
                    }
                });
            });
        self.show_failures = open;
    }
}

fn verdict_color(v: Verdict) -> Color32 {
    match v {
        Verdict::Safe => Color32::from_rgb(80, 170, 90),
        Verdict::Caution => Color32::from_rgb(220, 150, 40),
        Verdict::Keep => DANGER,
    }
}
