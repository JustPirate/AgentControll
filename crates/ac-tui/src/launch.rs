//! "Start Antigravity Session" form: account, working directory (terminal-style TAB completion),
//! execution mode, permission / access mode, and model.
//!
//! Directory listings and model discovery run on blocking worker threads; the
//! results are delivered through `App::launch_jobs` and applied on the next
//! tick, so the UI never waits on the filesystem or on `agy`.

use std::path::{Path, PathBuf};

use ac_core::{
    agy_launch::{resolve_dir_input, AgyExecutionMode, AgyLaunchOptions, AgyPermissionMode},
    types::Account,
};
use crossterm::event::{KeyCode, KeyEvent};

use crate::{
    app::{App, Modal},
    client::ApiClient,
};

pub const FIELD_ACCOUNT: usize = 0;
pub const FIELD_DIR: usize = 1;
pub const FIELD_EXEC_MODE: usize = 2;
pub const FIELD_PERM_MODE: usize = 3;
pub const FIELD_MODEL: usize = 4;
pub const FIELD_CONV_ID: usize = 5;
pub const FIELD_PRESET: usize = 6;
pub const FIELD_BUTTONS: usize = 7;
pub const FIELDS_COUNT: usize = 8;

/// Open completion popup for the working-directory field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirCompletion {
    /// Input text before the component being completed (e.g. `~/projects/`).
    pub parent: String,
    /// All child directories of `parent`, each with a trailing `/`.
    pub all: Vec<String>,
    pub selected: usize,
}

