use crate::classifier::{classify, Protection};
use crate::collector::ProcRow;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Instant;

/// How many CPU samples to retain per row and for the global history.
pub const HISTORY_LEN: usize = 60;
/// A row that stays at or above this CPU % for `ALERT_SAMPLES` refreshes
/// (about 30s) raises a heavy app alert.
pub const ALERT_CPU: f32 = 80.0;
const ALERT_SAMPLES: usize = 20;
const KILL_LOG_LEN: usize = 10;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct KillTarget {
    pub pid: u32,
    pub name: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    None,
    Quit,
    /// Kill every target in the selected row or batch, preserving each real OS process name.
    Kill(Vec<KillTarget>, String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusKind {
    Progress,
    Success,
    Alert,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusMsg {
    pub kind: StatusKind,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sort {
    Cpu,
    Ram,
    Name,
}

impl Sort {
    pub fn label(self) -> &'static str {
        match self {
            Sort::Cpu => "cpu",
            Sort::Ram => "ram",
            Sort::Name => "name",
        }
    }
}

/// One visible row: either a single process or an aggregated app group.
#[derive(Debug, Clone)]
pub struct DisplayRow {
    /// Stable identity used to keep the cursor on the same row across refreshes.
    pub key: String,
    pub label: String,
    pub cpu_pct: f32,
    pub ram_pct: f32,
    pub pids: Vec<u32>,
    pub targets: Vec<KillTarget>,
    pub count: usize,
    pub protected: bool,
    /// Listening TCP ports (union across the group's members), sorted.
    pub ports: Vec<u16>,
    pub mem_bytes: u64,
    pub read_per_sec: u64,
    pub write_per_sec: u64,
    /// Run time of the oldest member.
    pub run_time_secs: u64,
    /// State of the first (busiest) member.
    pub state: String,
    /// Working directory of the first member. Shown only for single processes.
    pub cwd: String,
    /// How many places the row would move up (positive) or down (negative)
    /// if the list were sorted again now.
    pub moves: i32,
}

/// True when `row` matches a lowercase `/` filter query across process name,
/// mapped app group, PID, working directory, or listening TCP port (`:3000`
/// filters strictly by listening ports; `:` alone lists all listening servers).
fn row_matches_filter(row: &ProcRow, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    if let Some(port_query) = query.strip_prefix(':') {
        if port_query.is_empty() {
            return !row.ports.is_empty();
        }
        return row
            .ports
            .iter()
            .any(|port| port.to_string().contains(port_query));
    }
    row.name.to_lowercase().contains(query)
        || app_group(&row.name).to_lowercase().contains(query)
        || row.pid.to_string().contains(query)
        || row.cwd.to_lowercase().contains(query)
        || row.ports.iter().any(|port| port.to_string() == query)
}
/// Collapse a process name to its app group by trimming helper/parenthetical
/// suffixes and mapping common macOS multi-process helper families.
pub fn app_group(name: &str) -> String {
    if name.starts_with("com.apple.WebKit.") {
        return "Safari (WebKit)".to_string();
    }
    let had_helper = name.contains(" Helper");
    let mut s = name;
    if let Some(i) = s.find(" Helper") {
        s = &s[..i];
    }
    if let Some(i) = s.find(" (") {
        s = &s[..i];
    }
    let base = s.trim();
    match base {
        "Code" if had_helper => "VS Code".to_string(),
        "Cursor" if had_helper => "Cursor".to_string(),
        other => other.to_string(),
    }
}

pub struct App {
    raw: Vec<ProcRow>,
    pub display: Vec<DisplayRow>,
    pub selected: usize,
    pub status: Option<StatusMsg>,
    /// Issued kills not yet observed gone: (pids, label).
    pending: Vec<(Vec<u32>, String)>,
    pub grouped: bool,
    pub sort: Sort,
    pub filter: String,
    /// True while the user is typing a filter query.
    pub filtering: bool,
    /// Per-row CPU sample history, keyed by display-row key (oldest→newest).
    pub history: HashMap<String, VecDeque<f32>>,
    /// Global CPU usage history for the header sparkline (oldest→newest).
    pub cpu_history: VecDeque<f32>,
    /// Global memory usage history for the charts page (oldest→newest).
    pub mem_history: VecDeque<f32>,
    /// Rows the user has marked for batch kill, by display-row key.
    pub marked: HashSet<String>,
    /// Rows kept at the top of the list, by display-row key.
    pub pinned: HashSet<String>,
    /// Rows seen at the last sort. Anything else is shown as new.
    pub sorted_keys: HashSet<String>,
    pub sorted_at: Instant,
    /// Rows currently over the alert limit, so each alert fires once.
    alerted: HashSet<String>,
    /// Alerts raised by the last refresh, taken by the event loop.
    pub new_alerts: Vec<String>,
    /// Recent confirmed kills, newest last.
    pub kill_log: VecDeque<(Instant, String)>,
    pub show_help: bool,
    pub show_charts: bool,
    pub show_inspector: bool,
    pub inspector_selected: usize,
}

impl App {
    pub fn new() -> Self {
        App {
            raw: Vec::new(),
            display: Vec::new(),
            selected: 0,
            status: None,
            pending: Vec::new(),
            grouped: true,
            sort: Sort::Cpu,
            filter: String::new(),
            filtering: false,
            history: HashMap::new(),
            cpu_history: VecDeque::new(),
            mem_history: VecDeque::new(),
            marked: HashSet::new(),
            pinned: HashSet::new(),
            sorted_keys: HashSet::new(),
            sorted_at: Instant::now(),
            alerted: HashSet::new(),
            new_alerts: Vec::new(),
            kill_log: VecDeque::new(),
            show_help: false,
            show_charts: false,
            show_inspector: false,
            inspector_selected: 0,
        }
    }

    /// Individual `ProcRow` members of the currently selected display row,
    /// ordered according to the active sort.
    pub fn inspected_members(&self) -> Vec<ProcRow> {
        let Some(d) = self.display.get(self.selected) else {
            return Vec::new();
        };
        let mut members: Vec<ProcRow> = self
            .raw
            .iter()
            .filter(|r| d.pids.contains(&r.pid))
            .cloned()
            .collect();
        match self.sort {
            Sort::Ram => members.sort_by(|a, b| {
                b.mem_bytes
                    .cmp(&a.mem_bytes)
                    .then_with(|| b.ram_pct.total_cmp(&a.ram_pct))
            }),
            Sort::Name => members.sort_by_key(|r| r.name.to_lowercase()),
            Sort::Cpu => members.sort_by(|a, b| b.cpu_pct.total_cmp(&a.cpu_pct)),
        }
        members
    }

    /// Record one global CPU and memory sample for the sparklines and charts page.
    pub fn record_stats(&mut self, cpu_pct: f32, mem_pct: f32) {
        for (history, value) in [
            (&mut self.cpu_history, cpu_pct),
            (&mut self.mem_history, mem_pct),
        ] {
            history.push_back(value);
            while history.len() > HISTORY_LEN {
                history.pop_front();
            }
        }
    }

    /// Record kills; status shows "killing…" until every pid disappears.
    pub fn register_kill(&mut self, pids: Vec<u32>, label: String) {
        let detail = match pids.as_slice() {
            [] => return,
            [single] => single.to_string(),
            many => format!("{} procs", many.len()),
        };
        self.set_status(StatusKind::Progress, format!("killing {label} ({detail})…"));
        self.pending.push((pids, label));
    }

    pub fn set_status(&mut self, kind: StatusKind, text: impl Into<String>) {
        self.status = Some(StatusMsg {
            kind,
            text: text.into(),
        });
    }

    pub fn visible_marked_count(&self) -> usize {
        self.display
            .iter()
            .filter(|d| self.marked.contains(&d.key))
            .count()
    }

    pub fn set_rows(&mut self, rows: Vec<ProcRow>) {
        self.raw = rows;

        // Prune marks and pins whose backing process/group no longer exists.
        let live_keys: HashSet<String> = self
            .raw
            .iter()
            .map(|r| {
                if self.grouped {
                    app_group(&r.name)
                } else {
                    format!("pid:{}", r.pid)
                }
            })
            .collect();
        self.marked.retain(|k| live_keys.contains(k));
        self.pinned.retain(|k| live_keys.contains(k));

        // Resolve pending kills against the processes still present.
        let present: std::collections::HashSet<u32> = self.raw.iter().map(|r| r.pid).collect();
        let pending = std::mem::take(&mut self.pending);
        for (pids, label) in pending {
            let alive: Vec<u32> = pids.into_iter().filter(|p| present.contains(p)).collect();
            if alive.is_empty() {
                self.set_status(StatusKind::Success, format!("✓ killed {label}"));
                self.kill_log.push_back((Instant::now(), label));
                if self.kill_log.len() > KILL_LOG_LEN {
                    self.kill_log.pop_front();
                }
            } else {
                self.pending.push((alive, label));
            }
        }

        self.rebuild(true);
        self.sample_history();
        self.check_alerts();
    }

    /// Raise one alert per row that stayed over `ALERT_CPU` for the last
    /// `ALERT_SAMPLES` refreshes. The row can alert again after it cools down.
    fn check_alerts(&mut self) {
        let mut still_hot = HashSet::new();
        for d in &self.display {
            if d.protected || d.cpu_pct < ALERT_CPU {
                continue;
            }
            let hot_samples = self.history.get(&d.key).map_or(0, |history| {
                history
                    .iter()
                    .rev()
                    .take_while(|&&cpu| cpu >= ALERT_CPU)
                    .count()
            });
            if hot_samples < ALERT_SAMPLES {
                continue;
            }
            still_hot.insert(d.key.clone());
            if !self.alerted.contains(&d.key) {
                self.status = Some(StatusMsg {
                    kind: StatusKind::Alert,
                    text: format!("⚠ {} over {ALERT_CPU:.0}% CPU for 30s", d.label),
                });
                self.new_alerts.push(d.label.clone());
            }
        }
        self.alerted = still_hot;
    }

    pub fn is_alerted(&self, row_key: &str) -> bool {
        self.alerted.contains(row_key)
    }

    /// Append the current CPU value to each visible row's history, carrying
    /// over prior samples and dropping rows that no longer exist.
    fn sample_history(&mut self) {
        let mut next: HashMap<String, VecDeque<f32>> = HashMap::new();
        for d in &self.display {
            let mut dq = self.history.remove(&d.key).unwrap_or_default();
            dq.push_back(d.cpu_pct);
            while dq.len() > HISTORY_LEN {
                dq.pop_front();
            }
            next.insert(d.key.clone(), dq);
        }
        self.history = next;
    }

    /// Recompute the visible rows from raw data, applying filter, grouping and
    /// sort, while keeping the cursor on the same logical row when possible.
    /// With `keep_order`, rows already on screen keep their place and new rows
    /// go below them, so the list doesn't reshuffle every tick.
    pub fn rebuild(&mut self, keep_order: bool) {
        let prev_key = self.display.get(self.selected).map(|d| d.key.clone());
        let previous_order: HashMap<String, usize> = if keep_order {
            self.display
                .iter()
                .enumerate()
                .map(|(index, d)| (d.key.clone(), index))
                .collect()
        } else {
            HashMap::new()
        };
        let q = self.filter.to_lowercase();

        let filtered = self.raw.iter().filter(|r| row_matches_filter(r, &q));

        let mut display: Vec<DisplayRow> = if self.grouped {
            let mut map: HashMap<String, DisplayRow> = HashMap::new();
            for r in filtered {
                let key = app_group(&r.name);
                let protected = classify(&r.name, r.pid) == Protection::Protected;
                let entry = map.entry(key.clone()).or_insert_with(|| DisplayRow {
                    key: key.clone(),
                    label: key.clone(),
                    cpu_pct: 0.0,
                    ram_pct: 0.0,
                    pids: Vec::new(),
                    targets: Vec::new(),
                    count: 0,
                    protected: false,
                    ports: Vec::new(),
                    mem_bytes: 0,
                    read_per_sec: 0,
                    write_per_sec: 0,
                    run_time_secs: 0,
                    state: r.state.clone(),
                    cwd: r.cwd.clone(),
                    moves: 0,
                });
                entry.cpu_pct += r.cpu_pct;
                entry.ram_pct += r.ram_pct;
                entry.mem_bytes += r.mem_bytes;
                entry.read_per_sec += r.read_per_sec;
                entry.write_per_sec += r.write_per_sec;
                entry.run_time_secs = entry.run_time_secs.max(r.run_time_secs);
                entry.pids.push(r.pid);
                entry.targets.push(KillTarget {
                    pid: r.pid,
                    name: r.name.clone(),
                });
                entry.count += 1;
                entry.protected = entry.protected || protected;
                for &p in &r.ports {
                    if !entry.ports.contains(&p) {
                        entry.ports.push(p);
                    }
                }
            }
            let mut rows: Vec<DisplayRow> = map.into_values().collect();
            for row in &mut rows {
                row.ports.sort_unstable();
            }
            rows
        } else {
            filtered
                .map(|r| DisplayRow {
                    key: format!("pid:{}", r.pid),
                    label: r.name.clone(),
                    cpu_pct: r.cpu_pct,
                    ram_pct: r.ram_pct,
                    pids: vec![r.pid],
                    targets: vec![KillTarget {
                        pid: r.pid,
                        name: r.name.clone(),
                    }],
                    count: 1,
                    protected: classify(&r.name, r.pid) == Protection::Protected,
                    ports: r.ports.clone(),
                    mem_bytes: r.mem_bytes,
                    read_per_sec: r.read_per_sec,
                    write_per_sec: r.write_per_sec,
                    run_time_secs: r.run_time_secs,
                    state: r.state.clone(),
                    cwd: r.cwd.clone(),
                    moves: 0,
                })
                .collect()
        };

        // Start from the current order so rows with equal values (many idle
        // apps at 0% CPU) keep their place and don't count as moved.
        display.sort_by_key(|d| previous_order.get(&d.key).copied().unwrap_or(usize::MAX));
        match self.sort {
            Sort::Cpu => display.sort_by(|a, b| {
                b.cpu_pct
                    .partial_cmp(&a.cpu_pct)
                    .unwrap_or(std::cmp::Ordering::Equal)
            }),
            Sort::Ram => display.sort_by(|a, b| {
                b.ram_pct
                    .partial_cmp(&a.ram_pct)
                    .unwrap_or(std::cmp::Ordering::Equal)
            }),
            Sort::Name => display.sort_by_key(|d| d.label.to_lowercase()),
        }
        display.sort_by_key(|d| !self.pinned.contains(&d.key));
        let sorted_rank: HashMap<String, usize> = display
            .iter()
            .enumerate()
            .map(|(index, d)| (d.key.clone(), index))
            .collect();

        display.sort_by_key(|d| previous_order.get(&d.key).copied().unwrap_or(usize::MAX));
        display.sort_by_key(|d| !self.pinned.contains(&d.key));
        for (index, d) in display.iter_mut().enumerate() {
            d.moves = index as i32 - sorted_rank[&d.key] as i32;
        }

        if !keep_order || self.display.is_empty() {
            self.sorted_keys = display.iter().map(|d| d.key.clone()).collect();
            self.sorted_at = Instant::now();
        }
        self.display = display;

        // Keep the cursor on the same row identity; otherwise clamp.
        self.selected = match prev_key {
            Some(k) => self.display.iter().position(|d| d.key == k).unwrap_or(0),
            None => 0,
        };
        let max = self.display.len().saturating_sub(1);
        if self.selected > max {
            self.selected = max;
        }
        if self.display.is_empty() {
            self.show_inspector = false;
            self.inspector_selected = 0;
        } else if self.show_inspector {
            let member_max = self.inspected_members().len().saturating_sub(1);
            if self.inspector_selected > member_max {
                self.inspector_selected = member_max;
            }
        }
    }

    #[cfg(test)]
    pub fn handle_key(&mut self, code: KeyCode) -> Action {
        self.handle_key_event(KeyEvent::from(code))
    }

    pub fn handle_key_event(&mut self, key: KeyEvent) -> Action {
        let code = key.code;
        let mods = key.modifiers;
        if mods.contains(KeyModifiers::CONTROL) && matches!(code, KeyCode::Char('c' | 'C')) {
            return Action::Quit;
        }
        if self.filtering {
            return self.handle_filter_key(key);
        }
        if self.show_help {
            if !mods.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) {
                self.show_help = false;
            }
            return Action::None;
        }
        if self.show_charts {
            if mods.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) {
                return Action::None;
            }
            match code {
                KeyCode::Char('q') => return Action::Quit,
                KeyCode::Char('v') | KeyCode::Esc => self.show_charts = false,
                KeyCode::Char('?') => self.show_help = true,
                _ => {}
            }
            return Action::None;
        }
        if self.show_inspector {
            if mods.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) {
                return Action::None;
            }
            return self.handle_inspector_key(code);
        }
        if mods.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) {
            return Action::None;
        }

        let len = self.display.len();
        match code {
            KeyCode::Char('q') => Action::Quit,
            KeyCode::Esc => {
                // Esc clears active filter first, then marks; quits only when idle.
                if !self.filter.is_empty() {
                    self.filter.clear();
                    self.rebuild(true);
                    Action::None
                } else if !self.marked.is_empty() {
                    self.marked.clear();
                    Action::None
                } else {
                    Action::Quit
                }
            }
            KeyCode::Char(' ') => {
                if let Some(d) = self.display.get(self.selected) {
                    let key = d.key.clone();
                    if !self.marked.remove(&key) {
                        self.marked.insert(key);
                    }
                }
                Action::None
            }
            KeyCode::Char('/') => {
                self.filtering = true;
                Action::None
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if self.selected + 1 < len {
                    self.selected += 1;
                }
                Action::None
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.selected = self.selected.saturating_sub(1);
                Action::None
            }
            KeyCode::Char('g') | KeyCode::Home => {
                self.selected = 0;
                Action::None
            }
            KeyCode::Char('G') | KeyCode::End => {
                self.selected = len.saturating_sub(1);
                Action::None
            }
            KeyCode::PageDown => {
                self.selected = (self.selected + 10).min(len.saturating_sub(1));
                Action::None
            }
            KeyCode::PageUp => {
                self.selected = self.selected.saturating_sub(10);
                Action::None
            }
            KeyCode::Char('c') => {
                self.sort = Sort::Cpu;
                self.rebuild(false);
                Action::None
            }
            KeyCode::Char('m') => {
                self.sort = Sort::Ram;
                self.rebuild(false);
                Action::None
            }
            KeyCode::Char('n') => {
                self.sort = Sort::Name;
                self.rebuild(false);
                Action::None
            }
            KeyCode::Char('t') => {
                self.grouped = !self.grouped;
                self.marked.clear();
                self.pinned.clear();
                self.rebuild(false);
                Action::None
            }
            KeyCode::Char('?') => {
                self.show_help = true;
                Action::None
            }
            KeyCode::Char('v') => {
                self.show_charts = true;
                Action::None
            }
            KeyCode::Char('i') | KeyCode::Enter => {
                if !self.display.is_empty() {
                    self.show_inspector = true;
                    self.inspector_selected = 0;
                }
                Action::None
            }
            KeyCode::Char('p') => {
                if let Some(d) = self.display.get(self.selected) {
                    let row_key = d.key.clone();
                    if !self.pinned.remove(&row_key) {
                        self.pinned.insert(row_key);
                    }
                    self.rebuild(true);
                }
                Action::None
            }
            KeyCode::Char('X') => {
                let Some(d) = self.display.get(self.selected) else {
                    return Action::None;
                };
                if d.protected {
                    self.set_status(
                        StatusKind::Error,
                        format!("{} is protected — not killed", d.label),
                    );
                    return Action::None;
                }
                let target = self
                    .heaviest_member(d)
                    .unwrap_or_else(|| d.targets[0].clone());
                let pid = target.pid;
                Action::Kill(vec![target], format!("{} ({pid})", d.label))
            }
            KeyCode::Char('x') => {
                if self.visible_marked_count() > 0 {
                    return self.kill_marked();
                }
                let Some(d) = self.display.get(self.selected) else {
                    return Action::None;
                };
                if d.protected {
                    self.set_status(
                        StatusKind::Error,
                        format!("{} is protected — not killed", d.label),
                    );
                    Action::None
                } else {
                    Action::Kill(d.targets.clone(), d.label.clone())
                }
            }
            _ => Action::None,
        }
    }

    /// Pick the single heaviest member of `row` according to the active sort
    /// (highest memory when sorted by RAM, otherwise highest CPU).
    fn heaviest_member(&self, row: &DisplayRow) -> Option<KillTarget> {
        self.raw
            .iter()
            .filter(|r| row.pids.contains(&r.pid))
            .max_by(|a, b| match self.sort {
                Sort::Ram => a
                    .mem_bytes
                    .cmp(&b.mem_bytes)
                    .then_with(|| a.ram_pct.total_cmp(&b.ram_pct)),
                _ => a.cpu_pct.total_cmp(&b.cpu_pct),
            })
            .map(|r| KillTarget {
                pid: r.pid,
                name: r.name.clone(),
            })
    }

    /// Kill every visible marked, non-protected row. Clears the processed marks.
    fn kill_marked(&mut self) -> Action {
        let mut targets = Vec::new();
        let mut rows = 0usize;
        let mut skipped_protected = 0usize;
        let mut consumed = Vec::new();
        for d in &self.display {
            if self.marked.contains(&d.key) {
                consumed.push(d.key.clone());
                if d.protected {
                    skipped_protected += 1;
                } else {
                    targets.extend(d.targets.iter().cloned());
                    rows += 1;
                }
            }
        }
        for key in consumed {
            self.marked.remove(&key);
        }
        if targets.is_empty() {
            self.set_status(
                StatusKind::Error,
                format!("nothing killable selected ({skipped_protected} protected)"),
            );
            Action::None
        } else {
            Action::Kill(targets, format!("{rows} selected"))
        }
    }

    fn handle_inspector_key(&mut self, code: KeyCode) -> Action {
        let members = self.inspected_members();
        let len = members.len();
        match code {
            KeyCode::Char('q') => Action::Quit,
            KeyCode::Esc | KeyCode::Char('i') | KeyCode::Enter => {
                self.show_inspector = false;
                Action::None
            }
            KeyCode::Char('?') => {
                self.show_help = true;
                Action::None
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if self.inspector_selected + 1 < len {
                    self.inspector_selected += 1;
                }
                Action::None
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.inspector_selected = self.inspector_selected.saturating_sub(1);
                Action::None
            }
            KeyCode::Char('g') | KeyCode::Home => {
                self.inspector_selected = 0;
                Action::None
            }
            KeyCode::Char('G') | KeyCode::End => {
                self.inspector_selected = len.saturating_sub(1);
                Action::None
            }
            KeyCode::Char('x') => {
                let Some(member) = members.get(self.inspector_selected) else {
                    return Action::None;
                };
                if classify(&member.name, member.pid) == Protection::Protected {
                    self.set_status(
                        StatusKind::Error,
                        format!("{} ({}) is protected — not killed", member.name, member.pid),
                    );
                    return Action::None;
                }
                if len <= 1 {
                    self.show_inspector = false;
                }
                Action::Kill(
                    vec![KillTarget {
                        pid: member.pid,
                        name: member.name.clone(),
                    }],
                    format!("{} ({})", member.name, member.pid),
                )
            }
            _ => Action::None,
        }
    }

    fn handle_filter_key(&mut self, key: KeyEvent) -> Action {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('u' | 'U') => {
                    self.filter.clear();
                    self.rebuild(true);
                }
                KeyCode::Char('w' | 'W') => {
                    let trimmed = self.filter.trim_end().len();
                    self.filter.truncate(trimmed);
                    while let Some(ch) = self.filter.chars().next_back() {
                        if ch.is_whitespace() {
                            break;
                        }
                        self.filter.pop();
                    }
                    self.rebuild(true);
                }
                _ => {}
            }
            return Action::None;
        }
        if key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            return Action::None;
        }
        match key.code {
            KeyCode::Esc => {
                self.filtering = false;
                self.filter.clear();
                self.rebuild(true);
            }
            KeyCode::Enter => {
                self.filtering = false;
            }
            KeyCode::Backspace => {
                self.filter.pop();
                self.rebuild(true);
            }
            KeyCode::Char(c) => {
                self.filter.push(c);
                self.rebuild(true);
            }
            _ => {}
        }
        Action::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(pid: u32, name: &str, cpu: f32) -> ProcRow {
        ProcRow {
            pid,
            name: name.to_string(),
            cpu_pct: cpu,
            ram_pct: 0.0,
            ..Default::default()
        }
    }

    fn rowm(pid: u32, name: &str, cpu: f32, ram: f32) -> ProcRow {
        ProcRow {
            pid,
            name: name.to_string(),
            cpu_pct: cpu,
            ram_pct: ram,
            ..Default::default()
        }
    }

    fn app_with(rows: Vec<ProcRow>) -> App {
        let mut a = App::new();
        a.set_rows(rows);
        a
    }

    #[test]
    fn down_and_up_move_selection_within_bounds() {
        let mut a = app_with(vec![row(1, "alpha", 9.0), row(2, "bravo", 8.0)]);
        assert_eq!(a.selected, 0);
        a.handle_key(KeyCode::Down);
        assert_eq!(a.selected, 1);
        a.handle_key(KeyCode::Down); // clamp at bottom
        assert_eq!(a.selected, 1);
        a.handle_key(KeyCode::Up);
        assert_eq!(a.selected, 0);
        a.handle_key(KeyCode::Up); // clamp at top
        assert_eq!(a.selected, 0);
    }

    #[test]
    fn fresh_app_starts_selected_on_top_row() {
        // First populated snapshot must leave the cursor on row 0 (the hottest),
        // not somewhere in the middle.
        let a = app_with(vec![
            row(1, "low", 5.0),
            row(2, "hot", 90.0),
            row(3, "mid", 40.0),
        ]);
        assert_eq!(a.selected, 0);
        assert_eq!(
            a.display[0].label, "hot",
            "row 0 is the highest-CPU process"
        );
    }

    #[test]
    fn j_and_k_move_down_and_up_like_arrows() {
        let mut a = app_with(vec![row(1, "alpha", 9.0), row(2, "bravo", 8.0)]);
        a.handle_key(KeyCode::Char('j'));
        assert_eq!(a.selected, 1);
        a.handle_key(KeyCode::Char('k'));
        assert_eq!(a.selected, 0);
    }

    #[test]
    fn g_and_shift_g_jump_to_ends() {
        let mut a = app_with(vec![row(1, "a", 9.0), row(2, "b", 8.0), row(3, "c", 7.0)]);
        a.handle_key(KeyCode::Char('G'));
        assert_eq!(a.selected, 2);
        a.handle_key(KeyCode::Char('g'));
        assert_eq!(a.selected, 0);
    }

    #[test]
    fn q_returns_quit() {
        let mut a = app_with(vec![row(500, "x", 1.0)]);
        assert_eq!(a.handle_key(KeyCode::Char('q')), Action::Quit);
    }

    #[test]
    fn x_on_killable_returns_kill_with_pids() {
        let mut a = app_with(vec![row(8981, "python", 99.0)]);
        assert_eq!(
            a.handle_key(KeyCode::Char('x')),
            Action::Kill(
                vec![KillTarget {
                    pid: 8981,
                    name: "python".to_string(),
                }],
                "python".to_string(),
            )
        );
    }

    #[test]
    fn x_on_protected_returns_none_and_sets_error_status() {
        let mut a = app_with(vec![row(50, "WindowServer", 42.0)]);
        assert_eq!(a.handle_key(KeyCode::Char('x')), Action::None);
        assert_eq!(
            a.status.as_ref().map(|s| s.kind),
            Some(StatusKind::Error),
            "protected refusal must carry Error kind, never Success"
        );
    }

    #[test]
    fn grouped_aggregates_app_helpers() {
        let a = app_with(vec![
            row(1, "Google Chrome Helper (Renderer)", 10.0),
            row(2, "Google Chrome Helper (GPU)", 5.0),
            row(3, "python", 50.0),
        ]);
        // grouped is on by default: the two Chrome helpers collapse to one row.
        let chrome = a
            .display
            .iter()
            .find(|d| d.label == "Google Chrome")
            .unwrap();
        assert_eq!(chrome.count, 2);
        assert_eq!(chrome.cpu_pct, 15.0);
        assert_eq!(chrome.pids.len(), 2);
        // python stays its own row.
        assert!(a
            .display
            .iter()
            .any(|d| d.label == "python" && d.count == 1));
    }

    #[test]
    fn killing_a_group_targets_all_its_pids() {
        let mut a = app_with(vec![
            row(1001, "Google Chrome Helper (Renderer)", 10.0),
            row(1002, "Google Chrome Helper (GPU)", 5.0),
        ]);
        // Chrome is the top row by CPU.
        match a.handle_key(KeyCode::Char('x')) {
            Action::Kill(mut targets, label) => {
                assert_eq!(label, "Google Chrome");
                targets.sort();
                assert_eq!(
                    targets,
                    vec![
                        KillTarget {
                            pid: 1001,
                            name: "Google Chrome Helper (Renderer)".to_string(),
                        },
                        KillTarget {
                            pid: 1002,
                            name: "Google Chrome Helper (GPU)".to_string(),
                        },
                    ]
                );
            }
            other => panic!("expected Kill, got {other:?}"),
        }
    }

    #[test]
    fn grouped_row_unions_member_ports() {
        let mut r1 = rowm(1001, "node Helper (a)", 10.0, 0.0);
        r1.ports = vec![3000];
        let mut r2 = rowm(1002, "node Helper (b)", 5.0, 0.0);
        r2.ports = vec![8080, 3000];
        let mut a = App::new();
        a.set_rows(vec![r1, r2]);
        let node = a.display.iter().find(|d| d.label == "node").unwrap();
        assert_eq!(node.ports, vec![3000, 8080], "ports unioned and sorted");
    }

    #[test]
    fn toggle_grouping_splits_into_individual_rows() {
        let mut a = app_with(vec![
            row(1, "Google Chrome Helper (Renderer)", 10.0),
            row(2, "Google Chrome Helper (GPU)", 5.0),
        ]);
        assert_eq!(a.display.len(), 1, "grouped: one Chrome row");
        a.handle_key(KeyCode::Char('t')); // ungroup
        assert_eq!(a.display.len(), 2, "ungrouped: two helper rows");
    }

    #[test]
    fn filter_narrows_to_matching_names() {
        let mut a = app_with(vec![row(1, "python", 9.0), row(2, "node", 8.0)]);
        a.handle_key(KeyCode::Char('/'));
        a.handle_key(KeyCode::Char('p'));
        a.handle_key(KeyCode::Char('y'));
        assert_eq!(a.display.len(), 1);
        assert_eq!(a.display[0].label, "python");
        // Esc clears the filter and restores the full list.
        a.handle_key(KeyCode::Esc);
        assert_eq!(a.display.len(), 2);
    }

    #[test]
    fn sort_by_ram_orders_by_memory() {
        let mut a = app_with(vec![rowm(1, "a", 90.0, 1.0), rowm(2, "b", 1.0, 50.0)]);
        a.handle_key(KeyCode::Char('m'));
        assert_eq!(a.display[0].label, "b", "highest RAM first");
        a.handle_key(KeyCode::Char('c'));
        assert_eq!(a.display[0].label, "a", "highest CPU first");
    }

    #[test]
    fn register_kill_then_disappearance_flips_status_to_killed() {
        let mut a = app_with(vec![row(8981, "python", 99.0), row(1, "a", 1.0)]);
        a.register_kill(vec![8981], "python".to_string());
        assert_eq!(a.status.as_ref().unwrap().kind, StatusKind::Progress);
        assert!(a.status.as_ref().unwrap().text.contains("killing"));
        a.set_rows(vec![row(1, "a", 1.0)]);
        let st = a.status.as_ref().unwrap();
        assert_eq!(st.kind, StatusKind::Success);
        assert!(
            st.text.contains("killed") && st.text.contains("python"),
            "got: {}",
            st.text
        );
    }

    #[test]
    fn register_kill_keeps_killing_while_any_pid_present() {
        let mut a = app_with(vec![
            row(1, "Chrome Helper", 10.0),
            row(2, "Chrome Helper", 5.0),
        ]);
        a.register_kill(vec![1, 2], "Chrome".to_string());
        // Only pid 1 died; pid 2 still alive → still killing.
        a.set_rows(vec![row(2, "Chrome Helper", 5.0)]);
        assert!(a.status.as_ref().unwrap().text.contains("killing"));
    }

    #[test]
    fn history_accumulates_cpu_samples_per_row() {
        let mut a = App::new();
        a.set_rows(vec![row(8981, "python", 10.0)]);
        a.set_rows(vec![row(8981, "python", 20.0)]);
        let key = a.display[0].key.clone();
        let hist = a.history.get(&key).unwrap();
        assert_eq!(hist.len(), 2);
        assert_eq!(hist.back().copied(), Some(20.0));
    }

    #[test]
    fn history_drops_rows_that_disappear() {
        let mut a = App::new();
        a.set_rows(vec![row(8981, "python", 10.0), row(8982, "node", 5.0)]);
        a.set_rows(vec![row(8981, "python", 12.0)]);
        // node is gone → its history is dropped.
        assert!(a.history.keys().all(|k| !k.contains("8982")));
        assert_eq!(a.history.len(), 1);
    }

    #[test]
    fn space_marks_and_unmarks_the_selected_row() {
        let mut a = app_with(vec![row(8981, "python", 99.0)]);
        let key = a.display[0].key.clone();
        a.handle_key(KeyCode::Char(' '));
        assert!(a.marked.contains(&key));
        a.handle_key(KeyCode::Char(' '));
        assert!(!a.marked.contains(&key));
    }

    #[test]
    fn x_with_marks_batch_kills_all_marked_killable_rows() {
        let mut a = app_with(vec![row(8981, "python", 99.0), row(8982, "node", 50.0)]);
        a.selected = 0;
        a.handle_key(KeyCode::Char(' ')); // mark python
        a.selected = 1;
        a.handle_key(KeyCode::Char(' ')); // mark node
        match a.handle_key(KeyCode::Char('x')) {
            Action::Kill(mut targets, label) => {
                targets.sort();
                assert_eq!(
                    targets,
                    vec![
                        KillTarget {
                            pid: 8981,
                            name: "python".to_string(),
                        },
                        KillTarget {
                            pid: 8982,
                            name: "node".to_string(),
                        },
                    ]
                );
                assert_eq!(label, "2 selected");
            }
            other => panic!("expected batch Kill, got {other:?}"),
        }
        assert!(a.marked.is_empty(), "marks cleared after kill");
    }

    #[test]
    fn esc_clears_active_filter_then_marks_before_quitting() {
        let mut a = app_with(vec![row(8981, "python", 99.0), row(8982, "node", 50.0)]);
        a.handle_key(KeyCode::Char(' ')); // mark python
        a.handle_key(KeyCode::Char('/'));
        a.handle_key(KeyCode::Char('d'));
        a.handle_key(KeyCode::Enter); // commit filter "d" -> only node visible
        assert_eq!(a.display.len(), 1);
        assert_eq!(
            a.handle_key(KeyCode::Esc),
            Action::None,
            "first Esc clears committed filter without quitting"
        );
        assert!(a.filter.is_empty());
        assert_eq!(a.display.len(), 2);
        assert_eq!(
            a.handle_key(KeyCode::Esc),
            Action::None,
            "second Esc clears marks"
        );
        assert!(a.marked.is_empty());
        assert_eq!(
            a.handle_key(KeyCode::Esc),
            Action::Quit,
            "third Esc quits when idle"
        );
    }

    #[test]
    fn exited_rows_prune_stale_marks_and_pins() {
        let mut a = app_with(vec![row(8981, "python", 99.0), row(8982, "node", 50.0)]);
        a.handle_key(KeyCode::Char(' '));
        a.handle_key(KeyCode::Char('p'));
        assert_eq!(a.marked.len(), 1);
        assert_eq!(a.pinned.len(), 1);
        a.set_rows(vec![row(8982, "node", 50.0)]);
        assert!(a.marked.is_empty(), "exited process mark pruned");
        assert!(a.pinned.is_empty(), "exited process pin pruned");
    }

    #[test]
    fn v_toggles_charts_view_and_esc_returns_to_table() {
        let mut a = app_with(vec![row(8981, "python", 99.0)]);
        assert!(!a.show_charts);
        a.handle_key(KeyCode::Char('v'));
        assert!(a.show_charts);
        assert_eq!(a.handle_key(KeyCode::Esc), Action::None);
        assert!(!a.show_charts);
        a.handle_key(KeyCode::Char('v'));
        assert_eq!(a.handle_key(KeyCode::Char('q')), Action::Quit);
    }

    #[test]
    fn record_stats_caps_cpu_and_memory_ring_buffers() {
        let mut a = App::new();
        for i in 0..(HISTORY_LEN + 10) {
            a.record_stats(i as f32, (i * 2) as f32);
        }
        assert_eq!(a.cpu_history.len(), HISTORY_LEN);
        assert_eq!(a.mem_history.len(), HISTORY_LEN);
    }

    #[test]
    fn app_group_maps_macos_webkit_vscode_and_cursor_helpers() {
        assert_eq!(app_group("com.apple.WebKit.WebContent"), "Safari (WebKit)");
        assert_eq!(app_group("Code Helper (Renderer)"), "VS Code");
        assert_eq!(app_group("Cursor Helper (Plugin)"), "Cursor");
        assert_eq!(app_group("Google Chrome Helper (GPU)"), "Google Chrome");
    }

    #[test]
    fn smart_filter_matches_port_pid_folder_and_mapped_group() {
        let mut api = row(48213, "node", 20.0);
        api.ports = vec![3000];
        api.cwd = "~/work/acme-api".to_string();

        let mut safari = row(59100, "com.apple.WebKit.WebContent", 15.0);
        safari.cwd = "/".to_string();

        let mut a = app_with(vec![api, safari]);

        // Port query with leading colon
        a.filter = ":3000".to_string();
        a.rebuild(true);
        assert_eq!(a.display.len(), 1);
        assert_eq!(a.display[0].label, "node");

        // Bare colon lists all listening servers
        a.filter = ":".to_string();
        a.rebuild(true);
        assert_eq!(a.display.len(), 1);
        assert_eq!(a.display[0].label, "node");

        // Exact port without colon
        a.filter = "3000".to_string();
        a.rebuild(true);
        assert_eq!(a.display.len(), 1);

        // PID match
        a.filter = "59100".to_string();
        a.rebuild(true);
        assert_eq!(a.display.len(), 1);
        assert_eq!(a.display[0].label, "Safari (WebKit)");

        // Folder match
        a.filter = "acme-api".to_string();
        a.rebuild(true);
        assert_eq!(a.display.len(), 1);
        assert_eq!(a.display[0].label, "node");

        // Mapped group match
        a.filter = "safari".to_string();
        a.rebuild(true);
        assert_eq!(a.display.len(), 1);
        assert_eq!(a.display[0].label, "Safari (WebKit)");
    }

    #[test]
    fn inspector_opens_navigates_group_members_and_kills_selected_helper() {
        let mut a = app_with(vec![
            row(1001, "Google Chrome Helper (Renderer)", 40.0),
            row(1002, "Google Chrome Helper (GPU)", 10.0),
        ]);
        a.handle_key(KeyCode::Enter);
        assert!(a.show_inspector);
        assert_eq!(a.inspector_selected, 0);

        a.handle_key(KeyCode::Char('j'));
        assert_eq!(a.inspector_selected, 1);

        assert_eq!(
            a.handle_key(KeyCode::Char('x')),
            Action::Kill(
                vec![KillTarget {
                    pid: 1002,
                    name: "Google Chrome Helper (GPU)".to_string(),
                }],
                "Google Chrome Helper (GPU) (1002)".to_string(),
            )
        );
        assert!(
            a.show_inspector,
            "group inspector stays open for remaining members"
        );

        a.handle_key(KeyCode::Esc);
        assert!(!a.show_inspector);
    }

    #[test]
    fn set_rows_clamps_selection_when_list_shrinks() {
        let mut a = app_with(vec![row(1, "a", 9.0), row(2, "b", 8.0), row(3, "c", 7.0)]);
        a.selected = 2;
        a.set_rows(vec![row(1, "a", 9.0)]);
        assert_eq!(a.selected, 0);
    }

    #[test]
    fn refresh_keeps_order_and_reports_moves() {
        let mut a = app_with(vec![row(1001, "slack", 90.0), row(1002, "node", 10.0)]);
        a.set_rows(vec![row(1001, "slack", 3.0), row(1002, "node", 50.0)]);
        assert_eq!(a.display[0].label, "slack", "order kept after refresh");
        assert_eq!(a.display[0].moves, -1, "slack would move down one place");
        assert_eq!(a.display[1].moves, 1, "node would move up one place");
        a.handle_key(KeyCode::Char('c'));
        assert_eq!(a.display[0].label, "node", "c sorts again");
        assert!(a.display.iter().all(|d| d.moves == 0));
    }

    #[test]
    fn new_rows_go_to_the_bottom_until_sorted() {
        let mut a = app_with(vec![row(1001, "slack", 10.0)]);
        a.set_rows(vec![row(1001, "slack", 10.0), row(1003, "python", 99.0)]);
        assert_eq!(a.display[1].label, "python", "new row added at the bottom");
        assert!(!a.sorted_keys.contains(&a.display[1].key), "shown as new");
        a.handle_key(KeyCode::Char('c'));
        assert_eq!(a.display[0].label, "python");
        assert!(a.sorted_keys.contains(&a.display[0].key), "no longer new");
    }

    #[test]
    fn p_pins_the_row_on_top_and_unpins_it() {
        let mut a = app_with(vec![row(1001, "slack", 90.0), row(1002, "node", 10.0)]);
        a.selected = 1;
        a.handle_key(KeyCode::Char('p'));
        assert_eq!(a.display[0].label, "node", "pinned row moves to the top");
        assert_eq!(a.selected, 0, "cursor follows the pinned row");
        a.handle_key(KeyCode::Char('p'));
        assert!(a.pinned.is_empty());
    }

    #[test]
    fn shift_x_kills_heaviest_member_respecting_active_sort() {
        let mut r_cpu = rowm(1001, "Google Chrome Helper (Renderer)", 40.0, 1.0);
        r_cpu.mem_bytes = 100;
        let mut r_ram = rowm(1002, "Google Chrome Helper (GPU)", 1.0, 35.0);
        r_ram.mem_bytes = 9_000_000;
        let mut a = app_with(vec![r_cpu, r_ram]);
        assert_eq!(
            a.handle_key(KeyCode::Char('X')),
            Action::Kill(
                vec![KillTarget {
                    pid: 1001,
                    name: "Google Chrome Helper (Renderer)".to_string(),
                }],
                "Google Chrome (1001)".to_string(),
            )
        );
        a.handle_key(KeyCode::Char('m')); // switch to RAM sort
        assert_eq!(
            a.handle_key(KeyCode::Char('X')),
            Action::Kill(
                vec![KillTarget {
                    pid: 1002,
                    name: "Google Chrome Helper (GPU)".to_string(),
                }],
                "Google Chrome (1002)".to_string(),
            )
        );
    }

    #[test]
    fn ctrl_c_quits_everywhere_and_ctrl_x_does_not_kill() {
        let mut a = app_with(vec![row(8981, "python", 99.0)]);
        let ctrl_x = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);
        assert_eq!(a.handle_key_event(ctrl_x), Action::None);

        a.handle_key(KeyCode::Char('/'));
        a.handle_key(KeyCode::Char('p'));
        let ctrl_u = KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL);
        a.handle_key_event(ctrl_u);
        assert!(a.filter.is_empty(), "Ctrl+U clears filter input");

        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(a.handle_key_event(ctrl_c), Action::Quit);
    }

    #[test]
    fn alert_fires_once_after_sustained_high_cpu() {
        let mut a = App::new();
        for _ in 0..ALERT_SAMPLES - 1 {
            a.set_rows(vec![row(5000, "node", 95.0)]);
        }
        assert!(a.new_alerts.is_empty(), "not yet 30 seconds");
        a.set_rows(vec![row(5000, "node", 95.0)]);
        assert_eq!(a.new_alerts, vec!["node".to_string()]);
        assert!(a.is_alerted(&a.display[0].key));
        a.set_rows(vec![row(5000, "node", 95.0)]);
        assert_eq!(a.new_alerts.len(), 1, "no second alert while still hot");
        a.set_rows(vec![row(5000, "node", 5.0)]);
        assert!(
            !a.is_alerted(&a.display[0].key),
            "cleared after cooling down"
        );
    }

    #[test]
    fn question_mark_opens_help_and_any_key_closes_it() {
        let mut a = app_with(vec![row(1001, "node", 10.0)]);
        a.handle_key(KeyCode::Char('?'));
        assert!(a.show_help);
        assert_eq!(
            a.handle_key(KeyCode::Char('q')),
            Action::None,
            "q only closes help"
        );
        assert!(!a.show_help);
    }

    #[test]
    fn confirmed_kill_is_added_to_the_kill_log() {
        let mut a = app_with(vec![row(1001, "node", 10.0)]);
        a.register_kill(vec![1001], "node".to_string());
        a.set_rows(vec![]);
        assert_eq!(
            a.kill_log.back().map(|(_, label)| label.as_str()),
            Some("node")
        );
    }
}