impl DirCompletion {
    /// Children matching the typed partial name (case-insensitive prefix).
    pub fn matches(&self, partial: &str) -> Vec<&str> {
        let p = partial.to_lowercase();
        self.all
            .iter()
            .map(String::as_str)
            .filter(|d| d.to_lowercase().starts_with(&p))
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartSessionForm {
    pub field: usize,
    /// Index into [`agy_accounts`]; `len()` selects "+ Add Antigravity Account".
    pub account_index: usize,
    pub dir_input: String,
    pub completion: Option<DirCompletion>,
    /// A directory listing for this parent is in flight.
    pub listing: Option<String>,
    pub dir_notice: Option<String>,
    pub exec_modes: Vec<AgyExecutionMode>,
    pub exec_mode_index: usize,
    pub perm_modes: Vec<AgyPermissionMode>,
    pub perm_mode_index: usize,
    /// 0 = agy default, otherwise index + 1 into the account's model list.
    pub model_index: usize,
    /// Optional conversation ID to resume.
    pub conversation_input: String,
    /// 0 = Start, 1 = Cancel.
    pub button: usize,
    /// Dangerous-mode confirmation is showing; value is the focused button (0 = Cancel, 1 = Continue).
    pub confirm_dangerous: Option<usize>,
    pub error: Option<String>,
    pub cwd: PathBuf,
    pub home: PathBuf,
    /// Selected preset index (0 = none, 1..=N = `app.presets[i-1]`).
    pub preset_index: usize,
    pub preset_name: Option<String>,
    pub preset_agent_type: String,
    pub preset_sandbox: Option<ac_core::sandbox::SandboxPolicy>,
    pub preset_task: Option<String>,
}

impl StartSessionForm {
    pub fn new(
        cwd: PathBuf,
        home: PathBuf,
        exec_modes: Vec<AgyExecutionMode>,
        perm_modes: Vec<AgyPermissionMode>,
    ) -> Self {
        let mut dir_input = abbreviate_home(&cwd, &home);
        if !dir_input.ends_with('/') {
            dir_input.push('/');
        }
        Self {
            field: FIELD_ACCOUNT,
            account_index: 0,
            dir_input,
            completion: None,
            listing: None,
            dir_notice: None,
            exec_modes: if exec_modes.is_empty() {
                vec![AgyExecutionMode::Default]
            } else {
                exec_modes
            },
            exec_mode_index: 0,
            perm_modes: if perm_modes.is_empty() {
                vec![AgyPermissionMode::Normal]
            } else {
                perm_modes
            },
            perm_mode_index: 0,
            model_index: 0,
            conversation_input: String::new(),
            button: 0,
            confirm_dangerous: None,
            error: None,
            cwd,
            home,
            preset_index: 0,
            preset_name: None,
            preset_agent_type: "agy".to_string(),
            preset_sandbox: None,
            preset_task: None,
        }
    }

    /// Apply a `SessionPreset` (or clear it when `None`) into the form fields.
    pub fn apply_preset(
        &mut self,
        app: &App,
        preset: Option<&ac_core::presets::SessionPreset>,
        preset_index: usize,
    ) {
        self.preset_index = preset_index;
        let prev_agent = self.preset_agent_type.clone();
        let Some(p) = preset else {
            self.preset_name = None;
            self.preset_agent_type = "agy".to_string();
            self.preset_sandbox = None;
            self.preset_task = None;
            self.model_index = 0;
            if !is_agy_agent(&prev_agent) || self.account_index >= agy_accounts(app).len() {
                self.account_index = 0;
            }
            self.error = None;
            return;
        };
        self.preset_name = Some(p.name.clone());
        self.preset_agent_type = p.agent_type.clone();
        self.preset_sandbox = p.sandbox.clone();
        // Store only the un-prepended default_task; ipc.rs prepends
        // `system_instructions` once when `preset` is passed.
        self.preset_task = p.default_task.clone();
        self.exec_mode_index = self
            .exec_modes
            .iter()
            .position(|m| *m == p.execution_mode)
            .unwrap_or(0);
        self.perm_mode_index = self
            .perm_modes
            .iter()
            .position(|m| *m == p.permission_mode)
            .unwrap_or(0);
        self.model_index = 0;
        if let Some(ref wd) = p.working_dir {
            let resolved = resolve_dir_input(wd, &self.cwd, &self.home);
            if resolved.is_dir() {
                self.dir_input = abbreviate_home(&resolved, &self.home);
                if !self.dir_input.ends_with('/') {
                    self.dir_input.push('/');
                }
            }
        }
        let compat = compatible_accounts(app, &p.agent_type);
        if let Some(ref acct_ref) = p.account {
            if let Some(idx) = compat
                .iter()
                .position(|a| a.label.eq_ignore_ascii_case(acct_ref) || a.id.0 == *acct_ref)
            {
                self.account_index = idx;
            } else {
                self.account_index = if is_agy_agent(&p.agent_type) {
                    0
                } else {
                    compat.len()
                };
            }
        } else if is_agy_agent(&p.agent_type) {
            if !is_agy_agent(&prev_agent) || self.account_index >= compat.len() {
                self.account_index = 0;
            }
        } else {
            self.account_index = compat.len();
        }
        self.error = None;
    }

    pub fn exec_mode(&self) -> AgyExecutionMode {
        self.exec_modes
            .get(self.exec_mode_index)
            .copied()
            .unwrap_or_default()
    }

    pub fn perm_mode(&self) -> AgyPermissionMode {
        self.perm_modes
            .get(self.perm_mode_index)
            .copied()
            .unwrap_or_default()
    }

    pub fn resolved_dir(&self) -> PathBuf {
        resolve_dir_input(&self.dir_input, &self.cwd, &self.home)
    }
}

/// Background results applied on tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobResult {
    Dirs {
        parent: String,
        from_tab: bool,
        result: Result<Vec<String>, String>,
    },
    Models {
        account_id: String,
        result: Result<Vec<(String, String)>, String>,
    },
}

pub fn is_agy_agent(agent_type: &str) -> bool {
    matches!(
        agent_type.trim().to_ascii_lowercase().as_str(),
        "agy" | "antigravity"
    )
}

pub fn is_claude_agent(agent_type: &str) -> bool {
    matches!(
        agent_type.trim().to_ascii_lowercase().as_str(),
        "claude" | "claude-code"
    )
}

pub fn is_shell_agent(agent_type: &str) -> bool {
    matches!(
        agent_type.trim().to_ascii_lowercase().as_str(),
        "shell" | "pty" | "generic-pty" | "bash" | "zsh"
    )
}

pub fn is_agy(a: &Account) -> bool {
    matches!(
        a.provider.trim().to_ascii_lowercase().as_str(),
        "agy" | "antigravity"
    )
}

pub fn is_account_compatible(agent_type: &str, account: &Account) -> bool {
    if is_agy_agent(agent_type) {
        is_agy(account)
    } else if is_claude_agent(agent_type) {
        ac_core::claude_auth::is_claude_provider(&account.provider)
    } else if is_shell_agent(agent_type) {
        false
    } else {
        let needle = agent_type.trim();
        account.provider.eq_ignore_ascii_case(needle)
            || account
                .agent_types
                .iter()
                .any(|t| t.eq_ignore_ascii_case(needle))
    }
}

pub fn agy_accounts(app: &App) -> Vec<&Account> {
    app.accounts.iter().filter(|a| is_agy(a)).collect()
}

pub fn compatible_accounts<'a>(app: &'a App, agent_type: &str) -> Vec<&'a Account> {
    app.accounts
        .iter()
        .filter(|a| is_account_compatible(agent_type, a))
        .collect()
}

pub fn abbreviate_home(p: &Path, home: &Path) -> String {
    match p.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => p.display().to_string(),
    }
}

/// Split directory input into (parent text, partial last component).
pub fn split_input(input: &str) -> (&str, &str) {
    if input == "~" {
        return ("~", "");
    }
    match input.rfind('/') {
        Some(i) => (&input[..=i], &input[i + 1..]),
        None => ("", input),
    }
}

/// Immediate child directories of `dir` (symlinks to directories included),
/// sorted case-insensitively with hidden directories after the others.
pub fn list_child_dirs(dir: &Path) -> Result<Vec<String>, String> {
    let entries = std::fs::read_dir(dir).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => format!("No such directory: {}", dir.display()),
        std::io::ErrorKind::PermissionDenied => format!("Permission denied: {}", dir.display()),
        _ => format!("Cannot open {}: {e}", dir.display()),
    })?;
    let mut out: Vec<String> = entries
        .flatten()
        .filter(|e| {
            e.file_type()
                .map(|t| t.is_dir() || (t.is_symlink() && e.path().is_dir()))
                .unwrap_or(false)
        })
        .filter_map(|e| e.file_name().to_str().map(|n| format!("{n}/")))
        .collect();
    out.sort_by_key(|n| (n.starts_with('.'), n.to_lowercase()));
    Ok(out)
}

pub fn longest_common_prefix(strings: &[&str]) -> String {
    if strings.is_empty() {
        return String::new();
    }
    let first = strings[0];
    let mut len = 0;
    'outer: for (i, c) in first.char_indices() {
        for s in &strings[1..] {
            if !s[i..].starts_with(c) {
                break 'outer;
            }
        }
        len = i + c.len_utf8();
    }
    first[..len].to_string()
}

fn spawn_job<F>(app: &App, f: F)
where
    F: FnOnce() -> JobResult + Send + 'static,
{
    let jobs = app.launch_jobs.clone();
    tokio::task::spawn_blocking(move || {
        let res = f();
        if let Ok(mut v) = jobs.lock() {
            v.push(res);
        }
    });
}

/// Fetch available models for `account` on a background thread unless already cached.
pub fn request_models(app: &mut App, account: &Account) {
    let aid = account.id.0.clone();
    if app.agy_models.contains_key(&aid) {
        return;
    }
    app.agy_models.insert(aid.clone(), None);
    let id = account.id.clone();
    let cred = account.credential_ref.clone();
    spawn_job(app, move || {
        let res =
            list_models(&id, &cred).map(|ms| ms.into_iter().map(|m| (m.id, m.name)).collect());
        JobResult::Models {
            account_id: aid,
            result: res,
        }
    });
}

fn list_models(
    account_id: &ac_core::types::Id,
    cred_ref: &str,
) -> Result<Vec<ac_core::agy_launch::AgyModel>, String> {
    ac_core::agy_launch::list_models(account_id, cred_ref, std::time::Duration::from_secs(6))
}

/// Model choices for the selected account: `(model id, label)`, first = agent default.
pub fn model_options(
    app: &App,
    form: &StartSessionForm,
) -> (Vec<(Option<String>, String)>, Option<String>) {
    if !is_agy_agent(&form.preset_agent_type) {
        return (vec![(None, "Default (agent setting)".to_string())], None);
    }
    let mut opts = vec![(None, "Default (agy setting)".to_string())];
    let status = match compatible_accounts(app, &form.preset_agent_type)
        .get(form.account_index)
        .and_then(|a| app.agy_models.get(&a.id.0))
    {
        Some(None) => Some("loading models…".to_string()),
        Some(Some(Err(e))) => Some(format!("model list unavailable: {e}")),
        Some(Some(Ok(models))) => {
            opts.extend(
                models
                    .iter()
                    .map(|(id, name)| (Some(id.clone()), name.clone())),
            );
            None
        }
        None => None,
    };
    (opts, status)
}

fn build_start_session_form(app: &App) -> StartSessionForm {
    let home = ac_core::platform::paths::home_dir();
    let cwd = std::env::current_dir().unwrap_or_else(|_| home.clone());
    let mut form = StartSessionForm::new(
        cwd,
        home,
        ac_core::agy_launch::supported_execution_modes(),
        ac_core::agy_launch::supported_permission_modes(),
    );

    // Always use the currently selected account from the UI
    // The persisted default_account is only used as a fallback if no account is selected
    let selected_id = app.accounts.get(app.selected_account).map(|a| a.id.clone());
    form.account_index = if let Some(sid) = selected_id {
        agy_accounts(app)
            .iter()
            .position(|a| a.id == sid)
            .unwrap_or(0)
    } else if let Some(ref default_acc) = app.user_settings.default_account {
        // Fallback to persisted default if no account is selected
        agy_accounts(app)
            .iter()
            .position(|a| &a.label == default_acc || &a.id.0 == default_acc)
            .unwrap_or(0)
    } else {
        0
    };

    // Apply persisted default working directory if valid
    if let Some(ref default_dir) = app.user_settings.default_working_dir {
        if !default_dir.is_empty() {
            let resolved = resolve_dir_input(default_dir, &form.cwd, &form.home);
            if resolved.is_dir() {
                form.dir_input = abbreviate_home(&resolved, &form.home);
                if !form.dir_input.ends_with('/') {
                    form.dir_input.push('/');
                }
            }
        }
    }

    // Apply persisted default execution mode
    form.exec_mode_index = form
        .exec_modes
        .iter()
        .position(|m| *m == app.user_settings.default_execution_mode)
        .unwrap_or(0);

    // Apply persisted default permission mode
    form.perm_mode_index = form
        .perm_modes
        .iter()
        .position(|m| *m == app.user_settings.default_permission_mode)
        .unwrap_or(0);

    form
}

/// Open the start-session form pre-selected for `agent_type` (`"agy"`, `"claude"`, `"pty"`, etc.).
pub fn open_start_session_with_agent(app: &mut App, agent_type: &str) {
    let mut form = build_start_session_form(app);
    form.preset_agent_type = agent_type.to_string();
    let compat = compatible_accounts(app, agent_type);
    let selected_id = app.accounts.get(app.selected_account).map(|a| a.id.clone());
    form.account_index = if let Some(sid) = selected_id {
        compat
            .iter()
            .position(|a| a.id == sid)
            .or_else(|| {
                app.user_settings.default_account.as_ref().and_then(|def| {
                    compat
                        .iter()
                        .position(|a| &a.label == def || &a.id.0 == def)
                })
            })
            .unwrap_or(0)
    } else if let Some(ref default_acc) = app.user_settings.default_account {
        compat
            .iter()
            .position(|a| &a.label == default_acc || &a.id.0 == default_acc)
            .unwrap_or(0)
    } else {
        0
    };
    open_form(app, Box::new(form));
}

/// Open the start-session form with an optional preset applied, regardless of
/// which account is currently selected in the Accounts tab.
pub fn open_start_session_with_preset(
    app: &mut App,
    preset: Option<&ac_core::presets::SessionPreset>,
    preset_index: usize,
) {
    let mut form = build_start_session_form(app);
    form.apply_preset(app, preset, preset_index);
    open_form(app, Box::new(form));
}

/// Open the start-session form. Accounts of other providers keep the
/// existing generic launcher.
pub fn open_new_session(app: &mut App) {
    if app
        .accounts
        .get(app.selected_account)
        .is_some_and(|a| !is_agy(a))
    {
        app.active_modal = Some(Modal::NewSession {
            account_index: app.selected_account,
            session_name: String::new(),
            active_field: 0,
        });
        return;
    }
    let form = build_start_session_form(app);
    open_form(app, Box::new(form));
}

/// Show the form (again), refreshing the model list for its account.
pub fn open_form(app: &mut App, form: Box<StartSessionForm>) {
    if is_agy_agent(&form.preset_agent_type) {
        if let Some(a) = compatible_accounts(app, &form.preset_agent_type)
            .get(form.account_index)
            .map(|a| (*a).clone())
        {
            request_models(app, &a);
        }
    }
    app.active_modal = Some(Modal::StartSession(form));
}

fn cycle(i: usize, n: usize, forward: bool) -> usize {
    if n == 0 {
        0
    } else if forward {
        (i + 1) % n
    } else {
        (i + n - 1) % n
    }
}

/// Request a listing of the directory the input's last component lives in.
fn request_listing(app: &App, form: &mut StartSessionForm, from_tab: bool) {
    let parent = split_input(&form.dir_input).0.to_string();
    if form.listing.as_deref() == Some(parent.as_str()) {
        return;
    }
    form.listing = Some(parent.clone());
    let dir = resolve_dir_input(
        if parent.is_empty() { "." } else { &parent },
        &form.cwd,
        &form.home,
    );
    spawn_job(app, move || JobResult::Dirs {
        result: list_child_dirs(&dir),
        parent,
        from_tab,
    });
}

/// Re-filter (or re-list) after the directory input was edited.
fn after_dir_edit(app: &App, form: &mut StartSessionForm) {
    form.dir_notice = None;
    form.error = None;
    let parent = split_input(&form.dir_input).0.to_string();
    match &mut form.completion {
        Some(c) if c.parent == parent => c.selected = 0,
        Some(_) => request_listing(app, form, false),
        None => {}
    }
}

fn apply_completion(form: &mut StartSessionForm, name: &str) {
    let parent = split_input(&form.dir_input).0.to_string();
    let parent = if parent == "~" {
        "~/".to_string()
    } else {
        parent
    };
    form.dir_input = format!("{parent}{name}");
    form.completion = None;
}

/// Apply finished background work. Called on every tick.
pub fn poll_jobs(app: &mut App) {
    let jobs: Vec<JobResult> = app
        .launch_jobs
        .lock()
        .map(|mut v| v.drain(..).collect())
        .unwrap_or_default();
    for job in jobs {
        match job {
            JobResult::Models { account_id, result } => {
                app.agy_models.insert(account_id, Some(result));
            }
            JobResult::Dirs {
                parent,
                from_tab,
                result,
            } => {
                let Some(Modal::StartSession(form)) = app.active_modal.as_mut() else {
                    continue;
                };
                if form.listing.as_deref() == Some(parent.as_str()) {
                    form.listing = None;
                }
                let (cur_parent, partial) = split_input(&form.dir_input);
                if cur_parent != parent {
                    continue; // stale: the user has moved on
                }
                let partial = partial.to_string();
                match result {
                    Err(e) => {
                        form.dir_notice = Some(e);
                        form.completion = None;
                    }
                    Ok(all) => {
                        let c = DirCompletion {
                            parent,
                            all,
                            selected: 0,
                        };
                        let matches: Vec<String> = c
                            .matches(&partial)
                            .into_iter()
                            .map(str::to_string)
                            .collect();
                        if from_tab && matches.len() == 1 {
                            apply_completion(form, &matches[0]);
                        } else if from_tab && matches.is_empty() {
                            form.dir_notice = Some(if partial.is_empty() {
                                "No subdirectories".into()
                            } else {
                                "No matching directories".into()
                            });
                            form.completion = None;
                        } else {
                            let refs: Vec<&str> = matches.iter().map(String::as_str).collect();
                            let lcp = longest_common_prefix(&refs);
                            if from_tab && lcp.len() > partial.len() {
                                let p = form.dir_input.len() - partial.len();
                                form.dir_input.replace_range(p.., &lcp);
                            }
                            form.completion = Some(c);
                        }
                    }
                }
            }
        }
    }
}

/// Validate the working directory, returning its absolute path.
fn validate_dir(form: &StartSessionForm) -> Result<PathBuf, String> {
    let p = form.resolved_dir();
    if !p.is_dir() {
        return Err(format!("Working directory does not exist: {}", p.display()));
    }
    std::fs::read_dir(&p)
        .map_err(|_| format!("Working directory is not accessible: {}", p.display()))?;
    Ok(p)
}

/// Handle a key for the start-session form (which has been taken out of `app`).
pub async fn handle_key(
    app: &mut App,
    client: &ApiClient,
    mut form: Box<StartSessionForm>,
    key: KeyEvent,
) {
    // Dangerous-mode confirmation: Cancel is focused by default (0 = Cancel, 1 = Continue).
    if let Some(btn) = form.confirm_dangerous {
        match key.code {
            KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab => {
                form.confirm_dangerous = Some(1 - btn)
            }
            KeyCode::Enter if btn == 1 => return launch(app, client, form).await,
            KeyCode::Enter | KeyCode::Esc => form.confirm_dangerous = None,
            _ => {}
        }
        app.active_modal = Some(Modal::StartSession(form));
        return;
    }

    // Completion popup navigation.
    if form.field == FIELD_DIR {
        if let Some(c) = form.completion.as_mut() {
            let n = c.matches(split_input(&form.dir_input).1).len();
            match key.code {
                KeyCode::Down | KeyCode::Tab => {
                    c.selected = cycle(c.selected, n, true);
                    app.active_modal = Some(Modal::StartSession(form));
                    return;
                }
                KeyCode::Up | KeyCode::BackTab => {
                    c.selected = cycle(c.selected, n, false);
                    app.active_modal = Some(Modal::StartSession(form));
                    return;
                }
                KeyCode::Enter => {
                    let pick = c
                        .matches(split_input(&form.dir_input).1)
                        .get(c.selected)
                        .map(|s| s.to_string());
                    match pick {
                        Some(name) => apply_completion(&mut form, &name),
                        None => form.completion = None,
                    }
                    app.active_modal = Some(Modal::StartSession(form));
                    return;
                }
                KeyCode::Esc => {
                    form.completion = None;
                    app.active_modal = Some(Modal::StartSession(form));
                    return;
                }
                _ => {}
            }
        }
    }

    let n_accounts = compatible_accounts(app, &form.preset_agent_type).len();
    let (models, _) = model_options(app, &form);
    if key
        .modifiers
        .contains(crossterm::event::KeyModifiers::CONTROL)
    {
        if matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C')) {
            app.active_modal = None;
            return;
        }
        if matches!(key.code, KeyCode::Char('v') | KeyCode::Char('V')) {
            if let Some(text) = crate::clipboard::paste() {
                handle_paste(app, form, &text);
                return;
            }
        }
    }
    match key.code {
        KeyCode::Esc => {
            app.active_modal = None;
            return;
        }
        KeyCode::Up | KeyCode::BackTab => form.field = cycle(form.field, FIELDS_COUNT, false),
        KeyCode::Down => form.field = cycle(form.field, FIELDS_COUNT, true),
        KeyCode::Tab if form.field == FIELD_DIR => {
            form.dir_notice = None;
            request_listing(app, &mut form, true);
        }
        KeyCode::Tab => form.field = cycle(form.field, FIELDS_COUNT, true),
        KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
            if form.field != FIELD_DIR && form.field != FIELD_CONV_ID =>
        {
            let fwd = key.code != KeyCode::Left;
            match form.field {
                FIELD_ACCOUNT => {
                    form.account_index = cycle(form.account_index, n_accounts + 1, fwd);
                    form.model_index = 0;
                    form.error = None;
                    if is_agy_agent(&form.preset_agent_type) {
                        if let Some(a) = compatible_accounts(app, &form.preset_agent_type)
                            .get(form.account_index)
                            .map(|a| (*a).clone())
                        {
                            request_models(app, &a);
                        }
                    }
                }
                FIELD_EXEC_MODE => {
                    form.exec_mode_index = cycle(form.exec_mode_index, form.exec_modes.len(), fwd)
                }
                FIELD_PERM_MODE => {
                    form.perm_mode_index = cycle(form.perm_mode_index, form.perm_modes.len(), fwd)
                }
                FIELD_MODEL => form.model_index = cycle(form.model_index, models.len(), fwd),
                FIELD_PRESET => {
                    let n_presets = app.presets.len();
                    let next = cycle(form.preset_index, n_presets + 1, fwd);
                    let picked = if next == 0 {
                        None
                    } else {
                        app.presets.get(next - 1).cloned()
                    };
                    form.apply_preset(app, picked.as_ref(), next);
                    if is_agy_agent(&form.preset_agent_type) {
                        if let Some(a) = compatible_accounts(app, &form.preset_agent_type)
                            .get(form.account_index)
                            .map(|a| (*a).clone())
                        {
                            request_models(app, &a);
                        }
                    }
                }
                FIELD_BUTTONS => form.button = 1 - form.button,
                _ => {}
            }
        }
        KeyCode::Backspace if form.field == FIELD_DIR => {
            form.dir_input.pop();
            after_dir_edit(app, &mut form);
        }
        KeyCode::Backspace if form.field == FIELD_CONV_ID => {
            form.conversation_input.pop();
            form.error = None;
        }
        KeyCode::Delete if form.field == FIELD_DIR => {
            form.dir_input.pop();
            after_dir_edit(app, &mut form);
        }
        KeyCode::Delete if form.field == FIELD_CONV_ID => {
            form.conversation_input.pop();
            form.error = None;
        }
        KeyCode::Char(c) if form.field == FIELD_DIR => {
            form.dir_input.push(c);
            after_dir_edit(app, &mut form);
        }
        KeyCode::Char(c) if form.field == FIELD_CONV_ID => {
            form.conversation_input.push(c);
            form.error = None;
        }
        KeyCode::Enter => match form.field {
            FIELD_ACCOUNT
                if is_agy_agent(&form.preset_agent_type) && form.account_index >= n_accounts =>
            {
                app.resume_start_session = Some(form);
                crate::event::open_agy_add_account(app);
                return;
            }
            FIELD_DIR => match validate_dir(&form) {
                Ok(p) => {
                    form.dir_input = abbreviate_home(&p, &form.home);
                    form.field = FIELD_EXEC_MODE;
                }
                Err(e) => form.dir_notice = Some(e),
            },
            FIELD_BUTTONS if form.button == 1 => {
                app.active_modal = None;
                return;
            }
            _ => return try_start(app, client, form).await,
        },
        _ => {}
    }
    app.active_modal = Some(Modal::StartSession(form));
}

fn validate_conversation_id(form: &StartSessionForm) -> Result<(), String> {
    let conv = form.conversation_input.trim();
    if !conv.is_empty() && !ac_core::agy_launch::is_valid_conversation_id(conv) {
        return Err(format!("Invalid conversation ID: {conv}"));
    }
    Ok(())
}

async fn try_start(app: &mut App, client: &ApiClient, mut form: Box<StartSessionForm>) {
    let n_accounts = compatible_accounts(app, &form.preset_agent_type).len();
    form.error = if is_agy_agent(&form.preset_agent_type) && form.account_index >= n_accounts {
        Some("Select an Antigravity account (or add one first).".into())
    } else if let Err(e) = validate_dir(&form) {
        Some(e)
    } else {
        validate_conversation_id(&form).err()
    };
    if form.error.is_none() && form.perm_mode().is_dangerous() {
        form.confirm_dangerous = Some(0); // Default to Cancel (0)
    }
    if form.error.is_some() || form.confirm_dangerous.is_some() {
        app.active_modal = Some(Modal::StartSession(form));
        return;
    }
    launch(app, client, form).await
}

/// Final launch options for the form (directory already validated).
pub fn launch_options(app: &App, form: &StartSessionForm) -> Result<AgyLaunchOptions, String> {
    let dir = validate_dir(form)?;
    let (models, _) = model_options(app, form);
    let (initial_cols, initial_rows) = match crossterm::terminal::size() {
        Ok((cols, rows)) => (Some(cols.max(1)), Some(rows.saturating_sub(2).max(1))),
        Err(_) => (None, None),
    };
    let trimmed_conv = form.conversation_input.trim();
    let conversation_id = if trimmed_conv.is_empty() {
        None
    } else {
        if !ac_core::agy_launch::is_valid_conversation_id(trimmed_conv) {
            return Err(format!("Invalid conversation ID: {trimmed_conv}"));
        }
        Some(trimmed_conv.to_string())
    };
    Ok(AgyLaunchOptions {
        execution_mode: form.exec_mode(),
        permission_mode: form.perm_mode(),
        sandbox: false,
        model: models.get(form.model_index).and_then(|(id, _)| id.clone()),
        working_dir: Some(dir.display().to_string()),
        conversation_id,
        source_account_id: None,
        sandbox_policy: form.preset_sandbox.clone(),
        initial_rows,
        initial_cols,
    })
}

async fn launch(app: &mut App, client: &ApiClient, mut form: Box<StartSessionForm>) {
    let account = compatible_accounts(app, &form.preset_agent_type)
        .get(form.account_index)
        .map(|a| a.id.clone());
    if is_agy_agent(&form.preset_agent_type) && account.is_none() {
        form.confirm_dangerous = None;
        form.error = Some("The selected account or directory is no longer valid.".into());
        app.active_modal = Some(Modal::StartSession(form));
        return;
    }
    let Ok(opts) = launch_options(app, &form) else {
        form.confirm_dangerous = None;
        form.error = Some("The selected account or directory is no longer valid.".into());
        app.active_modal = Some(Modal::StartSession(form));
        return;
    };
    let preset_name = form.preset_name.clone();
    let agent_type = form.preset_agent_type.clone();
    app.active_modal = None;
    if let Some(ref pname) = preset_name {
        let task_desc = form.preset_task.clone().unwrap_or_default();
        crate::event::launch_session_with_preset_and_open(
            app,
            client,
            &task_desc,
            Some(&agent_type),
            account.as_ref(),
            Some(&opts),
            Some(pname.as_str()),
        )
        .await;
    } else {
        let task_desc = form
            .preset_task
            .clone()
            .unwrap_or_else(|| "[interactive] session".to_string());
        crate::event::launch_session_and_open(
            app,
            client,
            &task_desc,
            &agent_type,
            account.as_ref(),
            Some(&opts),
        )
        .await;
    }
}

/// Handle paste into the start-session form.
pub fn handle_paste(app: &mut App, mut form: Box<StartSessionForm>, text: &str) {
    if form.field == FIELD_DIR {
        let cleaned: String = text.chars().filter(|c| *c != '\r' && *c != '\n').collect();
        form.dir_input.push_str(&cleaned);
        after_dir_edit(app, &mut form);
    } else if form.field == FIELD_CONV_ID {
        let cleaned: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        form.conversation_input.push_str(&cleaned);
        form.error = None;
    }
    app.active_modal = Some(Modal::StartSession(form));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn preset_field_cycles_and_applies_settings() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new();
        app.accounts.push(Account::new(
            "Work AGY".into(),
            "agy".into(),
            vec!["agy".into()],
            "ref:agy:1".into(),
            2,
            vec![],
        ));
        let mut custom = ac_core::presets::SessionPreset::new("custom-plan");
        custom.agent_type = "agy".into();
        custom.account = Some("Work AGY".into());
        custom.working_dir = Some(dir.path().to_string_lossy().into_owned());
        custom.execution_mode = AgyExecutionMode::Plan;
        custom.permission_mode = AgyPermissionMode::Normal;
        custom.sandbox = Some(ac_core::sandbox::SandboxPolicy {
            enabled: true,
            ..Default::default()
        });
        custom.system_instructions = Some("Be concise.".into());
        custom.default_task = Some("Plan refactor".into());
        app.presets = vec![custom];

        let mut form = StartSessionForm::new(
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
            AgyExecutionMode::ALL.to_vec(),
            AgyPermissionMode::ALL.to_vec(),
        );
        form.field = FIELD_PRESET;
        let client = ApiClient::new(dir.path().join("unused.sock"));
        handle_key(
            &mut app,
            &client,
            Box::new(form),
            KeyEvent::new(KeyCode::Right, crossterm::event::KeyModifiers::NONE),
        )
        .await;

        let Some(Modal::StartSession(ref updated)) = app.active_modal else {
            panic!("expected StartSession modal");
        };
        assert_eq!(updated.preset_name.as_deref(), Some("custom-plan"));
        assert_eq!(updated.exec_mode(), AgyExecutionMode::Plan);
        assert!(updated.preset_sandbox.as_ref().unwrap().enabled);
        assert_eq!(updated.preset_task.as_deref(), Some("Plan refactor"));
        let opts = launch_options(&app, updated).unwrap();
        assert!(opts.sandbox_policy.as_ref().unwrap().enabled);
    }
}
