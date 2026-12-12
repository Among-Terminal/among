//! The application window: sidebar, pane area, key routing, and actions.
//!
//! The model lives in [`crate::tree`] and [`crate::workspace`]; this module
//! projects it into widgets. Widgets are rebuilt from the tree whenever it
//! changes, which keeps the tree the single source of truth for layout, while
//! pane widgets are reused across rebuilds so their terminals — and the
//! processes behind them — survive.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use vte::prelude::*;

use crate::pane::{Pane, PaneDrag, PaneSignals};
use crate::plugin::host::PluginHost;
#[cfg(test)]
use crate::plugin::host::PluginSpec;
use crate::plugin::{Context, EventKind, TerminalInfo};
use crate::prefs;
use crate::shortcuts::{self, Action, Bindings, Cycle, Direction, RESIZE_STEP};
use crate::size::CellSize;
use crate::slots::{self, Scope, SlotStore};
use crate::tree::{Node, Orientation, PaneId};
use crate::workspace::{PaneAllocator, Workspace, WorkspaceSet};

mod bell;
mod notification_ui;

/// How often the main loop pumps plugins and re-derives pane sizes.
///
/// A single shared tick keeps GTK out of the hot path: plugin pipes are drained
/// without blocking and sizes are recomputed from allocations rather than from
/// accumulated deltas.
const TICK_MS: u32 = 50;

/// How often workspace sidebar summaries are re-collected.
const SUMMARY_REFRESH_MS: u64 = 3_000;

/// Characters a slot shows before eliding.
const SLOT_MAX_CHARS: usize = 120;

/// The application's model state.
pub struct AppState {
    pub workspaces: WorkspaceSet,
    pub panes: std::collections::BTreeMap<PaneId, Pane>,
    bells: Option<Rc<bell::Backend>>,
    #[cfg(test)]
    desktop_text_builds: Cell<usize>,
    /// Exit status of every process that has finished, per pane.
    ///
    /// Recorded rather than inferred, because a process that exited while its
    /// workspace was not displayed must still be reported as finished.
    pub exited: std::collections::HashMap<PaneId, i32>,
    /// Whether the sidebar is showing the narrow strip rather than the list.
    pub sidebar_collapsed: bool,
    /// Desired expanded width, not the allocation constrained by this window.
    sidebar_width: Option<f64>,
    /// A summary of what the sidebar last showed.
    ///
    /// Plugin updates arrive on a timer and mostly change nothing the sidebar
    /// displays. Rebuilding anyway would recreate the rows, which takes an
    /// in-progress rename away and interrupts a double-click.
    pub sidebar_signature: String,
    /// What the sidebar's rows were built from, without names or the active
    /// marker.
    ///
    /// A rename ends by putting a name back in place and moving the marker on the
    /// rows that already exist, so neither is a reason to build the rows again;
    /// anything else the rows show is. Compared when a rename ends, to tell
    /// whether the rows still match the model.
    pub sidebar_shape: String,
    /// The workspace whose name is being edited, while a rename is in progress.
    ///
    /// Plugin updates rebuild the sidebar on a timer, which would destroy the
    /// entry being edited; the rebuild is held off until the rename ends.
    pub renaming: Option<usize>,
    /// Set once the user has confirmed they mean to exit, so the confirmation
    /// is asked for once rather than every time the window is closed.
    pub exiting: bool,
    /// Recorded terminal and plugin notices, independent of their presentation.
    pub notices_recorded: u32,
    /// How many times any shortcut has fired.
    pub shortcuts_fired: u32,
    /// How many shortcuts the window's controller actually holds.
    pub shortcuts_installed: u32,
    pub last_notice: Option<String>,
    pub store: SlotStore,
    pub plugins: PluginHost,
    pub bindings: Bindings,
    settings: crate::settings::PreferencesStorage,
    settings_status: gtk::StringList,
    terminal_source: crate::terminal_appearance::SourceSnapshot,
    terminal_stored: crate::terminal_appearance::StoredAppearance,
    terminal_appearance: crate::terminal_appearance::ResolvedAppearance,
    allocator: PaneAllocator,
    session_ready: bool,
    session_writer: Option<crate::session::Writer>,
    session_saved: Option<crate::session::Snapshot>,
    session_submitted: Option<crate::session::Snapshot>,
    session_problem: String,
    session_restore_warnings: Vec<String>,
    session_closing: bool,
    layout_generation: u64,
    workspace_order_revision: u64,
    workspace_order: Vec<u64>,
    workspace_drag: Option<WorkspaceDrag>,
    pane_drag: Option<PaneDragState>,
}

#[derive(Clone, Debug, glib::Boxed)]
#[boxed_type(name = "AmongWorkspaceDrag")]
struct WorkspaceDrag {
    token: String,
    revision: u64,
    source: usize,
    reference: u64,
    active: u64,
    collapsed: bool,
    target: Option<usize>,
    pointer: Option<(f64, f64)>,
}

impl WorkspaceDrag {
    fn accepts(&self, payload: &Self) -> bool {
        self.token == payload.token
            && self.reference == payload.reference
            && self.revision == payload.revision
    }

    fn new(set: &WorkspaceSet, revision: u64, source: usize, collapsed: bool) -> Option<Self> {
        Some(Self {
            token: glib::uuid_string_random().to_string(),
            revision,
            source,
            reference: set.workspaces().get(source)?.reference,
            active: set.active().reference,
            collapsed,
            target: None,
            pointer: None,
        })
    }

    fn valid(&self, set: &WorkspaceSet, revision: u64, collapsed: bool) -> bool {
        self.revision == revision
            && self.collapsed == collapsed
            && self.active == set.active().reference
            && set
                .workspaces()
                .get(self.source)
                .is_some_and(|workspace| workspace.reference == self.reference)
    }
}

/// A pane-header drag that this window is currently carrying.
///
/// A payload alone is not enough to accept a drop: a drag can be cancelled, its
/// source can close, or the sidebar can change underneath it. The transaction
/// ties the payload to the workspace it came from and to the sidebar state the
/// user started from.
#[derive(Clone, Debug)]
struct PaneDragState {
    pane: PaneId,
    source: u64,
    revision: u64,
    collapsed: bool,
    /// Workspace reference currently under the pointer, if any.
    target: Option<u64>,
}

/// Whether a pane drag may start at all.
///
/// Kept separate from the model so the interaction guards are testable without
/// a window: a rename owns the sidebar, and a closing session must not carry a
/// half-live gesture into teardown.
fn pane_drag_allowed(ready: bool, closing: bool, exiting: bool, renaming: bool) -> bool {
    ready && !closing && !exiting && !renaming
}

impl PaneDragState {
    fn new(set: &WorkspaceSet, revision: u64, pane: PaneId, collapsed: bool) -> Option<Self> {
        let source = set
            .workspaces()
            .iter()
            .find(|workspace| workspace.panes().contains(&pane))?
            .reference;
        Some(Self {
            pane,
            source,
            revision,
            collapsed,
            target: None,
        })
    }

    fn accepts(&self, payload: &PaneDrag) -> bool {
        self.pane.0 == payload.pane
    }

    /// Whether the gesture still describes a pane that can be moved.
    ///
    /// A pane whose process has exited stays in the model until its deferred
    /// close runs. Moving it in that window would activate the target and could
    /// remove the source workspace only for the close to take the pane away
    /// again, so such a pane is no longer a valid source.
    fn valid(
        &self,
        set: &WorkspaceSet,
        revision: u64,
        collapsed: bool,
        exited: &std::collections::HashMap<PaneId, i32>,
    ) -> bool {
        self.revision == revision
            && self.collapsed == collapsed
            && !exited.contains_key(&self.pane)
            && set.workspaces().iter().any(|workspace| {
                workspace.reference == self.source && workspace.panes().contains(&self.pane)
            })
    }
}

fn workspace_target_is_current(
    set: &WorkspaceSet,
    index: usize,
    reference: u64,
    opened: u64,
    current: u64,
) -> bool {
    opened == current
        && set
            .workspaces()
            .get(index)
            .is_some_and(|workspace| workspace.reference == reference)
}

impl AppState {
    fn new(admission: crate::plugin::host::Admission) -> Self {
        // The first pane's id comes from the same allocator as every later one,
        // so a split can never mint an id that is already in use.
        let allocator = PaneAllocator::after(PaneId(1));
        let first = PaneId(1);
        let terminal_source = crate::terminal_appearance_source::fallback_snapshot();
        let terminal_stored = crate::terminal_appearance::StoredAppearance::default();
        let terminal_appearance =
            crate::terminal_appearance::resolve(terminal_stored, &terminal_source);
        Self {
            workspaces: WorkspaceSet::new(Workspace::new("project".into(), first, 0)),
            panes: std::collections::BTreeMap::new(),
            bells: None,
            #[cfg(test)]
            desktop_text_builds: Cell::new(0),
            exited: std::collections::HashMap::new(),
            sidebar_collapsed: false,
            sidebar_width: None,
            sidebar_signature: String::new(),
            sidebar_shape: String::new(),
            renaming: None,
            exiting: false,
            notices_recorded: 0,
            shortcuts_fired: 0,
            shortcuts_installed: 0,
            last_notice: None,
            store: SlotStore::new(),
            plugins: PluginHost::with_admission(admission),
            bindings: Bindings::defaults(),
            settings: crate::settings::PreferencesStorage::new(crate::settings::directory()),
            settings_status: gtk::StringList::new(&[""]),
            terminal_source,
            terminal_stored,
            terminal_appearance,
            allocator,
            session_ready: false,
            session_writer: None,
            session_saved: None,
            session_submitted: None,
            session_problem: String::new(),
            session_restore_warnings: Vec::new(),
            session_closing: false,
            layout_generation: 0,
            workspace_order_revision: 0,
            workspace_order: vec![1],
            workspace_drag: None,
            pane_drag: None,
        }
    }

    fn allocate(&mut self) -> Option<PaneId> {
        self.allocator.try_next()
    }

    fn storage_status(&self) -> String {
        let mut messages = vec![self.settings.status()];
        if !self.session_problem.is_empty() {
            messages.push(format!("Session: {}", self.session_problem));
        }
        messages.extend(self.session_restore_warnings.iter().cloned());
        messages
            .into_iter()
            .filter(|message| !message.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The pane widget for an id, if it has been created.
    pub fn pane(&self, id: PaneId) -> Option<&Pane> {
        self.panes.get(&id)
    }
}

/// Apply `AMONG_ENABLE` / `AMONG_DISABLE` so plugin switching is reachable
/// and observable without a settings window.
///
/// Disabling stops the process, and the store drops the plugin's content with it.
fn apply_env_plugin_switches(state: &Rc<RefCell<AppState>>) {
    if let Ok(list) = std::env::var("AMONG_DISABLE") {
        for name in list.split(',').map(str::trim).filter(|n| !n.is_empty()) {
            state.borrow_mut().plugins.disable(name);
            state.borrow_mut().store.remove_source(name);
            eprintln!("among: disabled plugin `{name}`");
        }
    }
    if let Ok(list) = std::env::var("AMONG_ENABLE") {
        for name in list.split(',').map(str::trim).filter(|n| !n.is_empty()) {
            state.borrow_mut().plugins.enable(name);
            eprintln!("among: enabled plugin `{name}`");
        }
    }
}

/// Apply `AMONG_REBIND="action=accel,action=accel"` before the window appears.
///
/// Reading bindings from the environment keeps a rebind testable without a
/// settings UI; a live process picks the change up because the shortcut
/// controller is built from the registry after this runs.
fn apply_env_rebindings(bindings: &mut Bindings) {
    let Ok(spec) = std::env::var("AMONG_REBIND") else {
        return;
    };
    for pair in spec.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let Some((action_name, accel)) = pair.split_once('=') else {
            eprintln!("among: AMONG_REBIND entry `{pair}` is not action=accel");
            continue;
        };
        match shortcuts::parse_action(action_name.trim()) {
            Some(action) if shortcuts::accel_is_valid(accel.trim()) => {
                bindings.rebind(action, accel.trim());
            }
            Some(_) => eprintln!("among: `{accel}` is not a usable accelerator"),
            None => eprintln!("among: unknown action `{action_name}` in AMONG_REBIND"),
        }
    }
}

/// A horizontal strip that hosts plugin content, hidden while empty.
fn slot_area(class: &str) -> gtk::Box {
    let box_ = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    box_.add_css_class(class);
    box_.set_visible(false);
    box_
}

/// Every pane with the index of the workspace that now contains it.
///
/// Derived from the model on each request rather than cached in a pane widget,
/// so a pane moved between workspaces is reported under its destination without
/// restarting the plugin that observes it.
fn workspace_pane_indices(set: &WorkspaceSet) -> Vec<(PaneId, usize)> {
    set.workspaces()
        .iter()
        .enumerate()
        .flat_map(|(index, workspace)| workspace.panes().into_iter().map(move |pane| (pane, index)))
        .collect()
}

/// The terminal list handed to plugins on every request.
fn plugin_context(state: &AppState) -> Context {
    let terminals = workspace_pane_indices(&state.workspaces)
        .into_iter()
        .map(|(pane, workspace)| TerminalInfo {
            pane: pane.0,
            workspace,
            cwd: state.pane(pane).and_then(|p| p.cwd()),
            title: state.pane(pane).and_then(|pane| pane.title()),
            running: !state.exited.contains_key(&pane),
        })
        .collect();
    Context {
        active_workspace: state.workspaces.active_index(),
        workspace_count: state.workspaces.len(),
        terminals,
        focused_pane: Some(state.workspaces.active().focused.0),
    }
}

/// Resolve only a notification that is ready to be sent, using its terminal's
/// current metadata. A weak reference lets a closed window release its state.
fn desktop_text_resolver(
    state: &Rc<RefCell<AppState>>,
) -> Rc<dyn Fn(among::notifications::Source) -> Option<among::notifications::desktop::Text>> {
    let state = Rc::downgrade(state);
    Rc::new(move |source| {
        let state = state.upgrade()?;
        let state = state.borrow();
        let pane_id = PaneId(source.pane());
        let workspace = state
            .workspaces
            .workspaces()
            .iter()
            .find(|workspace| workspace.panes().contains(&pane_id))?;
        let pane = state.pane(pane_id)?;
        let title = pane.title();
        let directory = pane.cwd();
        #[cfg(test)]
        state
            .desktop_text_builds
            .set(state.desktop_text_builds.get().wrapping_add(1));
        Some(among::notifications::desktop::Text::new(
            Some(workspace.name.as_bytes()),
            title.as_deref().map(str::as_bytes),
            directory.as_deref().map(str::as_bytes),
        ))
    })
}

/// Missing preferences use the documented defaults. A rejected saved document
/// cannot silently enable desktop delivery; its load diagnostic stays visible.
fn initial_notification_preferences(
    settings: &mut crate::settings::PreferencesStorage,
) -> among::notifications::preferences::Preferences {
    let fallback = || among::notifications::preferences::Preferences {
        desktop: among::notifications::Policy {
            enabled: false,
            ..among::notifications::Policy::DESKTOP_DEFAULT
        },
        ..among::notifications::preferences::Preferences::default()
    };
    let Some(document) = settings.load(crate::settings::Document::General) else {
        return fallback();
    };
    match among::notifications::preferences::Preferences::parse(&document) {
        Ok(preferences) => preferences,
        Err(problem) => {
            settings.problems.insert(
                crate::settings::Document::General.filename().into(),
                problem.into(),
            );
            fallback()
        }
    }
}

fn update_plugin_context(state: &mut AppState) {
    let context = plugin_context(state);
    let workspaces: Vec<_> = state
        .workspaces
        .workspaces()
        .iter()
        .map(|workspace| workspace.reference)
        .collect();
    if state.workspace_order != workspaces {
        state.workspace_order_revision = state.workspace_order_revision.wrapping_add(1);
        state.workspace_order.clone_from(&workspaces);
        state.workspace_drag = None;
        state.pane_drag = None;
    }
    if let Some(bells) = &state.bells {
        bells.set_workspaces(
            state
                .workspaces
                .workspaces()
                .iter()
                .flat_map(|workspace| {
                    workspace
                        .panes()
                        .into_iter()
                        .map(move |pane| (pane.0, workspace.reference))
                })
                .collect(),
        );
        bells.sync_provider_policies();
    }
    state.plugins.reconcile_workspace_content(
        &mut state.store,
        &workspaces,
        context.active_workspace,
    );
    state.plugins.update_context(workspaces, context);
}

fn broadcast_plugin_event(
    state: &mut AppState,
    event: EventKind,
    pane: u64,
    detail: Option<String>,
) {
    update_plugin_context(state);
    state.plugins.broadcast_event(event, pane, detail);
}

/// Rebuild everything derived from the model.
/// The window, its widgets, and the model state they project.
#[derive(Clone)]
struct Window {
    window: adw::ApplicationWindow,
    split_view: adw::OverlaySplitView,
    workspace_list: gtk::ListBox,
    sidebar_scroller: gtk::ScrolledWindow,
    workspace_drag_source: Rc<RefCell<Option<gtk::DragSource>>>,
    pane_area: gtk::Box,
    /// Wraps the pane area so the transient resize hint can sit above it.
    pane_overlay: gtk::Overlay,
    /// Shown beside a divider while the pointer resizes it.
    resize_hint: gtk::Label,
    /// The divider drag in progress, if any.
    divider_drag: Rc<RefCell<Option<DividerDrag>>>,
    /// The last press on a divider, used to recognise a double click without a
    /// second gesture that would claim the press before the drag can.
    divider_press: Rc<RefCell<Option<DividerPress>>>,
    /// Kept so the window's chrome can be inspected.
    header_bar: adw::HeaderBar,
    workspace_header: gtk::Box,
    app_header: gtk::Box,
    app_footer: gtk::Box,
    sidebar_resize: gtk::Separator,
    state: Rc<RefCell<AppState>>,
    /// Each `Paned` with the tree path it mirrors, so the tree's ratios can be
    /// applied to real pixel extents after layout.
    paneds: Rc<RefCell<Vec<SplitWidget>>>,
    /// Per-source clocks keep one accepted summary from suppressing a sibling.
    summary_requested: Rc<RefCell<std::collections::BTreeMap<(usize, String), u64>>>,
    collection_cursor: Rc<Cell<usize>>,
    notification_renderer: Rc<RefCell<notification_ui::Renderer>>,
}

struct SplitWidget {
    widget: gtk::Paned,
    path: Vec<usize>,
    initialized: Rc<std::cell::Cell<bool>>,
    extent: Rc<std::cell::Cell<i32>>,
}

/// A divider drag driven by the application rather than by GTK.
///
/// GTK's own pointer drag cannot be snapped without writing a second position
/// back from `notify::position`, so the application claims the gesture on the
/// pane area and sets the position itself.
struct DividerDrag {
    paned: gtk::Paned,
    start_position: i32,
    cell: Option<CellSize>,
    /// The split's path, so the drag can find the two panes whose chrome the
    /// cell floor has to reserve.
    path: Vec<usize>,
}

/// The press that opened the double-click interval on a divider.
struct DividerPress {
    path: Vec<usize>,
    at: i64,
    x: f64,
    y: f64,
}

/// How far outside the divider a pointer still counts as being on it.
const DIVIDER_SLOP: f64 = 4.0;

/// How far a second press may land from the first and still count as a double
/// click. The same tolerance decides when motion has made a press a drag.
const DIVIDER_CLICK_SLOP: f64 = 6.0;

/// Install the application stylesheet.
///
/// Loaded on libadwaita's style manager so the rules sit above the platform
/// theme and follow the user's light/dark preference. Rules built from
/// `@accent_color`, `@warning_color`, and friends inherit that preference
/// instead of hard-coding values.
fn install_styles() {
    // Verification hook: the stylesheet must load under both schemes, and a
    // session only exercises one of them.
    match std::env::var("AMONG_COLOR_SCHEME").as_deref() {
        Ok("light") => adw::StyleManager::default().set_color_scheme(adw::ColorScheme::ForceLight),
        Ok("dark") => adw::StyleManager::default().set_color_scheme(adw::ColorScheme::ForceDark),
        _ => {}
    }
    let Some(display) = gtk::gdk::Display::default() else {
        // No display means there is nothing to style; the caller is a headless
        // run and carries on regardless.
        return;
    };
    if let Some(root) = crate::packaged::root() {
        // Theme discovery is application-private: exporting XDG_DATA_DIRS
        // would also redirect the user's host shells and external plugins.
        let icons = root.join("usr/share/icons");
        gtk::IconTheme::for_display(&display).add_search_path(icons);
    }
    let provider = gtk::CssProvider::new();
    // GTK reports a bad rule through a warning rather than an error, so the
    // parse result is checked: a silently empty stylesheet would leave every
    // pane looking unfocused.
    provider.connect_parsing_error(|_, section, error| {
        let _ = section;
        eprintln!("among: stylesheet error: {error}");
    });
    provider.load_from_string(include_str!("../data/among.css"));
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}

/// Build the application window.
pub fn build(app: &adw::Application, requested: Option<Action>) {
    let _ = build_with_writer(app, requested, crate::session::Writer::new);
}

struct ApplicationPlugins {
    app: glib::WeakRef<adw::Application>,
    admission: crate::plugin::host::Admission,
    current: RefCell<std::rc::Weak<RefCell<AppState>>>,
    recovery_started: Cell<bool>,
}

thread_local! {
    static APPLICATION_PLUGINS: RefCell<Vec<Rc<ApplicationPlugins>>> = const { RefCell::new(Vec::new()) };
}

fn application_plugins(app: &adw::Application) -> Rc<ApplicationPlugins> {
    APPLICATION_PLUGINS.with(|entries| {
        let mut entries = entries.borrow_mut();
        entries.retain(|entry| entry.app.upgrade().is_some());
        if let Some(entry) = entries
            .iter()
            .find(|entry| entry.app.upgrade().as_ref() == Some(app))
        {
            return entry.clone();
        }
        let entry = Rc::new(ApplicationPlugins {
            app: app.downgrade(),
            admission: Default::default(),
            current: RefCell::new(std::rc::Weak::new()),
            recovery_started: Cell::new(false),
        });
        entries.push(entry.clone());
        entry
    })
}

fn build_with_writer(
    app: &adw::Application,
    requested: Option<Action>,
    writer: fn(std::path::PathBuf) -> Result<crate::session::Writer, String>,
) -> Option<Window> {
    if let Some(window) = app
        .active_window()
        .or_else(|| app.windows().into_iter().next())
    {
        window.present();
        return None;
    }
    // Printing the bindings from the running registry is what keeps the
    // documentation honest: the list cannot drift from what is installed.
    if std::env::var_os("AMONG_LIST_BINDINGS").is_some() {
        let bindings = Bindings::defaults();
        for action in Bindings::default_actions() {
            let accel = bindings.accel_for(action).unwrap_or("");
            println!("{}\t{}", action.label(), accel);
        }
        std::process::exit(0);
    }

    install_styles();
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("Among Terminal")
        .default_width(1200)
        .default_height(800)
        .build();
    crate::packaged::apply_window_identity(&window);

    let admission = application_plugins(app);
    let state = Rc::new(RefCell::new(AppState::new(admission.admission.clone())));
    admission.current.replace(Rc::downgrade(&state));
    match bell::Backend::new(&window, desktop_text_resolver(&state)) {
        Ok(backend) => {
            let mut state = state.borrow_mut();
            state.plugins = PluginHost::with_notification_backend(
                admission.admission.clone(),
                Some(backend.notification_backend()),
            );
            state.bells = Some(backend);
        }
        Err(_) => eprintln!("among: bell session identity exhausted; backend unavailable"),
    }
    {
        let mut state = state.borrow_mut();
        let preferences = initial_notification_preferences(&mut state.settings);
        if let Some(bells) = &state.bells {
            let source = preferences.sound.clone();
            if let Err(reason) = bells.configure(preferences) {
                eprintln!("among: initial notification preferences could not be applied: {reason}");
            }
            bells.restore_sound(source);
        }
        state.sidebar_width = state
            .settings
            .load(crate::settings::Document::Window)
            .and_then(|value| {
                value
                    .get("sidebar_width")
                    .and_then(serde_json::Value::as_f64)
            });
        // One startup snapshot. Pane creation and Preferences reuse it; neither
        // triggers another GNOME read.
        let terminal_source = crate::terminal_appearance_source::snapshot();
        let terminal_stored = state.settings.terminal_appearance();
        let terminal_appearance =
            crate::terminal_appearance::resolve(terminal_stored, &terminal_source);
        state.terminal_source = terminal_source;
        state.terminal_stored = terminal_stored;
        state.terminal_appearance = terminal_appearance;
        if let Some(value) = state.settings.load(crate::settings::Document::Shortcuts) {
            if let Some(overrides) = value
                .get("overrides")
                .and_then(serde_json::Value::as_object)
            {
                let warnings = state.bindings.restore_overrides(overrides, |accel| {
                    gtk::ShortcutTrigger::parse_string(accel).is_some()
                });
                if !warnings.is_empty() {
                    state
                        .settings
                        .problems
                        .insert("shortcuts.json".into(), warnings.join("\n"));
                }
            }
        }
        let status = state.settings.status();
        if !status.is_empty() {
            eprintln!("among: settings: {status}");
        }
        state.settings_status.splice(0, 1, &[&status]);
    }
    {
        // A binding the desktop handles first would leave an action that never
        // fires, so such bindings are reported rather than silently accepted.
        let bindings = &state.borrow().bindings;
        for (action, accel) in shortcuts::reserved_bindings(bindings) {
            eprintln!(
                "among: {} is bound to `{accel}`, which the desktop handles first",
                action.label()
            );
        }
        for (action, accel) in shortcuts::invalid_bindings(bindings) {
            eprintln!(
                "among: {} has an unusable binding `{accel}`",
                action.label()
            );
        }
    }
    apply_env_rebindings(&mut state.borrow_mut().bindings);

    // only validated managed receipts supply plugin identities. historical
    // filename-based configuration and executables are unrelated user data:
    // neither inspect them as executable inventory nor rewrite/remove them.
    if let Some(root) = crate::plugin::inventory::root() {
        match crate::plugin::inventory::read(&root) {
            Ok(entries) => {
                let document = settings_after_replacements(&state, &entries);
                for entry in entries {
                    let local = document.as_ref().and_then(|document| {
                        crate::plugin::inventory::local(document, &entry.key())
                    });
                    state.borrow_mut().plugins.register_managed(entry, local);
                }
            }
            Err(problem) => {
                state
                    .borrow_mut()
                    .settings
                    .problems
                    .insert("managed installation".into(), problem.to_string());
            }
        }
        // These loads run after the startup status was published; unreadable
        // plugin settings must still reach Preferences.
        let state = state.borrow();
        state
            .settings_status
            .splice(0, 1, &[&state.storage_status()]);
    }
    apply_env_plugin_switches(&state);
    if !admission.recovery_started.replace(true) {
        if let Some(root) = crate::plugin::inventory::root() {
            match crate::plugin::install::store::RecoveryJob::start(root) {
                Ok(job) => {
                    glib::timeout_add_local(Duration::from_millis(100), move || {
                        let Some(outcome) = job.poll() else {
                            return glib::ControlFlow::Continue;
                        };
                        if let Err(problem) = outcome {
                            eprintln!("among: managed-store recovery deferred: {problem}");
                        }
                        glib::ControlFlow::Break
                    });
                }
                Err(problem) => eprintln!("among: managed-store recovery deferred: {problem}"),
            }
        }
    }

    let app_header = slot_area("app-slot-header");
    let workspace_header = slot_area("app-slot-workspace");
    let app_footer = slot_area("app-slot-footer");

    let pane_area = gtk::Box::new(gtk::Orientation::Vertical, 0);
    pane_area.set_vexpand(true);

    let pane_overlay = gtk::Overlay::new();
    pane_overlay.set_child(Some(&pane_area));
    pane_overlay.set_vexpand(true);
    let resize_hint = gtk::Label::new(None);
    resize_hint.add_css_class("pane-resize-hint");
    resize_hint.set_can_target(false);
    resize_hint.set_visible(false);
    resize_hint.set_halign(gtk::Align::Start);
    resize_hint.set_valign(gtk::Align::Start);
    // The hint is placed from the physical left edge, so keep GTK's logical
    // Start from mirroring that placement again in a right-to-left split.
    resize_hint.set_direction(gtk::TextDirection::Ltr);
    pane_overlay.add_overlay(&resize_hint);
    let divider_drag: Rc<RefCell<Option<DividerDrag>>> = Rc::new(RefCell::new(None));
    pane_overlay.connect_get_child_position({
        let drag = Rc::downgrade(&divider_drag);
        move |overlay, child| {
            if !child.has_css_class("pane-resize-hint") {
                return None;
            }
            let drag = drag.upgrade()?;
            let active = drag.try_borrow().ok()?;
            resize_hint_bounds(overlay, child, &active.as_ref()?.paned)
        }
    });

    let workspace_list = gtk::ListBox::new();
    workspace_list.set_selection_mode(gtk::SelectionMode::Single);
    workspace_list.add_css_class("navigation-sidebar");
    workspace_list.add_css_class("workspace-sidebar");

    let sidebar_scroller = gtk::ScrolledWindow::builder()
        .child(&workspace_list)
        .vexpand(true)
        .build();
    let sidebar_overlay = gtk::Overlay::new();
    sidebar_overlay.set_child(Some(&sidebar_scroller));
    let sidebar_resize = gtk::Separator::new(gtk::Orientation::Vertical);
    sidebar_resize.add_css_class("sidebar-resize-handle");
    sidebar_resize.set_size_request(6, -1);
    sidebar_resize.set_halign(gtk::Align::End);
    sidebar_resize.set_vexpand(true);
    sidebar_resize.set_can_target(true);
    sidebar_resize.set_cursor_from_name(Some("col-resize"));
    sidebar_overlay.add_overlay(&sidebar_resize);

    let content_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content_box.append(&workspace_header);
    content_box.append(&pane_overlay);

    // An overlay split view rather than a navigation one: the sidebar stays on
    // screen in both presentations and lays over the content when the window is
    // narrow, which is what a strip needs. A navigation split view would be built
    // around adaptive back-navigation instead, which this does not want.
    let split_view = adw::OverlaySplitView::builder()
        .sidebar(&sidebar_overlay)
        .content(&content_box)
        .build();
    split_view.set_min_sidebar_width(EXPANDED_MIN_WIDTH);
    split_view.set_max_sidebar_width(EXPANDED_MAX_WIDTH);

    split_view.set_vexpand(true);

    // A header bar inside a toolbar view is what gives the window its standard
    // controls: close, minimise, and maximise, plus the sidebar toggle.
    let header_bar = adw::HeaderBar::new();
    let preferences_button = gtk::Button::new();
    preferences_button.set_icon_name("preferences-system-symbolic");
    preferences_button.set_tooltip_text(Some("Settings"));
    preferences_button.update_property(&[gtk::accessible::Property::Label("Settings")]);
    header_bar.pack_start(&preferences_button);

    let sidebar_toggle = gtk::ToggleButton::new();
    sidebar_toggle.add_css_class("sidebar-toggle");
    sidebar_toggle.set_icon_name("sidebar-show-symbolic");
    sidebar_toggle.set_tooltip_text(Some("Collapse the sidebar to a strip"));
    sidebar_toggle.update_property(&[gtk::accessible::Property::Label("Toggle sidebar")]);
    header_bar.pack_start(&sidebar_toggle);
    let new_workspace_button = gtk::Button::new();
    new_workspace_button.set_icon_name("tab-new-symbolic");
    new_workspace_button.set_tooltip_text(Some("New workspace"));
    new_workspace_button.update_property(&[gtk::accessible::Property::Label("New workspace")]);
    header_bar.pack_start(&new_workspace_button);

    let toolbar_view = adw::ToolbarView::new();
    toolbar_view.add_top_bar(&header_bar);
    // The application header is a second top bar, so plugin content sits under
    // the controls rather than competing with them.
    toolbar_view.add_top_bar(&app_header);
    toolbar_view.set_content(Some(&split_view));
    toolbar_view.add_bottom_bar(&app_footer);
    window.set_content(Some(&toolbar_view));

    let ctx = Window {
        window,
        split_view,
        workspace_list,
        sidebar_scroller,
        workspace_drag_source: Rc::new(RefCell::new(None)),
        pane_area,
        pane_overlay,
        resize_hint,
        divider_drag,
        divider_press: Rc::new(RefCell::new(None)),
        header_bar,
        workspace_header,
        app_header,
        app_footer,
        sidebar_resize,
        state,
        paneds: Rc::new(RefCell::new(Vec::new())),
        summary_requested: Rc::new(RefCell::new(std::collections::BTreeMap::new())),
        collection_cursor: Rc::new(Cell::new(0)),
        notification_renderer: Rc::new(RefCell::new(notification_ui::Renderer::default())),
    };

    install_workspace_drop_target(&ctx);
    install_pane_drop_target(&ctx);
    install_divider_pointer(&ctx);
    let drag_keys = gtk::EventControllerKey::new();
    drag_keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    drag_keys.connect_key_pressed({
        let target = ctx.handle();
        move |_, key, _, _| {
            if key == gtk::gdk::Key::Escape && target.state.borrow().workspace_drag.is_some() {
                target.state.borrow_mut().workspace_drag = None;
                let source = target.workspace_drag_source.borrow_mut().take();
                if let Some(source) = source {
                    source.drag_cancel();
                }
                refresh_after_workspace_drag(&target);
                glib::Propagation::Stop
            } else if key == gtk::gdk::Key::Escape && target.state.borrow().pane_drag.is_some() {
                // The native source is not stored for panes, so the drag itself
                // is not cancelled here. Clearing the transaction stops a later
                // release on a workspace entry from moving the pane; a release
                // over another pane is still the existing pane-to-pane move.
                // The indicator is removed now so Escape visibly takes effect.
                finish_pane_drag(&target, true);
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        }
    });
    ctx.window.add_controller(drag_keys);

    let removal_handler = Rc::new(RefCell::new(None));
    let handler = app.connect_window_removed({
        let state = ctx.state.clone();
        let target = ctx.window.downgrade();
        let removal_handler = removal_handler.clone();
        move |app, removed| {
            if target
                .upgrade()
                .is_none_or(|window| window.upcast_ref::<gtk::Window>() != removed)
            {
                return;
            }
            if let Some(handler) = removal_handler.borrow_mut().take() {
                app.disconnect(handler);
            }
            app.remove_action("focus-pane");
            // Per-identity reservations span windows. A replacement cannot
            // overlap its predecessor, but unrelated identities may use free
            // slots even if one old group cannot yet be proven retired.
            state.borrow_mut().exiting = true;
            if let Some(bells) = &state.borrow().bells {
                bells.shutdown();
            }
            state.borrow_mut().plugins.shutdown();
            // destroying the last window would otherwise end the process before
            // its detached supervisors could signal/reap the owned children.
            let hold = app.hold();
            let state = state.clone();
            let retirement_started = std::time::Instant::now();
            let reported_cleanup = Cell::new(false);
            glib::timeout_add_local(Duration::from_millis(20), move || {
                let _keep_application_alive = &hold;
                let mut state = state.borrow_mut();
                state.plugins.poll();
                if let Some(bells) = &state.bells {
                    bells.poll();
                    if !bells.is_stopped() && retirement_started.elapsed() >= Duration::from_secs(15)
                        && !reported_cleanup.replace(true) {
                        eprintln!("among: command cleanup is not confirmed; application hold remains active. No retry, rollback or forced exit is implied.");
                    }
                }
                if state.plugins.is_stopped()
                    && state
                        .bells
                        .as_ref()
                        .is_none_or(|bells| bells.is_stopped() && bells.desktop_is_quiescent())
                {
                    glib::ControlFlow::Break
                } else {
                    glib::ControlFlow::Continue
                }
            });
        }
    });
    *removal_handler.borrow_mut() = Some(handler);

    install_desktop_action(&ctx);
    install_shortcuts(&ctx);
    install_tick(&ctx);
    install_sidebar_resize(&ctx);
    apply_sidebar_width(&ctx);

    // Collapsing switches the sidebar between the full list and the narrow
    // strip. The sidebar itself stays visible, because the spec requires every
    // workspace to stay reachable while collapsed.
    sidebar_toggle.connect_toggled({
        let ctx = ctx.handle();
        move |button| {
            set_sidebar_collapsed(&ctx, button.is_active());
        }
    });

    // The window's own close control takes the same path as closing the last
    // workspace, so terminals are never ended without the confirmation.
    ctx.window.connect_close_request({
        let ctx = ctx.handle();
        move |_| {
            if std::env::var_os("AMONG_SELFCHECK").is_some() {
                eprintln!(
                    "among: window_close_request active={}",
                    ctx.window.is_active()
                );
            }
            if ctx.state.borrow().session_closing {
                return glib::Propagation::Stop;
            }
            if !ctx.state.borrow().session_ready {
                ctx.state.borrow_mut().exiting = true;
                return glib::Propagation::Proceed;
            }
            if ctx.state.borrow().exiting || !has_running_terminals(&ctx) {
                return glib::Propagation::Proceed;
            }
            confirm_exit(&ctx);
            glib::Propagation::Stop
        }
    });

    preferences_button.connect_clicked({
        let ctx = ctx.handle();
        move |_| run_action(&ctx, Action::OpenPreferences)
    });
    new_workspace_button.connect_clicked({
        let ctx = ctx.handle();
        move |_| new_workspace(&ctx)
    });

    let for_activate = ctx.handle();
    ctx.workspace_list.connect_row_activated(move |_, row| {
        if for_activate.state.borrow().workspace_drag.is_some() {
            return;
        }
        let index = row.index();
        if index < 0 {
            return;
        }
        let changed = for_activate
            .state
            .borrow_mut()
            .workspaces
            .activate(index as usize);
        if changed {
            // The rows are not rebuilt: recreating them would destroy the
            // entry the user is clicking, so a double-click could never
            // reach the second press to start renaming.
            switch_workspace(&for_activate);
        }
    });

    begin_session(&ctx, writer);
    // The application is a workspace in its own right, so it opens using the
    // whole screen; F11 leaves and re-enters fullscreen.
    ctx.window.maximize();
    ctx.window.present();

    if std::env::var_os("AMONG_SELFCHECK").is_some() {
        install_selfcheck(&ctx);
    }

    if let Some(action) = requested {
        // Reported rather than ignored, so an action with no binding is
        // visible instead of unreachable.
        if report_unbound(&ctx, action) {
            selfcheck(&ctx, "unbound-action");
            return Some(ctx);
        }
        run_action(&ctx, action);
        selfcheck(&ctx, "named-action");
    }
    Some(ctx)
}

/// Report the live state periodically when `AMONG_SELFCHECK` is set.
fn install_selfcheck(ctx: &Window) {
    let handle = ctx.handle();
    // Reports for a generous window: verification runs drive the application
    // with real input over many seconds, and a short window would hide the
    // events that happened after it closed.
    let tick_limit = std::env::var("AMONG_SELFCHECK_TICKS")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(120);
    let ticks = Rc::new(std::cell::Cell::new(0u32));
    let counter = ticks.clone();
    glib::timeout_add_local(Duration::from_millis(1000), move || {
        counter.set(counter.get() + 1);
        selfcheck(&handle, &format!("tick{}", counter.get()));
        if counter.get() >= tick_limit {
            glib::ControlFlow::Break
        } else {
            glib::ControlFlow::Continue
        }
    });

    // AMONG_SCRIPT names actions to run one after another, so the wiring for
    // split, focus movement, resizing, workspaces, and close can be exercised
    // without a pointer or keyboard.
    if let Some(script) = std::env::var_os("AMONG_SCRIPT") {
        let steps: Vec<String> = std::env::split_paths(&script)
            .next()
            .map(|p| std::fs::read_to_string(p).unwrap_or_default())
            .unwrap_or_default()
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(str::to_string)
            .collect();
        let script = std::path::PathBuf::from(script);
        let mut index = 0usize;
        let mut announced = false;
        let driver = ctx.handle();
        glib::timeout_add_local(Duration::from_millis(700), move || {
            // `await:<mark>` holds the script until `<script>.<mark>` exists, so
            // a harness can send real input or act on a process at this point.
            if let Some(mark) = steps.get(index).and_then(|s| s.strip_prefix("await:")) {
                if script.with_extension(mark).exists() {
                    index += 1;
                    announced = false;
                } else if !announced {
                    eprintln!("among: script awaits {mark}");
                    announced = true;
                }
                return glib::ControlFlow::Continue;
            }
            if index >= steps.len() {
                // Stop driving but keep running: background processes need
                // time to finish before a run is inspected.
                eprintln!("among: script finished after {index} steps");
                return glib::ControlFlow::Break;
            }
            let step = steps[index].clone();
            index += 1;
            run_script_step(&driver, &step);
            glib::ControlFlow::Continue
        });
    }
}

/// Report what was actually built, for verification runs.
///
/// A build that compiles proves nothing about what was rendered, so this walks
/// the live widget tree and prints what it finds.
fn selfcheck(ctx: &Window, label: &str) {
    if let Some(display) = gtk::gdk::Display::default() {
        let theme = gtk::IconTheme::for_display(&display);
        let icons = [
            "preferences-system-symbolic",
            "sidebar-show-symbolic",
            "tab-new-symbolic",
        ]
        .map(|name| format!("{name}:{}", theme.has_icon(name)));
        eprintln!("among[{label}]: header_icons={icons:?}");
        if std::env::var_os("AMONG_SELFCHECK").is_some() {
            let name = "com.github.among-terminal";
            let icon = theme.lookup_icon(
                name,
                &[],
                48,
                1,
                gtk::TextDirection::None,
                gtk::IconLookupFlags::empty(),
            );
            eprintln!(
                "among[{label}]: application_icon={} icon_name={:?} icon_file={:?} icon_size={}x{}",
                theme.has_icon(name),
                icon.icon_name(),
                icon.file().and_then(|file| file.path()),
                icon.intrinsic_width(),
                icon.intrinsic_height()
            );
        }
    }
    if std::env::var_os("AMONG_SELFCHECK").is_none() {
        return;
    }
    {
        let state = ctx.state.borrow();
        eprintln!("among[{label}]: session_ready={} session_closing={} session_saved={} session_problem={:?}", state.session_ready, state.session_closing, state.session_saved.is_some(), state.session_problem);
        eprintln!(
            "among[{label}]: plugin_development={} pid={}",
            crate::plugin::development::enabled(),
            std::process::id()
        );
        eprintln!(
            "among[{label}]: settings_problem={:?}",
            state.settings.status()
        );
        eprintln!("among[{label}]: window_active={}", ctx.window.is_active());
    }
    fn session_buttons(widget: &gtk::Widget, window: &gtk::Widget, output: &mut Vec<String>) {
        if let Some(button) = widget.downcast_ref::<gtk::Button>() {
            if let Some(name) = button.label() {
                if [
                    "Restore",
                    "Start new",
                    "Exit",
                    "Exit anyway",
                    "Keep open",
                    "Cancel",
                ]
                .contains(&name.as_str())
                {
                    if let Some(bounds) = button.compute_bounds(window) {
                        if bounds.width() > 0.0 && bounds.height() > 0.0 {
                            output.push(format!(
                                "{name}:{}+{}+{}x{}",
                                bounds.x(),
                                bounds.y(),
                                bounds.width(),
                                bounds.height()
                            ));
                        }
                    }
                }
            }
        }
        let mut child = widget.first_child();
        while let Some(node) = child {
            session_buttons(&node, window, output);
            child = node.next_sibling();
        }
    }
    let mut responses = Vec::new();
    session_buttons(
        ctx.window.upcast_ref(),
        ctx.window.upcast_ref(),
        &mut responses,
    );
    eprintln!("among[{label}]: session_buttons={responses:?}");
    let state = ctx.state.borrow();
    if let Some(bells) = &state.bells {
        let focus = bells.focus();
        let panes: Vec<_> = state
            .panes
            .keys()
            .map(|id| (id.0, bells.attention(id.0)))
            .collect();
        let workspaces: Vec<_> = state
            .workspaces
            .workspaces()
            .iter()
            .map(|workspace| bells.aggregate(workspace.panes().into_iter().map(|id| id.0)))
            .collect();
        eprintln!("among[{label}]: bell_events={} bell_application_active={} bell_viewed={:?} bell_panes={panes:?} bell_workspaces={workspaces:?} bell_diagnostics={:?}",
            bells.event_count(), focus.application_active, focus.viewed.map(|source| source.pane()), bells.diagnostics());
    }
    // X11 pointer input is surface-relative, including the client-side shadow.
    let (surface_x, surface_y) = ctx.window.surface_transform();
    let toggle = find_with_class(ctx.header_bar.upcast_ref(), "sidebar-toggle")
        .and_then(|widget| widget.compute_bounds(&ctx.window))
        .map(|rect| {
            format!(
                "toggle:{:.0}+{:.0}+{:.0}x{:.0}",
                f64::from(rect.x()) + surface_x,
                f64::from(rect.y()) + surface_y,
                rect.width(),
                rect.height()
            )
        })
        .unwrap_or_default();
    let edge = ctx
        .sidebar_resize
        .compute_bounds(&ctx.window)
        .map(|rect| {
            format!(
                "edge:{:.0}+{:.0}+{:.0}x{:.0}",
                f64::from(rect.x()) + surface_x,
                f64::from(rect.y()) + surface_y,
                rect.width(),
                rect.height()
            )
        })
        .unwrap_or_default();
    eprintln!(
        "among[{label}]: toast_widgets={} sidebar_width={} sidebar_preferred={} sidebar_resize_visible={} sidebar_resize_cursor={} sidebar_resize_rect=[{edge}] sidebar_toggle_rect=[{toggle}]",
        toast_widget_count(ctx.window.upcast_ref()),
        ctx.split_view.sidebar().map(|widget| widget.width()).unwrap_or(0),
        field(state.sidebar_width),
        ctx.sidebar_resize.is_visible(),
        ctx.sidebar_resize.cursor().and_then(|cursor| cursor.name()).unwrap_or_default(),
    );
    let active = state.workspaces.active_index();
    let workspace = state.workspaces.active();
    let area = (ctx.pane_area.width(), ctx.pane_area.height());

    // The geometry the split-orientation decision is made from. Reported so a
    // wrong split can be traced to numbers instead of guessed at.
    let boxes: Vec<String> = workspace
        .panes()
        .iter()
        .map(
            |id| match crate::size::pane_rect(&workspace.nodes, area.0, area.1, *id) {
                Some((x, y, w, h)) => format!("{}:{}+{}+{}x{}", id.0, x, y, w, h),
                None => format!("{}:none", id.0),
            },
        )
        .collect();
    // Actual VTE allocations in window coordinates. `tree_boxes` includes the
    // pane chrome, so rendered-cell sampling uses this instead.
    let terminal_rects: Vec<String> = state
        .panes
        .iter()
        .filter_map(|(id, pane)| {
            if !pane.terminal().is_mapped() {
                return None;
            }
            pane.terminal_rect(ctx.window.upcast_ref()).map(|rect| {
                format!(
                    "{}:{}+{}+{}x{}",
                    id.0,
                    rect.x() as i32,
                    rect.y() as i32,
                    rect.width() as i32,
                    rect.height() as i32
                )
            })
        })
        .collect();
    let sizes: Vec<String> = workspace
        .visible_panes()
        .iter()
        .map(|id| match state.pane(*id) {
            Some(pane) => match pane.reported_size() {
                Some(size) => format!("{}x{}", size.columns, size.rows),
                None => "unreported".to_string(),
            },
            None => "no-widget".to_string(),
        })
        .collect();
    let has_focus = state
        .pane(workspace.focused)
        .map(|pane| pane.terminal().has_focus())
        .unwrap_or(false);
    let finished: Vec<String> = state
        .exited
        .iter()
        .map(|(pane, status)| format!("{pane:?}={status}"))
        .collect();
    let collapsed = state.sidebar_collapsed;
    let fullscreen = ctx.window.is_fullscreen();
    // The platform controls are widgets the header bar adds; counting them
    // verifies they are actually present rather than only requested.
    // libadwaita builds the control widgets itself and does not expose them, so
    // what is verified is that the header bar is asking for them — which is the
    // part this application controls.
    let title_buttons = (
        ctx.header_bar.shows_start_title_buttons(),
        ctx.header_bar.shows_end_title_buttons(),
    );
    // All toplevels, not the application's own windows: the preferences window
    // is a plain window and would not appear in the application's list.
    let open_windows = gtk::Window::list_toplevels().len();
    // Preferences geometry and terminal-control state. Rendered checks bind
    // these window coordinates to the window screenshot; no setter is used.
    let preferences_window = gtk::Window::list_toplevels()
        .into_iter()
        .find_map(|window| window.downcast::<adw::PreferencesWindow>().ok());
    let mut prefs_rects = Vec::new();
    let mut prefs_terminal = Vec::new();
    let mut prefs_tabs = Vec::new();
    let mut prefs_min = -1;
    let mut prefs_allocated = -1;
    if let Some(preferences_window) = &preferences_window {
        fn find_named(widget: &gtk::Widget, name: &str) -> Option<gtk::Widget> {
            if widget.widget_name() == name {
                return Some(widget.clone());
            }
            let mut child = widget.first_child();
            while let Some(current) = child {
                child = current.next_sibling();
                if let Some(found) = find_named(&current, name) {
                    return Some(found);
                }
            }
            None
        }
        fn find_toolbar(widget: &gtk::Widget) -> Option<adw::ToolbarView> {
            if let Some(toolbar) = widget.downcast_ref::<adw::ToolbarView>() {
                return Some(toolbar.clone());
            }
            let mut child = widget.first_child();
            while let Some(current) = child {
                child = current.next_sibling();
                if let Some(found) = find_toolbar(&current) {
                    return Some(found);
                }
            }
            None
        }
        fn combo_id(name: &str, index: usize) -> String {
            if index == 0 {
                return "gnome-terminal-default".to_string();
            }
            match name {
                "terminal-text-background" => crate::terminal_appearance::TEXT_BACKGROUND_CATALOGUE
                    .get(index - 1)
                    .map(|preset| preset.id.as_str().to_string())
                    .unwrap_or_else(|| "unknown".to_string()),
                "terminal-ansi-palette" => crate::terminal_appearance::ANSI_PALETTE_CATALOGUE
                    .get(index - 1)
                    .map(|preset| preset.id.as_str().to_string())
                    .unwrap_or_else(|| "unknown".to_string()),
                _ => "unknown".to_string(),
            }
        }
        fn collect_tabs(widget: &gtk::Widget, found: &mut Vec<gtk::Widget>) {
            if widget.type_().name() == "AdwViewSwitcherButton" && widget.is_mapped() {
                found.push(widget.clone());
            }
            let mut child = widget.first_child();
            while let Some(current) = child {
                child = current.next_sibling();
                collect_tabs(&current, found);
            }
        }
        fn first_caption(widget: &gtk::Widget) -> Option<gtk::Label> {
            if let Some(label) = widget.downcast_ref::<gtk::Label>() {
                if label.is_mapped() && !label.text().is_empty() {
                    return Some(label.clone());
                }
            }
            let mut child = widget.first_child();
            while let Some(current) = child {
                child = current.next_sibling();
                if let Some(found) = first_caption(&current) {
                    return Some(found);
                }
            }
            None
        }

        struct TabObservation {
            x: i32,
            y: i32,
            width: i32,
            height: i32,
            label: String,
            text_width: i32,
            label_alloc: i32,
            parent_width: i32,
            natural: i32,
            ellipsized: bool,
            mapped: bool,
        }

        let mut observations = Vec::new();
        let mut tabs = Vec::new();
        collect_tabs(preferences_window.upcast_ref(), &mut tabs);
        for tab in tabs {
            let Some(rect) = tab.compute_bounds(preferences_window.upcast_ref::<gtk::Widget>())
            else {
                continue;
            };
            let Some(label) = first_caption(&tab) else {
                continue;
            };
            let text_width = label.layout().pixel_extents().1.width();
            let natural = label.measure(gtk::Orientation::Horizontal, -1).1;
            observations.push(TabObservation {
                x: rect.x() as i32,
                y: rect.y() as i32,
                width: rect.width() as i32,
                height: rect.height() as i32,
                label: label.text().to_string(),
                text_width,
                label_alloc: label.width(),
                parent_width: rect.width() as i32,
                natural,
                ellipsized: label.layout().is_ellipsized(),
                mapped: tab.is_mapped(),
            });
        }
        observations.sort_by_key(|row| (row.x, row.y));
        for (index, row) in observations.into_iter().enumerate() {
            prefs_tabs.push(serde_json::json!([
                index,
                row.label,
                row.x,
                row.y,
                row.width,
                row.height,
                row.text_width,
                row.label_alloc,
                row.parent_width,
                row.natural,
                row.ellipsized,
                row.mapped
            ]));
        }

        if let Some(toolbar) = find_toolbar(preferences_window.upcast_ref()) {
            prefs_min = toolbar.measure(gtk::Orientation::Horizontal, -1).0;
            prefs_allocated = toolbar.width();
        }
        for name in ["terminal-text-background", "terminal-ansi-palette"] {
            let Some(widget) = find_named(preferences_window.upcast_ref(), name) else {
                continue;
            };
            if widget.is_mapped() {
                if let Some(rect) =
                    widget.compute_bounds(preferences_window.upcast_ref::<gtk::Widget>())
                {
                    prefs_rects.push(format!(
                        "{name}:{}+{}+{}x{}",
                        rect.x() as i32,
                        rect.y() as i32,
                        rect.width() as i32,
                        rect.height() as i32
                    ));
                }
            }
            if let Some(row) = widget.downcast_ref::<adw::ComboRow>() {
                let id = combo_id(name, row.selected() as usize);
                let subtitle = row
                    .subtitle()
                    .map(|subtitle| subtitle.to_string())
                    .unwrap_or_default();
                prefs_terminal.push(format!("({name:?}, {id:?}, {subtitle:?})"));
            }
        }
    }
    let prefs_tabs = serde_json::to_string(&prefs_tabs).unwrap_or_else(|_| "[]".to_string());
    // Sidebar geometry, so a pointer test can find the rows without guessing
    // where the header bar and the split view put them.
    let sidebar_origin = ctx
        .workspace_list
        .compute_point(&ctx.window, &gtk::graphene::Point::new(0.0, 0.0))
        .map(|p| (p.x() as i32, p.y() as i32))
        .unwrap_or((0, 0));
    // Each row's geometry, colour, and whether its name is being edited, so a
    // pointer test can find the rows and a rename is observable.
    let mut rows: Vec<String> = Vec::new();
    let mut row_states: Vec<String> = Vec::new();
    let mut name_rects: Vec<String> = Vec::new();
    let mut hit_rows = Vec::new();
    let mut drop_indicators = Vec::new();
    let mut pane_indicators = Vec::new();
    // What each row actually draws as its plugin summary, as opposed to what the
    // slot store holds: a held rebuild shows the two disagreeing.
    let mut rendered_summaries = Vec::new();
    let mut row = ctx.workspace_list.first_child();
    let mut row_index = 0usize;
    while let Some(node) = row {
        if let Some(list_row) = node.downcast_ref::<gtk::ListBoxRow>() {
            if let Some(rect) = list_row.compute_bounds(&ctx.window) {
                hit_rows.push(format!(
                    "{row_index}:{}+{}+{}x{}",
                    (f64::from(rect.x()) + surface_x) as i32,
                    (f64::from(rect.y()) + surface_y) as i32,
                    rect.width() as i32,
                    rect.height() as i32
                ));
            }
            for (class, edge) in [
                ("workspace-drop-before", "before"),
                ("workspace-drop-after", "after"),
            ] {
                if list_row.has_css_class(class) {
                    drop_indicators.push(format!("{row_index}:{edge}"));
                }
            }
            if list_row.has_css_class("workspace-pane-target") {
                pane_indicators.push(row_index.to_string());
            }
            if let Some(text) = list_row
                .child()
                .and_then(|content| find_with_class(&content, "workspace-summary"))
                .and_then(|widget| widget.downcast::<gtk::Label>().ok())
                .map(|label| label.text().to_string())
            {
                rendered_summaries.push(format!("{row_index}:{text}"));
            }
            if let Some(rect) = list_row.compute_bounds(&ctx.workspace_list) {
                rows.push(format!(
                    "{row_index}:{}+{}+{}x{}",
                    rect.x() as i32,
                    rect.y() as i32,
                    rect.width() as i32,
                    rect.height() as i32
                ));
            }
            let mut colour = None;
            let mut editing = false;
            let mut count = String::new();
            if let Some(content) = list_row.child() {
                colour =
                    find_with_class(&content, "workspace-stripe").and_then(|w| colour_index_of(&w));
                // A name is being edited exactly while the row holds an entry rather than a
                // label; the field exists at no other time.
                editing =
                    find_name_widget(&content).is_some_and(|widget| widget.is::<gtk::Entry>());
                // Inspect the built-in displayed count, independently of optional
                // plugin summaries now that the legacy count example is removed.
                let count_class = if collapsed {
                    "workspace-strip-count"
                } else {
                    "workspace-terminal-count"
                };
                count = find_with_class(&content, count_class)
                    .and_then(|w| w.downcast::<gtk::Label>().ok())
                    .map(|l| l.text().to_string())
                    .unwrap_or_default();
            }
            row_states.push(format!(
                "{row_index}:{}:{editing}:{count}",
                colour.map(|c| c.to_string()).unwrap_or("?".into())
            ));
            // The name widget's own bounds, so a pointer test aims at the name
            // rather than at where it is assumed to be, in either state.
            if let Some(content) = list_row.child() {
                if let Some(label) = find_name_widget(content.upcast_ref()) {
                    if let Some(rect) = label.compute_bounds(&ctx.workspace_list) {
                        name_rects.push(format!(
                            "{row_index}:{}+{}+{}x{}",
                            rect.x() as i32,
                            rect.y() as i32,
                            rect.width() as i32,
                            rect.height() as i32
                        ));
                    }
                }
            }
        }
        row_index += 1;
        row = node.next_sibling();
    }
    let names: Vec<String> = state
        .workspaces
        .workspaces()
        .iter()
        .map(|w| w.name.clone())
        .collect();
    let viewport = ctx
        .sidebar_scroller
        .compute_bounds(&ctx.window)
        .map(|rect| {
            format!(
                "viewport:{}+{}+{}x{}",
                (f64::from(rect.x()) + surface_x) as i32,
                (f64::from(rect.y()) + surface_y) as i32,
                rect.width() as i32,
                rect.height() as i32
            )
        })
        .unwrap_or_default();
    let native_drag = ctx
        .workspace_drag_source
        .borrow()
        .as_ref()
        .and_then(|source| source.drag());
    eprintln!(
        "among[{label}]: workspace_native_drag={} workspace_native_action={:?}",
        native_drag.is_some(),
        native_drag.as_ref().map(|drag| drag.selected_action())
    );
    eprintln!("among[{label}]: workspace_order=[{}] active_reference={} workspace_revision={} workspace_drag={} workspace_target={} workspace_indicators=[{}] workspace_hit_rows=[{}] workspace_viewport=[{}] workspace_scroll={}",
        state.workspaces.workspaces().iter().map(|workspace| workspace.reference.to_string()).collect::<Vec<_>>().join(","),
        workspace.reference, state.workspace_order_revision,
        state.workspace_drag.as_ref().map(|drag| drag.reference.to_string()).unwrap_or_else(|| "none".into()),
        state.workspace_drag.as_ref().and_then(|drag| drag.target).map(|gap| gap.to_string()).unwrap_or_else(|| "none".into()),
        drop_indicators.join(","), hit_rows.join(" "), viewport, ctx.sidebar_scroller.vadjustment().value());
    eprintln!(
        "among[{label}]: pane_drag={} pane_target={} pane_indicators=[{}]",
        state
            .pane_drag
            .as_ref()
            .map(|drag| drag.pane.0.to_string())
            .unwrap_or_else(|| "none".into()),
        state
            .pane_drag
            .as_ref()
            .and_then(|drag| drag.target)
            .map(|reference| reference.to_string())
            .unwrap_or_else(|| "none".into()),
        pane_indicators.join(",")
    );
    let stored_summaries: Vec<String> = (0..state.workspaces.len())
        .flat_map(|index| {
            state
                .store
                .summaries(index)
                .into_iter()
                .filter_map(move |summary| {
                    summary.text.as_ref().map(|text| format!("{index}:{text}"))
                })
        })
        .collect();
    eprintln!(
        "among[{label}]: rendered_summaries=[{}] stored_summaries=[{}]",
        rendered_summaries.join(","),
        stored_summaries.join(",")
    );

    // The pane area's position in window coordinates. A drag test needs pixel
    // coordinates, and deriving them from the layout avoids guessing at where
    // the sidebar and header end.
    let origin = ctx
        .pane_area
        .compute_point(&ctx.window, &gtk::graphene::Point::new(0.0, 0.0))
        .map(|p| (p.x() as i32, p.y() as i32))
        .unwrap_or((0, 0));

    eprintln!(
        "among[{label}]: workspaces={} active={} name={:?} visible={} panes={} paned_widgets={} focused={:?} area={}x{} origin={},{} tree_boxes=[{}] terminal_rects=[{}] has_focus={has_focus} terminal_sizes=[{}] exited=[{}] sidebar_collapsed={collapsed} fullscreen={fullscreen} title_buttons={title_buttons:?} windows={open_windows} sidebar_origin={},{} sidebar_rows=[{}] sidebar_states=[{}] name_rects=[{}] names=[{}] rows_in_list={}",
        state.workspaces.len(),
        active,
        workspace.name,
        workspace.visible_panes().len(),
        workspace.panes().len(),
        pane_area_widget_count(ctx),
        workspace.focused,
        area.0,
        area.1,
        origin.0,
        origin.1,
        boxes.join(" "),
        terminal_rects.join(" "),
        sizes.join(" "),
        finished.join(" "),
        sidebar_origin.0,
        sidebar_origin.1,
        rows.join(" "),
        row_states.join(" "),
        name_rects.join(" "),
        names.join("|"),
        workspace_list_rows(ctx),
    );
    if preferences_window.is_some() {
        eprintln!(
            "among[{label}]: prefs_rects=[{}] prefs_min={prefs_min} prefs_allocated={prefs_allocated} prefs_terminal=[{}]",
            prefs_rects.join(" "),
            prefs_terminal.join(" ")
        );
    }
    eprintln!("among[{label}]: prefs_tabs={prefs_tabs}");

    let plugins: Vec<String> = state
        .plugins
        .listing()
        .into_iter()
        .map(|(name, status)| format!("{name}={status:?}"))
        .collect();
    let rejections: Vec<String> = state
        .plugins
        .seen_rejections()
        .map(|(name, reason)| format!("{name}:{reason}"))
        .collect();
    let bound = state
        .bindings
        .accel_for(Action::SplitPane)
        .unwrap_or("none");
    let sources = state.store.sources_in(Scope::AppHeader);
    let missing: Vec<String> = shortcuts::invalid_bindings(&state.bindings)
        .iter()
        .map(|(action, accel)| format!("{}:{}", action.label(), accel))
        .collect();
    let summaries = state.store.summaries(active).len();
    let focused_marked = state
        .pane(workspace.focused)
        .map(|pane| pane.is_focused())
        .unwrap_or(false);
    let notices = state.notices_recorded;
    let last_notice = state.last_notice.clone();
    // Whether a CSS marker is actually drawn at a usable size: a colour class
    // on a zero-sized widget is invisible, so the class alone proves nothing.
    let stripe_measured = ctx
        .workspace_list
        .first_child()
        .and_then(|row| row.first_child())
        .and_then(|content| find_with_class(&content, "workspace-stripe"))
        .map(|stripe| {
            let rect = stripe
                .compute_bounds(&ctx.workspace_list)
                .map(|r| format!("{}x{}", r.width() as i32, r.height() as i32))
                .unwrap_or_else(|| "no-bounds".into());
            format!("sidebar_stripe={rect}")
        })
        .unwrap_or_else(|| "sidebar_stripe=absent".into());
    let header_stripe = state
        .pane(workspace.focused)
        .map(|pane| pane.header_stripe_size())
        .unwrap_or_else(|| "none".into());
    // Each pane's header colour, so a workspace's identity can be checked in the
    // sidebar, the strip, and the pane headers together.
    let pane_colours: Vec<String> = workspace
        .panes()
        .iter()
        .filter_map(|id| {
            state
                .pane(*id)
                .and_then(|pane| pane.header_colour())
                .map(|c| format!("{}:{c}", id.0))
        })
        .collect();
    // Each pane's known working directory. A plugin that reports on the
    // repository can only do so once the shell has published one, so this is
    // what tells a failing plugin report apart from an unreported directory.
    let cwds: Vec<String> = workspace
        .panes()
        .iter()
        .filter_map(|id| {
            state.pane(*id).map(|pane| {
                let cwd = pane.cwd().unwrap_or_else(|| "unknown".into());
                let uri = pane.cwd_uri().unwrap_or_else(|| "none".into());
                format!("{}:{cwd}|{uri}", id.0)
            })
        })
        .collect();
    // Each pane's scroll position in lines, so a pointer test can tell a moved
    // history from one that stayed put, and the calibrated amount can be read
    // back rather than assumed. The row height travels with it because that is
    // what converts a gesture's distance into lines.
    let scrolls: Vec<String> = workspace
        .panes()
        .iter()
        .filter_map(|id| {
            state
                .pane(*id)
                .map(|pane| format!("{}:{:.2}@{}", id.0, pane.scroll_lines(), pane.cell_height()))
        })
        .collect();
    // The cell grid each terminal currently reports. A pointer resize test
    // needs the width and height the divider is snapped to, and deriving them
    // from a font description would only repeat what VTE already measured.
    let cells: Vec<String> = workspace
        .panes()
        .iter()
        .filter_map(|id| {
            state
                .pane(*id)
                .and_then(Pane::cell_size)
                .map(|cell| format!("{}:{}x{}", id.0, cell.width, cell.height))
        })
        .collect();
    eprintln!("among[{label}]: pane_cells={cells:?}");
    let titles: Vec<String> = workspace
        .panes()
        .iter()
        .filter_map(|id| {
            state.pane(*id).map(|pane| {
                // Plain fields rather than a Debug-printed tuple: nested quotes
                // are escaped in Debug output and become hard to read back.
                let title = pane.title().unwrap_or_default().replace('|', "/");
                let title = if title.is_empty() {
                    "-".to_string()
                } else {
                    title
                };
                format!("{}|{title}|{}", id.0, pane.title_changed())
            })
        })
        .collect();
    let focus_states: Vec<String> = workspace
        .panes()
        .into_iter()
        .filter_map(|id| {
            let pane = state.pane(id)?;
            let highlighted = pane
                .widget()
                .is_some_and(|widget| widget.has_css_class("focused"));
            Some(format!(
                "{}:{}:{}",
                id.0,
                pane.terminal().has_focus(),
                highlighted
            ))
        })
        .collect();
    eprintln!("among[{label}]: pane_focus_states={focus_states:?}");
    let numbers: Vec<String> = workspace
        .panes()
        .into_iter()
        .filter_map(|id| {
            let pane = state.pane(id)?;
            let widget = pane.widget()?;
            let label = find_with_class(widget.upcast_ref(), "pane-number")?
                .downcast::<gtk::Label>()
                .ok()?;
            Some(label.text().to_string())
        })
        .collect();
    eprintln!("among[{label}]: pane_numbers={numbers:?}");
    let selections: Vec<u64> = workspace
        .panes()
        .into_iter()
        .filter(|id| {
            state
                .pane(*id)
                .is_some_and(|pane| pane.terminal().has_selection())
        })
        .map(|id| id.0)
        .collect();
    eprintln!("among[{label}]: terminal_selections={selections:?}");
    let menus: Vec<u64> = state
        .panes
        .iter()
        .filter(|(_, pane)| pane.menu_open())
        .map(|(id, _)| id.0)
        .collect();
    eprintln!("among[{label}]: terminal_menus={menus:?}");
    let menu_items: Vec<_> = state
        .panes
        .iter()
        .filter(|(_, pane)| pane.menu_open())
        .map(|(id, pane)| (id.0, pane.menu_inspection()))
        .collect();
    eprintln!("among[{label}]: menu_items={menu_items:?}");
    // Which panes are currently indicating a pending drop, so the indication
    // is observable while a drag is in flight.
    let indications: Vec<String> = state
        .workspaces
        .active()
        .panes()
        .iter()
        .filter_map(|id| {
            state
                .pane(*id)
                .and_then(|pane| pane.drop_indication())
                .map(|side| format!("{}:{side}", id.0))
        })
        .collect();
    // The transient size hint is only observable while a divider is dragged;
    // the report carries its exact text so a live check can compare it with
    // the settled geometry.
    let resize_hint = if ctx.resize_hint.is_visible() {
        format!("shown:{}", ctx.resize_hint.text())
    } else {
        "hidden".to_string()
    };
    eprintln!("among[{label}]: resize_hint={resize_hint}");
    let shortcuts = state.shortcuts_fired;
    let installed = state.shortcuts_installed;
    let footers: Vec<String> = workspace
        .panes()
        .into_iter()
        .filter_map(|id| {
            let widget = state.pane(id)?.widget()?;
            fn collect(widget: &gtk::Widget, out: &mut Vec<String>) {
                if let Some(label) = widget.downcast_ref::<gtk::Label>() {
                    if label.parent().is_some_and(|parent| {
                        parent.has_css_class("status-fragment")
                            && parent.parent().is_some_and(|slot| {
                                slot.has_css_class("pane-slot")
                                    && slot
                                        .prev_sibling()
                                        .is_some_and(|sibling| sibling.is::<vte::Terminal>())
                            })
                    }) {
                        let tooltip = label
                            .parent()
                            .and_then(|p| p.tooltip_text())
                            .unwrap_or_default();
                        out.push(format!(
                            "{}|{}|{}x{}",
                            label.text(),
                            tooltip,
                            label.width(),
                            label.height()
                        ));
                    }
                }
                let mut child = widget.first_child();
                while let Some(node) = child {
                    collect(&node, out);
                    child = node.next_sibling();
                }
            }
            let mut labels = Vec::new();
            collect(widget.upcast_ref(), &mut labels);
            Some(format!("{}:{labels:?}", id.0))
        })
        .collect();
    eprintln!("among[{label}]: rendered_footers={footers:?}");
    fn collect_meters(widget: &gtk::Widget, out: &mut Vec<String>) {
        if let Some(bar) = widget.downcast_ref::<gtk::ProgressBar>() {
            if bar.has_css_class("status-meter") {
                out.push(format!(
                    "{}:{}x{}",
                    bar.fraction(),
                    bar.width(),
                    bar.height()
                ));
                if let Some(parent) = bar.parent() {
                    if let Some(label) = parent
                        .first_child()
                        .and_then(|node| node.downcast::<gtk::Label>().ok())
                    {
                        out.push(format!(
                            "font={}",
                            label
                                .pango_context()
                                .font_description()
                                .map(|font| font.to_string())
                                .unwrap_or_default()
                        ));
                    }
                }
            }
        }
        let mut child = widget.first_child();
        while let Some(node) = child {
            collect_meters(&node, out);
            child = node.next_sibling();
        }
    }
    let mut meters = Vec::new();
    collect_meters(ctx.window.upcast_ref(), &mut meters);
    eprintln!("among[{label}]: rendered_meters={meters:?}");
    fn collect_status_fonts(widget: &gtk::Widget, out: &mut Vec<String>) {
        fn rendered_opacity(node: &gtk::gsk::RenderNode) -> f32 {
            if let Some(node) = node.downcast_ref::<gtk::gsk::OpacityNode>() {
                return node.opacity() * rendered_opacity(&node.child());
            }
            if let Some(node) = node.downcast_ref::<gtk::gsk::TransformNode>() {
                return rendered_opacity(&node.child());
            }
            if let Some(node) = node.downcast_ref::<gtk::gsk::ClipNode>() {
                return rendered_opacity(&node.child());
            }
            if let Some(node) = node.downcast_ref::<gtk::gsk::RoundedClipNode>() {
                return rendered_opacity(&node.child());
            }
            if let Some(node) = node.downcast_ref::<gtk::gsk::ContainerNode>() {
                return (0..node.n_children())
                    .map(|index| rendered_opacity(&node.child(index)))
                    .fold(1.0, f32::min);
            }
            1.0
        }
        if let Some(label) = widget.downcast_ref::<gtk::Label>() {
            let snapshot = gtk::Snapshot::new();
            gtk::WidgetPaintable::new(Some(label)).snapshot(
                &snapshot,
                label.width() as f64,
                label.height() as f64,
            );
            let opacity = snapshot
                .to_node()
                .as_ref()
                .map(rendered_opacity)
                .unwrap_or(1.0);
            out.push(format!(
                "{}|{}|opacity={}",
                label.text(),
                label
                    .pango_context()
                    .font_description()
                    .map(|font| font.to_string())
                    .unwrap_or_default(),
                opacity
            ));
        }
        let mut child = widget.first_child();
        while let Some(node) = child {
            collect_status_fonts(&node, out);
            child = node.next_sibling();
        }
    }
    let mut status_fonts = Vec::new();
    collect_status_fonts(ctx.app_header.upcast_ref(), &mut status_fonts);
    eprintln!("among[{label}]: status_fonts={status_fonts:?}");
    let mut footer_fonts = Vec::new();
    collect_status_fonts(ctx.app_footer.upcast_ref(), &mut footer_fonts);
    eprintln!(
        "among[{label}]: app_footer={:?} footer_fonts={footer_fonts:?}",
        slot_summary(&state.store, Scope::AppFooter)
    );
    fn collect_footer_rects(widget: &gtk::Widget, window: &gtk::Widget, out: &mut Vec<String>) {
        if let Some(label) = widget.downcast_ref::<gtk::Label>() {
            if let Some(rect) = label.compute_bounds(window) {
                out.push(format!(
                    "{}:{}+{}+{}x{}",
                    label.text(),
                    rect.x() as i32,
                    rect.y() as i32,
                    rect.width() as i32,
                    rect.height() as i32
                ));
            }
        }
        let mut child = widget.first_child();
        while let Some(node) = child {
            collect_footer_rects(&node, window, out);
            child = node.next_sibling();
        }
    }
    let mut footer_rects = Vec::new();
    collect_footer_rects(
        ctx.app_footer.upcast_ref(),
        ctx.window.upcast_ref(),
        &mut footer_rects,
    );
    eprintln!(
        "among[{label}]: footer_rects={footer_rects:?} window_width={}",
        ctx.window.width()
    );

    eprintln!(
        "among[{label}]: split_binding={bound} unparsable={missing:?} plugins={plugins:?} app_header={:?} app_sources={sources:?} workspace_header={:?} pane_header={:?} workspace_summaries={summaries} focused_marked={focused_marked} notices_recorded={notices} last_notice={last_notice:?} shortcuts_fired={shortcuts} shortcuts_installed={installed} drop_indication={indications:?} pane_titles={titles:?} pane_colours={pane_colours:?} pane_cwds={cwds:?} pane_scroll={scrolls:?} {stripe_measured} header_stripe={header_stripe} rejections={rejections:?}",
        slot_summary(&state.store, Scope::AppHeader),
        slot_summary(&state.store, Scope::WorkspaceHeader),
        slot_summary(&state.store, Scope::PaneHeader(workspace.focused)),
    );
}

/// Count terminal widgets actually present under the pane area.
/// The first descendant carrying a CSS class.
fn find_with_class(root: &gtk::Widget, class: &str) -> Option<gtk::Widget> {
    if root.has_css_class(class) {
        return Some(root.clone());
    }
    let mut child = root.first_child();
    while let Some(node) = child {
        if let Some(found) = find_with_class(&node, class) {
            return Some(found);
        }
        child = node.next_sibling();
    }
    None
}

/// A row's name widget: the entry while a rename is in progress, the plain label
/// otherwise.
///
/// Which of the two it is tells a reader both whether a name is being edited and
/// where the name is, so a pointer test can aim at the name in either state —
/// the two occupy the same place, and a test must not have to know which state it
/// is in to find it.
fn find_name_widget(root: &gtk::Widget) -> Option<gtk::Widget> {
    if root.downcast_ref::<gtk::Entry>().is_some() {
        return Some(root.clone());
    }
    if root.has_css_class("workspace-name") {
        return Some(root.clone());
    }
    let mut child = root.first_child();
    while let Some(node) = child {
        if let Some(found) = find_name_widget(&node) {
            return Some(found);
        }
        child = node.next_sibling();
    }
    None
}

/// The palette index named by a widget's colour class.
fn colour_index_of(widget: &gtk::Widget) -> Option<usize> {
    for index in 0..crate::workspace::PALETTE_SIZE {
        if widget.has_css_class(&format!("workspace-colour-{index}")) {
            return Some(index);
        }
    }
    None
}

fn pane_area_widget_count(ctx: &Window) -> usize {
    ctx.pane_area
        .first_child()
        .map(|_| count_panes(ctx.pane_area.upcast_ref()))
        .unwrap_or(0)
}

fn count_panes(widget: &gtk::Widget) -> usize {
    let mut total = usize::from(widget.downcast_ref::<vte::Terminal>().is_some());
    let mut child = widget.first_child();
    while let Some(node) = child {
        total += count_panes(&node);
        child = node.next_sibling();
    }
    total
}

fn toast_widget_count(widget: &gtk::Widget) -> usize {
    let mut count = usize::from(widget.type_().name().starts_with("AdwToast"));
    let mut child = widget.first_child();
    while let Some(node) = child {
        count += toast_widget_count(&node);
        child = node.next_sibling();
    }
    count
}

fn workspace_list_rows(ctx: &Window) -> usize {
    let mut total = 0;
    let mut row = ctx.workspace_list.first_child();
    while let Some(node) = row {
        total += 1;
        row = node.next_sibling();
    }
    total
}

/// One-line description of a slot's current content, for verification.
fn slot_summary(store: &SlotStore, scope: Scope) -> Vec<String> {
    store
        .fragments(scope)
        .iter()
        .map(|f| {
            f.text
                .clone()
                .unwrap_or_else(|| f.icon.clone().unwrap_or_default())
        })
        .collect()
}

/// Run one scripted action, for verification runs.
fn script_widget(name: &str) -> Option<gtk::Widget> {
    fn find(widget: gtk::Widget, name: &str) -> Option<gtk::Widget> {
        if widget.widget_name() == name {
            return Some(widget);
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            child = current.next_sibling();
            if let Some(found) = find(current, name) {
                return Some(found);
            }
        }
        None
    }
    gtk::Window::list_toplevels()
        .into_iter()
        .find_map(|window| find(window, name))
}

/// Show the Preferences page that holds `widget`, as a user would before
/// pressing a control on another tab. Scripts name controls, not pages, so a
/// control on a hidden tab must be revealed first or it cannot take focus.
fn reveal_preferences_page(widget: &gtk::Widget) {
    let Some(page) = widget
        .ancestor(adw::PreferencesPage::static_type())
        .and_then(|page| page.downcast::<adw::PreferencesPage>().ok())
    else {
        return;
    };
    if let Some(window) = widget
        .root()
        .and_then(|root| root.downcast::<adw::PreferencesWindow>().ok())
    {
        window.set_visible_page(&page);
    }
}

fn run_script_step(ctx: &Window, step: &str) {
    // `activate:` presses a named widget in any open window. Test binaries
    // cannot host the audio decoder helper, so a real Preview button press can
    // only be proven from the shipped executable.
    if let Some(name) = step.strip_prefix("activate:") {
        match script_widget(name) {
            Some(widget) => {
                reveal_preferences_page(&widget);
                widget.activate();
            }
            None => eprintln!("among: script widget {name} not found"),
        }
        return;
    }
    // `focus:` hands a named control to the keyboard, so a harness can operate
    // it with real key events during an `await:` pause.
    if let Some(name) = step.strip_prefix("focus:") {
        if !script_widget(name).is_some_and(|widget| {
            reveal_preferences_page(&widget);
            widget.grab_focus()
        }) {
            eprintln!("among: script widget {name} cannot take focus");
        }
        return;
    }
    // `choose-wav:<absolute path>` gives the sound row the path its file dialog
    // would return. A native dialog cannot be driven from a script, and this
    // reaches the same selection, so real-audio checks can still pick a file.
    if let Some(path) = step.strip_prefix("choose-wav:") {
        if !prefs::general::choose_wav(path) {
            eprintln!("among: no Notifications page is open to receive {path}");
        }
        return;
    }
    // `type:` is a script-only form; everything else is a real action name, so
    // the script can drive anything the keyboard can.
    if let Some(command) = step.strip_prefix("type:") {
        type_into_focused_pane(ctx, command.replace('~', " "), step);
        return;
    }
    if let Some(rest) = step.strip_prefix("feed:") {
        // feed:<pane id>:<text>, with `~` standing in for a space. Used to set
        // a title on a pane the user is not focused on.
        let mut parts = rest.splitn(2, ':');
        let pane_id = parts.next().and_then(|p| p.parse::<u64>().ok());
        let text = parts.next().unwrap_or("").replace('~', " ");
        match pane_id {
            Some(raw) => {
                let pane = PaneId(raw);
                let target = ctx.state.borrow().pane(pane).map(|p| p.terminal().clone());
                match target {
                    Some(terminal) => {
                        let mut bytes = text.into_bytes();
                        bytes.push(b'\r');
                        terminal.feed_child(&bytes);
                    }
                    None => eprintln!("among: no pane {raw} for `{step}`"),
                }
            }
            None => eprintln!("among: `{step}` is not feed:<pane>:<text>"),
        }
        selfcheck(ctx, step);
        return;
    }
    if let Some(rest) = step.strip_prefix("scroll:") {
        // scroll:<pane id>:<delta>. The harness cannot produce a touch surface
        // event, so this reaches the same handler a real one does rather than a
        // second path only the test could use. There is deliberately no wheel
        // form: wheel clicks are the library's own, the harness can send a real
        // one, and the library offers no way to ask for one programmatically.
        let mut parts = rest.split(':');
        let pane_id = parts.next().and_then(|p| p.parse::<u64>().ok());
        let delta = parts.next().and_then(|d| d.parse::<f64>().ok());
        match (pane_id, delta) {
            (Some(raw), Some(delta)) => {
                let pane = PaneId(raw);
                match ctx.state.borrow().pane(pane) {
                    Some(widget) => {
                        let cell = widget.cell_height();
                        let adjustment = widget.terminal().vadjustment();
                        let before = adjustment.as_ref().map(|a| a.value());
                        let moved = crate::pane::scroll_terminal(widget.terminal(), cell, delta);
                        // What the step did to the adjustment, in flat fields a
                        // check can read, so a failing scroll run can be read
                        // from the log rather than guessed at.
                        eprintln!(
                            "among[scroll]: pane={raw} delta={delta} cell={cell} moved={moved} \
from={} to={} lower={} upper={} page={}",
                            field(before),
                            field(widget.terminal().vadjustment().as_ref().map(|a| a.value())),
                            field(adjustment.as_ref().map(|a| a.lower())),
                            field(adjustment.as_ref().map(|a| a.upper())),
                            field(adjustment.as_ref().map(|a| a.page_size())),
                        );
                    }
                    None => eprintln!("among: no pane {raw} for `{step}`"),
                }
            }
            _ => eprintln!("among: `{step}` is scroll:<pane>:<delta>"),
        }
        selfcheck(ctx, step);
        return;
    }
    if step == "request-close" {
        // The same call the window's close control makes.
        ctx.window.close();
        selfcheck(ctx, step);
        return;
    }
    if step == "collapse-sidebar" {
        set_sidebar_collapsed(ctx, true);
        selfcheck(ctx, step);
        return;
    }
    if step == "expand-sidebar" {
        set_sidebar_collapsed(ctx, false);
        selfcheck(ctx, step);
        return;
    }
    match shortcuts::parse_action(step) {
        Some(action) => {
            run_action(ctx, action);
            selfcheck(ctx, step);
        }
        None => eprintln!("among: unknown script step `{step}`"),
    }
}

/// One number for a diagnostic line, or `-` when it is not available.
fn field(value: Option<f64>) -> String {
    match value {
        Some(value) => format!("{value:.2}"),
        None => "-".to_string(),
    }
}

/// Feed text to the focused pane's terminal as if it were typed.
fn type_into_focused_pane(ctx: &Window, command: String, step: &str) {
    let focused = ctx.state.borrow().workspaces.active().focused;
    if ctx.state.borrow().pane(focused).is_none() {
        eprintln!("among: no pane for `{step}`");
        return;
    }
    if let Some(pane) = ctx.state.borrow().pane(focused) {
        let mut bytes = command.into_bytes();
        // Carriage return submits the line, exactly as pressing Enter would.
        bytes.push(b'\r');
        pane.terminal().feed_child(&bytes);
    }
    selfcheck(ctx, step);
}

fn rebuild(ctx: &Window) {
    update_plugin_context(&mut ctx.state.borrow_mut());
    invalidate_terminal_menus(ctx);
    rebuild_sidebar(ctx, false);
    rebuild_panes(ctx);
    apply_focus(ctx);
    refresh_slots(ctx);
    selfcheck(ctx, "rebuild");
}

/// Present inside the GApplication action so GTK can apply the activation
/// token supplied by the desktop. Stale targets raise the existing window
/// without changing its workspace, expansion, sidebar or selected terminal.
fn install_desktop_action(ctx: &Window) {
    let Some(application) = ctx.window.application() else {
        return;
    };
    let action = gio::SimpleAction::new(
        "focus-pane",
        Some(&<(String, u64, u64, u64)>::static_variant_type()),
    );
    action.connect_activate({
        let ctx = ctx.handle();
        move |_, parameter| {
            if ctx.state.borrow().session_closing {
                ctx.window.present();
                return;
            }
            let source = parameter.and_then(|target| {
                ctx.state
                    .borrow()
                    .bells
                    .as_ref()?
                    .resolve_desktop_target(target)
            });
            if let Some(source) = source {
                if ctx
                    .state
                    .borrow_mut()
                    .workspaces
                    .focus_notification(PaneId(source.pane()))
                {
                    switch_workspace(&ctx);
                }
            }
            ctx.window.present();
        }
    });
    application.add_action(&action);
}

/// A summary of everything the sidebar shows.
///
/// Cheap to compute and compared before rebuilding: an update that changes
/// nothing visible must not recreate the rows, because the rows are what the
/// user is interacting with.
fn sidebar_signature(state: &AppState) -> String {
    let mut parts = vec![
        format!("collapsed={}", state.sidebar_collapsed),
        format!("active={}", state.workspaces.active_index()),
    ];
    for (index, workspace) in state.workspaces.workspaces().iter().enumerate() {
        parts.push(format!(
            "{index}:{}:{}:{}",
            workspace.name,
            workspace.colour,
            workspace.panes().len()
        ));
        for summary in state.store.summaries(index) {
            parts.push(format!("summary:{:?}", summary.text));
        }
    }
    parts.join("|")
}

/// A summary of what a row is built from, without the name or the active marker.
///
/// A rename ends by putting a name back where it was and moving the marker on rows
/// that already exist, so neither is a reason to build the rows again — and building
/// them would take away the very row a pointer sequence is aimed at. Everything else
/// a row shows — how many panes its workspace has, what plugins have contributed,
/// whether the sidebar is collapsed — comes from the build, so this is what says
/// whether the rows still match the model.
fn sidebar_shape(state: &AppState) -> String {
    let mut parts = vec![format!("collapsed={}", state.sidebar_collapsed)];
    for (index, workspace) in state.workspaces.workspaces().iter().enumerate() {
        parts.push(format!(
            "{index}:{}:{}",
            workspace.colour,
            workspace.panes().len()
        ));
        for summary in state.store.summaries(index) {
            parts.push(format!("summary:{:?}", summary.text));
        }
    }
    parts.join("|")
}

/// Rebuild the sidebar's rows.
///
/// Skipped when nothing the sidebar shows has changed, because the rows are what
/// a pointer is interacting with. `force` says the widgets on screen are known to
/// differ from the model whatever the summary says — true at the end of a rename,
/// where a field stands in for a name and only a rebuild removes it, and where a
/// cancelled or refused rename leaves every value the summary reads exactly as it
/// was.
fn rebuild_sidebar(ctx: &Window, force: bool) {
    let cancelled = {
        let mut state = ctx.state.borrow_mut();
        let invalid = state.workspace_drag.as_ref().is_some_and(|drag| {
            !drag.valid(
                &state.workspaces,
                state.workspace_order_revision,
                state.sidebar_collapsed,
            ) || state.session_closing
                || state.exiting
        });
        if invalid {
            state.workspace_drag = None;
        }
        invalid
    };
    let pane_cancelled = {
        let mut state = ctx.state.borrow_mut();
        let invalid = state.pane_drag.as_ref().is_some_and(|drag| {
            !drag.valid(
                &state.workspaces,
                state.workspace_order_revision,
                state.sidebar_collapsed,
                &state.exited,
            ) || state.session_closing
                || state.exiting
        });
        if invalid {
            state.pane_drag = None;
        }
        invalid
    };
    let force = force || cancelled || pane_cancelled;
    if pane_cancelled {
        clear_pane_drop_indicator(ctx);
    }
    if ctx.state.borrow().workspace_drag.is_none() {
        let source = ctx.workspace_drag_source.borrow_mut().take();
        if let Some(source) = source {
            source.drag_cancel();
        }
    }
    {
        let state = ctx.state.borrow();
        if state.workspace_drag.is_some() {
            return;
        }
        // A live pane drag owns the rows until it ends, so a plugin refresh
        // cannot take away the entry the pointer is over.
        if state.pane_drag.is_some() {
            return;
        }
        // An in-progress rename owns the sidebar's widgets until it finishes.
        if state.renaming.is_some() {
            return;
        }
        if !force && sidebar_signature(&state) == state.sidebar_signature {
            // Nothing the sidebar shows has changed, so leave its widgets alone.
            return;
        }
    }
    while let Some(child) = ctx.workspace_list.first_child() {
        ctx.workspace_list.remove(&child);
    }
    // Everything the rows need is collected before any widget is built, so the
    // state is not borrowed while closures that borrow it are created.
    struct RowPlan {
        reference: u64,
        name: String,
        colour: usize,
        panes: usize,
        summaries: Vec<(Option<String>, Option<String>)>,
    }
    let (active, collapsed, plan): (usize, bool, Vec<RowPlan>) = {
        let state = ctx.state.borrow();
        let plan = state
            .workspaces
            .workspaces()
            .iter()
            .enumerate()
            .map(|(index, workspace)| RowPlan {
                reference: workspace.reference,
                name: workspace.name.clone(),
                colour: workspace.colour,
                panes: workspace.panes().len(),
                summaries: state
                    .store
                    .summaries(index)
                    .into_iter()
                    .map(|summary| (summary.text.clone(), summary.icon.clone()))
                    .collect(),
            })
            .collect();
        (
            state.workspaces.active_index(),
            state.sidebar_collapsed,
            plan,
        )
    };

    for (index, row_plan) in plan.iter().enumerate() {
        let reference = row_plan.reference;
        let row = gtk::ListBoxRow::new();
        row.add_css_class("workspace-entry");
        if index == active {
            row.add_css_class("active-workspace");
        }
        // Clicking a row activates its workspace; renaming is handled on the
        // name itself so a click on the rest of the row still switches.
        row.set_activatable(true);

        let content = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        content.add_css_class("workspace-row");

        // The colour is a stripe rather than a background: terminal output uses
        // colour to mean something, and tinting behind it would both reduce
        // legibility and read as application state.
        let stripe = gtk::Box::new(gtk::Orientation::Vertical, 0);
        stripe.add_css_class("workspace-stripe");
        stripe.add_css_class(&colour_class(row_plan.colour));
        content.append(&stripe);

        if collapsed {
            let icon = terminal_icon();
            content.append(&icon);

            let count = gtk::Label::new(Some(&row_plan.panes.to_string()));
            count.add_css_class("workspace-strip-count");
            content.append(&count);
            // TEMPORARY probe: an icon whose rendering is known, next to the
            // strip's icon, so a broken glyph can be told from a real one.
        } else {
            let name = name_label(&row_plan.name, row_plan.colour);
            content.append(&name);
            let count = gtk::Label::new(Some(&row_plan.panes.to_string()));
            count.add_css_class("workspace-terminal-count");
            content.append(&count);

            // Double-clicking the entry starts editing it. The list box claims the
            // pointer sequence, so the gesture belongs on the row rather than on a
            // widget inside it. The first press is left alone: that is the click
            // that switches workspaces, and claiming it would stop the entry from
            // ever being used to switch.
            let entry_click = gtk::GestureClick::new();
            entry_click.set_propagation_phase(gtk::PropagationPhase::Capture);
            entry_click.connect_pressed({
                let content = content.clone();
                let target = ctx.handle();
                move |gesture, presses, x, y| {
                    if gesture
                        .widget()
                        .is_some_and(|widget| crate::pane::button_at(&widget, x, y))
                    {
                        return;
                    }
                    if presses < 2 {
                        // The first press of a sequence is the click that switches
                        // workspaces. Any press after it is a further click in the
                        // same sequence, which for a person is still the second click
                        // of a double-click — the count reaches three only when the
                        // clicks come faster than the threshold, and then the editor
                        // should still open rather than nothing happening.
                        return;
                    }
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                    // The name and the colour are read now, not held from the row's
                    // build: the row outlives them, since a rename ends by putting a
                    // new name back into the row rather than building a new row.
                    let (name, colour) = {
                        let state = target.state.borrow();
                        match state.workspaces.workspaces().get(index) {
                            Some(workspace) if workspace.reference == reference => {
                                (workspace.name.clone(), workspace.colour)
                            }
                            _ => return,
                        }
                    };
                    let revision = target.state.borrow().workspace_order_revision;
                    target.state.borrow_mut().renaming = Some(index);
                    // The field is opened once the click sequence has finished:
                    // ListBox takes focus back while the sequence is still live,
                    // which would pull the entry straight back out of editing.
                    let target = target.clone();
                    let content = content.clone();
                    glib::idle_add_local_once(move || {
                        let valid = {
                            let state = target.state.borrow();
                            workspace_target_is_current(
                                &state.workspaces,
                                index,
                                reference,
                                revision,
                                state.workspace_order_revision,
                            )
                        };
                        if !valid {
                            target.state.borrow_mut().renaming = None;
                            rebuild_sidebar(&target, true);
                            return;
                        }
                        if let Err(problem) = Rename::begin(&target, index, &content, &name, colour)
                        {
                            eprintln!("among: workspace {index} cannot be renamed: {problem}");
                        }
                    });
                }
            });
            row.add_controller(entry_click);

            // Plugin summaries sit beside the name rather than replacing it, so
            // several plugins can contribute at once.
            for (text, icon) in &row_plan.summaries {
                if let Some(text) = text {
                    let label = gtk::Label::new(Some(text));
                    label.add_css_class("workspace-summary");
                    content.append(&label);
                }
                if let Some(icon) = icon {
                    let image = gtk::Image::from_icon_name(icon);
                    image.set_pixel_size(14);
                    content.append(&image);
                }
            }
        }

        row.set_child(Some(&content));
        install_workspace_drag_source(ctx, &row, index, reference);
        ctx.workspace_list.append(&row);
    }

    if let Some(row) = ctx.workspace_list.row_at_index(active as i32) {
        // Selection is set without rebuilding, so a double-click on the active
        // workspace is not interrupted by the list being replaced.
        ctx.workspace_list.select_row(Some(&row));
    }
    let signature = {
        // Bound explicitly: a temporary borrow in a `let` lives to the end of
        // the block, which would collide with the borrow below.
        let state = ctx.state.borrow();
        sidebar_signature(&state)
    };
    let shape = {
        let state = ctx.state.borrow();
        sidebar_shape(&state)
    };
    let mut state = ctx.state.borrow_mut();
    state.sidebar_signature = signature;
    state.sidebar_shape = shape;
}

// attention changes in place, including during rename; rebuilding a row here
// would cancel a pointer/key sequence and could falsely focus a terminal.
fn present_attention(ctx: &Window) {
    let state = ctx.state.borrow();
    let Some(bells) = &state.bells else {
        return;
    };
    let motion =
        gtk::Settings::default().is_some_and(|settings| settings.is_gtk_enable_animations());
    for (id, pane) in &state.panes {
        pane.present_attention(bells.attention(id.0), motion);
    }
    for (index, workspace) in state.workspaces.workspaces().iter().enumerate() {
        let Some(row) = ctx.workspace_list.row_at_index(index as i32) else {
            continue;
        };
        let aggregate = bells.aggregate(workspace.panes().into_iter().map(|id| id.0));
        let label = format!(
            "{}, {} terminals, {} unread bells",
            workspace.name,
            workspace.panes().len(),
            aggregate.unread_panes
        );
        row.update_property(&[gtk::accessible::Property::Label(&label)]);
        row.set_tooltip_text(Some(&label));
        fn update(widget: &gtk::Widget, unread: bool, pulse: bool) {
            if widget.has_css_class("workspace-stripe") {
                // the row's stripe is the indicator: thicker while any terminal
                // of the workspace is unread, and pulsing when motion is allowed.
                if unread {
                    widget.add_css_class("notification-unread");
                } else {
                    widget.remove_css_class("notification-unread");
                }
                if pulse {
                    widget.add_css_class("notification-pulse");
                } else {
                    widget.remove_css_class("notification-pulse");
                }
            }
            let mut child = widget.first_child();
            while let Some(widget) = child {
                update(&widget, unread, pulse);
                child = widget.next_sibling();
            }
        }
        update(
            row.upcast_ref(),
            aggregate.unread_panes != 0,
            aggregate.pulsing && motion,
        );
    }
}

fn clear_workspace_drop_indicator(ctx: &Window) {
    let mut child = ctx.workspace_list.first_child();
    while let Some(row) = child {
        row.remove_css_class("workspace-drop-before");
        row.remove_css_class("workspace-drop-after");
        child = row.next_sibling();
    }
}

fn clear_pane_drop_indicator(ctx: &Window) {
    let mut child = ctx.workspace_list.first_child();
    while let Some(row) = child {
        row.remove_css_class("workspace-pane-target");
        child = row.next_sibling();
    }
}

/// Release a pane drag and flush the sidebar work it held back.
fn finish_pane_drag(ctx: &Window, refresh: bool) {
    let active = ctx.state.borrow_mut().pane_drag.take().is_some();
    clear_pane_drop_indicator(ctx);
    if active && refresh {
        let target = ctx.handle();
        // The native drag may still be unwinding inside GTK; rebuilding rows
        // here would remove the widgets it is finishing with.
        glib::idle_add_local_once(move || {
            rebuild_sidebar(&target, false);
            apply_focus(&target);
        });
    }
}

fn refresh_after_workspace_drag(ctx: &Window) {
    ctx.workspace_drag_source.borrow_mut().take();
    clear_workspace_drop_indicator(ctx);
    let target = ctx.handle();
    // GTK still owns the source during drag-end/drop. removing it in the signal
    // callback would invalidate the native drag while GTK is unwinding it.
    glib::idle_add_local_once(move || {
        rebuild_sidebar(&target, true);
        apply_focus(&target);
    });
}

fn finish_workspace_drag(ctx: &Window, token: &str) {
    let matches = ctx
        .state
        .borrow()
        .workspace_drag
        .as_ref()
        .is_some_and(|drag| drag.token == token);
    if matches {
        ctx.state.borrow_mut().workspace_drag = None;
        refresh_after_workspace_drag(ctx);
    }
}

fn remap_summary_clocks(
    clocks: &mut std::collections::BTreeMap<(usize, String), u64>,
    movement: crate::workspace::WorkspaceMove,
) {
    *clocks = std::mem::take(clocks)
        .into_keys()
        .map(|(index, source)| ((movement.remap(index), source), 0))
        .collect();
}

fn preview_workspace_drop(ctx: &Window, x: f64, y: f64) -> bool {
    clear_workspace_drop_indicator(ctx);
    let valid = {
        let state = ctx.state.borrow();
        state.workspace_drag.as_ref().is_some_and(|drag| {
            drag.valid(
                &state.workspaces,
                state.workspace_order_revision,
                state.sidebar_collapsed,
            ) && !state.session_closing
                && !state.exiting
        })
    };
    if !valid {
        return false;
    }
    let Some(point) = ctx.sidebar_scroller.compute_point(
        &ctx.workspace_list,
        &gtk::graphene::Point::new(x as f32, y as f32),
    ) else {
        return false;
    };
    let count = ctx.state.borrow().workspaces.len();
    let (gap, indicator) = if let Some(row) = ctx.workspace_list.row_at_y(point.y() as i32) {
        let index = row.index().max(0) as usize;
        let Some(bounds) = row.compute_bounds(&ctx.workspace_list) else {
            return false;
        };
        let after = point.y() >= bounds.y() + bounds.height() / 2.0;
        (index + usize::from(after), Some((row, after)))
    } else if let Some(row) = ctx
        .workspace_list
        .row_at_index(count.saturating_sub(1) as i32)
    {
        (count, Some((row, true)))
    } else {
        return false;
    };
    if let Some(drag) = ctx.state.borrow_mut().workspace_drag.as_mut() {
        drag.target = Some(gap);
        drag.pointer = Some((x, y));
    }
    if let Some((row, after)) = indicator {
        row.add_css_class(if after {
            "workspace-drop-after"
        } else {
            "workspace-drop-before"
        });
    }
    true
}

fn install_workspace_drag_source(
    ctx: &Window,
    row: &gtk::ListBoxRow,
    index: usize,
    reference: u64,
) {
    let source = gtk::DragSource::new();
    let transaction = Rc::new(RefCell::new(None::<String>));
    source.set_actions(gtk::gdk::DragAction::MOVE);
    source.connect_prepare({
        let target = ctx.handle();
        let transaction = transaction.clone();
        move |source, _, _| {
            let mut state = target.state.borrow_mut();
            if !state.session_ready
                || state.session_closing
                || state.exiting
                || state.renaming.is_some()
                || !state
                    .workspaces
                    .workspaces()
                    .get(index)
                    .is_some_and(|w| w.reference == reference)
            {
                return None;
            }
            let drag = WorkspaceDrag::new(
                &state.workspaces,
                state.workspace_order_revision,
                index,
                state.sidebar_collapsed,
            )?;
            *transaction.borrow_mut() = Some(drag.token.clone());
            let value = drag.to_value();
            state.workspace_drag = Some(drag);
            *target.workspace_drag_source.borrow_mut() = Some(source.clone());
            Some(gtk::gdk::ContentProvider::for_value(&value))
        }
    });
    source.connect_drag_begin({
        let target = ctx.handle();
        move |_, _| {
            mark_active_row(&target);
            let Some(token) = target
                .state
                .borrow()
                .workspace_drag
                .as_ref()
                .map(|drag| drag.token.clone())
            else {
                return;
            };
            let target = target.clone();
            glib::timeout_add_local(Duration::from_millis(35), move || {
                let pointer = {
                    let state = target.state.borrow();
                    let Some(drag) = state
                        .workspace_drag
                        .as_ref()
                        .filter(|drag| drag.token == token)
                    else {
                        return glib::ControlFlow::Break;
                    };
                    drag.pointer
                };
                if let Some((x, y)) = pointer {
                    let height = f64::from(target.sidebar_scroller.height());
                    let delta = if y < 28.0 {
                        -12.0
                    } else if y > height - 28.0 {
                        12.0
                    } else {
                        0.0
                    };
                    if delta != 0.0 {
                        let adjustment = target.sidebar_scroller.vadjustment();
                        adjustment.set_value((adjustment.value() + delta).clamp(
                            adjustment.lower(),
                            (adjustment.upper() - adjustment.page_size()).max(adjustment.lower()),
                        ));
                        preview_workspace_drop(&target, x, y);
                    }
                }
                glib::ControlFlow::Continue
            });
        }
    });
    source.connect_drag_end({
        let target = ctx.handle();
        let transaction = transaction.clone();
        move |_, _, _| {
            if let Some(token) = transaction.borrow_mut().take() {
                finish_workspace_drag(&target, &token);
            }
        }
    });
    source.connect_drag_cancel({
        let target = ctx.handle();
        move |_, _, _| {
            // GTK may clear content before reporting an unsuccessful drop.
            if let Some(token) = transaction.borrow_mut().take() {
                finish_workspace_drag(&target, &token);
            }
            false
        }
    });
    row.add_controller(source);
}

fn install_workspace_drop_target(ctx: &Window) {
    let drop = gtk::DropTarget::new(WorkspaceDrag::static_type(), gtk::gdk::DragAction::MOVE);
    drop.set_preload(true);
    drop.connect_enter({
        let target = ctx.handle();
        move |_, x, y| {
            if preview_workspace_drop(&target, x, y) {
                gtk::gdk::DragAction::MOVE
            } else {
                gtk::gdk::DragAction::empty()
            }
        }
    });
    drop.connect_motion({
        let target = ctx.handle();
        move |_, x, y| {
            if preview_workspace_drop(&target, x, y) {
                gtk::gdk::DragAction::MOVE
            } else {
                gtk::gdk::DragAction::empty()
            }
        }
    });
    drop.connect_leave({
        let target = ctx.handle();
        move |_| {
            clear_workspace_drop_indicator(&target);
            if let Some(drag) = target.state.borrow_mut().workspace_drag.as_mut() {
                drag.target = None;
                drag.pointer = None;
            }
        }
    });
    drop.connect_drop({
        let target = ctx.handle();
        move |_, value, x, y| {
            let Ok(payload) = value.get::<WorkspaceDrag>() else {
                return false;
            };
            if !preview_workspace_drop(&target, x, y) {
                return false;
            }
            let movement = {
                let mut state = target.state.borrow_mut();
                let Some(drag) = state
                    .workspace_drag
                    .as_ref()
                    .filter(|drag| drag.accepts(&payload))
                else {
                    return false;
                };
                let Some(gap) = drag.target else {
                    return false;
                };
                let source = drag.source;
                state.workspaces.reorder(source, gap)
            };
            if let Some(movement) = movement {
                let mut clocks = target.summary_requested.borrow_mut();
                remap_summary_clocks(&mut clocks, movement);
                std::mem::drop(clocks);
                update_plugin_context(&mut target.state.borrow_mut());
                refresh_slots(&target);
                refresh_after_workspace_drag(&target);
            } else {
                finish_workspace_drag(&target, &payload.token);
            }
            true
        }
    });
    ctx.sidebar_scroller.add_controller(drop);
}

/// The orientation a pane would use when inserted after a workspace's last pane.
///
/// This is the same rule a manual split uses: the destination pane's own shape,
/// not the window's. A background workspace has no live widget allocation, so
/// the tree and pane area are enough to answer.
fn pane_drop_orientation(
    workspaces: &WorkspaceSet,
    target: u64,
    area: (i32, i32),
) -> Option<crate::tree::Orientation> {
    let workspace = workspaces
        .workspaces()
        .iter()
        .find(|workspace| workspace.reference == target)?;
    let last = *workspace.panes().last()?;
    let (width, height) =
        crate::size::pane_box(&workspace.nodes, area.0, area.1, last).unwrap_or((0, 0));
    Some(crate::tree::auto_orientation(width, height))
}

/// Resolve the workspace row under a pane drag and show it as the destination.
///
/// The source workspace is not a destination: dropping there would either split
/// a pane with itself or silently reorder the workspace's own layout, and the
/// gesture is defined as a move between projects.
fn preview_pane_drop(ctx: &Window, x: f64, y: f64) -> Option<u64> {
    clear_pane_drop_indicator(ctx);
    let source = {
        let state = ctx.state.borrow();
        let drag = state.pane_drag.as_ref()?;
        if !drag.valid(
            &state.workspaces,
            state.workspace_order_revision,
            state.sidebar_collapsed,
            &state.exited,
        ) || state.session_closing
            || state.exiting
        {
            return None;
        }
        drag.source
    };
    let point = ctx.sidebar_scroller.compute_point(
        &ctx.workspace_list,
        &gtk::graphene::Point::new(x as f32, y as f32),
    )?;
    let Some(row) = ctx.workspace_list.row_at_y(point.y() as i32) else {
        if let Some(drag) = ctx.state.borrow_mut().pane_drag.as_mut() {
            drag.target = None;
        }
        return None;
    };
    // A row that is not attached to the list reports -1; it names no workspace,
    // and clamping it would silently target the first one.
    let Ok(index) = usize::try_from(row.index()) else {
        if let Some(drag) = ctx.state.borrow_mut().pane_drag.as_mut() {
            drag.target = None;
        }
        return None;
    };
    let reference = {
        let state = ctx.state.borrow();
        state.workspaces.workspaces().get(index)?.reference
    };
    if reference == source {
        if let Some(drag) = ctx.state.borrow_mut().pane_drag.as_mut() {
            drag.target = None;
        }
        return None;
    }
    row.add_css_class("workspace-pane-target");
    if let Some(drag) = ctx.state.borrow_mut().pane_drag.as_mut() {
        drag.target = Some(reference);
    }
    Some(reference)
}

fn install_pane_drop_target(ctx: &Window) {
    let drop = gtk::DropTarget::new(PaneDrag::static_type(), gtk::gdk::DragAction::MOVE);
    drop.set_preload(true);
    drop.connect_enter({
        let target = ctx.handle();
        move |_, x, y| {
            if preview_pane_drop(&target, x, y).is_some() {
                gtk::gdk::DragAction::MOVE
            } else {
                gtk::gdk::DragAction::empty()
            }
        }
    });
    drop.connect_motion({
        let target = ctx.handle();
        move |_, x, y| {
            if preview_pane_drop(&target, x, y).is_some() {
                gtk::gdk::DragAction::MOVE
            } else {
                gtk::gdk::DragAction::empty()
            }
        }
    });
    drop.connect_leave({
        let target = ctx.handle();
        move |_| {
            clear_pane_drop_indicator(&target);
            if let Some(drag) = target.state.borrow_mut().pane_drag.as_mut() {
                drag.target = None;
            }
        }
    });
    drop.connect_drop({
        let target = ctx.handle();
        move |_, value, x, y| {
            let Ok(payload) = value.get::<PaneDrag>() else {
                finish_pane_drag(&target, true);
                return false;
            };
            let Some(destination) = preview_pane_drop(&target, x, y) else {
                finish_pane_drag(&target, true);
                return false;
            };
            let prepared = {
                let state = target.state.borrow();
                state
                    .pane_drag
                    .as_ref()
                    .filter(|drag| drag.accepts(&payload) && drag.target == Some(destination))
                    .and_then(|drag| {
                        pane_drop_orientation(
                            &state.workspaces,
                            destination,
                            (target.pane_area.width(), target.pane_area.height()),
                        )
                        .map(|orientation| (drag.source, drag.pane, orientation))
                    })
            };
            let Some((source, pane, orientation)) = prepared else {
                finish_pane_drag(&target, true);
                return false;
            };
            let movement = {
                let mut state = target.state.borrow_mut();
                // The drop is committed now; on_drag_end must not treat this as
                // a cancelled gesture and flush a second rebuild.
                state.pane_drag = None;
                state
                    .workspaces
                    .move_pane_between(source, destination, pane, orientation)
            };
            let Some(movement) = movement else {
                finish_pane_drag(&target, true);
                return false;
            };
            clear_pane_drop_indicator(&target);
            if movement.source_closed {
                // Summary request clocks are keyed by workspace index, and the
                // closed source shifts every later index; stale clocks would
                // delay the summary of whichever workspace took its place.
                target.summary_requested.borrow_mut().clear();
                prune_panes(&target);
            } else {
                update_plugin_context(&mut target.state.borrow_mut());
            }
            let refresh = target.handle();
            // GTK still owns the source pane's header inside this signal. The
            // model has moved, but rebuilding the pane area now would destroy
            // the widget GTK is finishing with.
            glib::idle_add_local_once(move || {
                update_plugin_context(&mut refresh.state.borrow_mut());
                rebuild_sidebar(&refresh, true);
                rebuild_panes(&refresh);
                apply_focus(&refresh);
                refresh_slots(&refresh);
                let focused = refresh.handle();
                glib::idle_add_local_once(move || apply_focus(&focused));
            });
            true
        }
    });
    ctx.sidebar_scroller.add_controller(drop);
}

/// Show a workspace that is already in the model.
///
/// Only the marked row and the pane area change; the sidebar's widgets are left
/// alone so a click sequence on an entry is not interrupted.
fn switch_workspace(ctx: &Window) {
    update_plugin_context(&mut ctx.state.borrow_mut());
    mark_active_row(ctx);
    rebuild_panes(ctx);
    apply_focus(ctx);
    refresh_slots(ctx);
}

/// Move the active marker to the workspace the model says is active.
fn mark_active_row(ctx: &Window) {
    let active = ctx.state.borrow().workspaces.active_index();
    let mut row = ctx.workspace_list.first_child();
    let mut index = 0usize;
    while let Some(node) = row {
        if let Some(list_row) = node.downcast_ref::<gtk::ListBoxRow>() {
            if index == active {
                list_row.add_css_class("active-workspace");
            } else {
                list_row.remove_css_class("active-workspace");
            }
        }
        index += 1;
        row = node.next_sibling();
    }
    if let Some(row) = ctx.workspace_list.row_at_index(active as i32) {
        ctx.workspace_list.select_row(Some(&row));
    }
}

/// A terminal glyph, drawn rather than taken from the icon theme.
///
/// The obvious icon for this reports as available and still paints GTK's
/// missing-image placeholder on current Adwaita, because the file lives in a
/// legacy directory GTK will not load. A strip entry has to show a terminal on
/// every system, so the few lines it takes to draw one are cheaper than an icon
/// that may or may not resolve.
///
/// The stroke colour is a mid grey chosen to stay readable on both window
/// backgrounds rather than one read from the theme: the stylesheet API that
/// would give a widget its CSS colour is deprecated, and guessing at the scheme
/// from the settings is unreliable. At #8b8b8b the contrast is 3.6:1 against a
/// light window and 4.3:1 against a dark one, so the glyph is legible either way.
fn terminal_icon() -> gtk::Widget {
    const GLYPH: &str = "#8b8b8b";
    let area = gtk::DrawingArea::builder()
        .content_width(16)
        .content_height(14)
        .valign(gtk::Align::Center)
        .build();
    area.add_css_class("workspace-strip-icon");
    area.set_draw_func(move |area, cr, _width, _height| {
        let Ok(colour) = gtk::gdk::RGBA::parse(GLYPH) else {
            return;
        };
        cr.set_source_rgba(
            f64::from(colour.red()),
            f64::from(colour.green()),
            f64::from(colour.blue()),
            f64::from(colour.alpha()),
        );
        let width = f64::from(area.width());
        let height = f64::from(area.height());
        let line = 1.2;
        cr.set_line_width(line);
        cr.rectangle(line / 2.0, line / 2.0, width - line, height - line);
        // cairo reports a failed stroke as a Result; a draw callback has
        // nowhere to report it, and a stroke over a rectangle this simple does
        // not fail in practice.
        let _ = cr.stroke();

        // The prompt: a chevron and an underscore, which together read as a
        // shell at this size.
        cr.move_to(width * 0.26, height * 0.36);
        cr.line_to(width * 0.44, height * 0.50);
        cr.line_to(width * 0.26, height * 0.64);
        let _ = cr.stroke();
        cr.move_to(width * 0.52, height * 0.64);
        cr.line_to(width * 0.74, height * 0.64);
        let _ = cr.stroke();
    });
    area.upcast()
}

/// The CSS class carrying a workspace's colour.
fn colour_class(colour: usize) -> String {
    format!(
        "workspace-colour-{}",
        colour % crate::workspace::PALETTE_SIZE
    )
}

/// The name of a workspace, editable in place on double-click.
///
/// In place rather than a dialog: the name lives in the list, and a modal for a
/// one-word change interrupts the work being done in the terminal.
///
/// A plain label, deliberately. An editable label starts editing on a single
/// click and claims that pointer sequence for itself, which is what made
/// switching to a workspace and renaming it fight over the same click.
fn name_label(name: &str, colour: usize) -> gtk::Label {
    let label = gtk::Label::new(Some(name));
    label.add_css_class("workspace-name");
    label.set_hexpand(true);
    label.set_halign(gtk::Align::Start);
    // The colour class goes on the name too, so the entry reads as one thing
    // when the stripe is thin, and so the renamed row keeps its workspace's
    // colour while it is being typed into.
    label.add_css_class(&colour_class(colour));
    label
}

/// One in-place rename: the field, what it was opened with, and how it ends.
///
/// The widgets are held here rather than in the closures that react to keys and
/// focus, because ending a rename has to put them back — and has to be able to tell
/// whether it can.
struct Rename {
    /// The workspace whose name is being edited.
    index: usize,
    reference: u64,
    revision: u64,
    /// The name the field was opened with.
    ///
    /// A workspace that no longer carries it is not this rename's business: closing
    /// a workspace moves every row after it, so an index that was right when the
    /// field opened can name a different workspace by the time it is applied.
    opened: String,
    /// The workspace's colour, so the name that comes back looks the same.
    colour: usize,
    /// The row's content box, where the field stands in for the name.
    content: gtk::Box,
    /// The field itself.
    entry: gtk::Entry,
    /// Set once the rename has ended, so the first ending is the only one.
    ///
    /// A focus change follows the very act of removing the field, so without this
    /// every ending would be followed by a second one.
    ended: std::cell::Cell<bool>,
}

impl Rename {
    /// Put an entry in place of a name label, holding the name, and focus it.
    ///
    /// The entry carries the colour class the label had, so a rename looks like the
    /// same row being edited rather than a different widget appearing in it.
    fn begin(
        ctx: &Window,
        index: usize,
        content: &gtk::Box,
        name: &str,
        colour: usize,
    ) -> Result<(), String> {
        let reference = ctx
            .state
            .borrow()
            .workspaces
            .workspaces()
            .get(index)
            .map(|workspace| workspace.reference)
            .ok_or_else(|| "workspace no longer exists".to_string())?;
        // Which widget to replace is looked up now, not held from the row's build: a
        // rename that has already ended puts a fresh label back, and this click is
        // meant to edit whatever the row is showing at this moment.
        let label = find_name_widget(content.upcast_ref())
            .and_then(|widget| widget.downcast::<gtk::Label>().ok())
            .ok_or_else(|| format!("workspace {index} has no name to edit"))?;
        let entry = gtk::Entry::new();
        entry.set_text(name);
        entry.add_css_class("workspace-name");
        entry.add_css_class(&colour_class(colour));
        entry.set_hexpand(true);
        entry.set_halign(gtk::Align::Start);

        let rename = std::rc::Rc::new(Rename {
            index,
            reference,
            revision: ctx.state.borrow().workspace_order_revision,
            opened: name.to_string(),
            colour,
            content: content.clone(),
            entry: entry.clone(),
            ended: std::cell::Cell::new(false),
        });

        // One rename, three endings: Enter applies, Escape cancels, and focus leaving
        // the field applies what was typed.
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        keys.connect_key_pressed({
            let target = ctx.handle();
            let rename = rename.clone();
            move |_, key, _, _| {
                use gtk::gdk;
                let confirm = key == gdk::Key::Return || key == gdk::Key::KP_Enter;
                let cancel = key == gdk::Key::Escape;
                if !confirm && !cancel {
                    return gtk::glib::Propagation::Proceed;
                }
                rename.finish(&target, confirm);
                gtk::glib::Propagation::Stop
            }
        });
        entry.add_controller(keys);

        let focus = gtk::EventControllerFocus::new();
        focus.connect_leave({
            let target = ctx.handle();
            let rename = rename.clone();
            move |_| rename.finish(&target, true)
        });
        entry.add_controller(focus);

        // The entry takes the label's place rather than the row's last position, so a
        // pointer aimed at the name finds the field exactly where the text was. GTK4
        // has no call that swaps two children outright.
        content.append(&entry);
        content.reorder_child_after(&entry, Some(&label));
        label.unparent();
        entry.grab_focus();
        entry.select_region(0, -1);
        Ok(())
    }

    /// End the rename: apply or keep the name, then take the field away.
    ///
    /// Shared by every ending, so a rename ends the same way however it was finished.
    fn finish(&self, ctx: &Window, confirm: bool) {
        if self.ended.replace(true) {
            return;
        }
        let typed = self.entry.text().to_string();
        let mut state = ctx.state.borrow_mut();
        let known = workspace_target_is_current(
            &state.workspaces,
            self.index,
            self.reference,
            self.revision,
            state.workspace_order_revision,
        );
        if confirm && known {
            state.workspaces.rename_at(self.index, &self.opened, &typed);
        }
        let name = state
            .workspaces
            .workspaces()
            .get(self.index)
            .map(|workspace| workspace.name.clone());
        // The field only ever stands for a name, so a rename that changed nothing
        // else leaves rows that still match the model — and rebuilding them would
        // replace the row a pointer sequence is halfway through aiming at. Anything
        // that did change while the field was open — a workspace added or removed, a
        // plugin's contribution, the sidebar collapsed — is only visible in rows built
        // again, as is a workspace that is no longer there to have a name.
        let rows_match = known && sidebar_shape(&state) == state.sidebar_shape;
        state.renaming = None;
        if rows_match {
            let signature = sidebar_signature(&state);
            let shape = sidebar_shape(&state);
            state.sidebar_signature = signature;
            state.sidebar_shape = shape;
        }
        drop(state);

        // The name is applied above, in the model, as the keystroke or click happens;
        // the field is only taken away once the event that ended the rename is over.
        // Removing a widget from the tree while GTK is still working through the focus
        // change that brought the rename to an end leaves it holding a widget that is
        // no longer there, and the next thing it asks about that widget is a crash.
        let target = ctx.handle();
        let content = self.content.clone();
        let entry = self.entry.clone();
        let colour = self.colour;
        let name = name.unwrap_or_default();
        glib::idle_add_local_once(move || {
            if rows_match {
                restore_row_name(&target, &content, &entry, &name, colour);
            } else {
                rebuild_sidebar(&target, true);
            }
            // The terminal is what takes the keyboard back: a rename ends with the
            // field gone, and nothing else here would.
            apply_focus(&target);
        });
    }
}

/// Put a row's plain name back where its field was.
///
/// The row may no longer be the one on screen — a plugin's update that arrived after
/// the rename could have rebuilt the sidebar — and then the row that is there already
/// shows the name, and this field is no longer part of anything.
fn restore_row_name(
    ctx: &Window,
    content: &gtk::Box,
    entry: &gtk::Entry,
    name: &str,
    colour: usize,
) {
    if entry.parent().as_ref() != Some(content.upcast_ref()) {
        return;
    }
    // The marker moves on the rows that are already there, which is what a rebuild
    // would have done for them.
    mark_active_row(ctx);
    let label = name_label(name, colour);
    content.append(&label);
    content.reorder_child_after(&label, Some(entry));
    entry.unparent();
}

fn rebuild_panes(ctx: &Window) {
    // Split, zoom and drag can rebuild panes without the full workspace rebuild.
    // Invalidate invocation tokens before reparenting any persistent terminal.
    invalidate_terminal_menus(ctx);
    // The paneds this drag refers to are about to be destroyed; a hint for a
    // divider that no longer exists would outlive its own gesture.
    ctx.divider_drag.borrow_mut().take();
    // A press recorded against the old layout must not pair with a press on a
    // divider in the new one: the paths can match while the splits differ.
    ctx.divider_press.borrow_mut().take();
    ctx.resize_hint.set_visible(false);
    let generation = ctx.state.borrow().layout_generation.wrapping_add(1);
    ctx.state.borrow_mut().layout_generation = generation;
    while let Some(child) = ctx.pane_area.first_child() {
        ctx.pane_area.remove(&child);
    }
    ctx.paneds.borrow_mut().clear();

    let zoomed = ctx.state.borrow().workspaces.active().zoomed;
    // Only the panes actually on screen are rebuilt; a zoomed workspace shows
    // one, and the tree behind it is untouched.
    let ids = ctx.state.borrow().workspaces.active().visible_panes();
    for id in &ids {
        ensure_pane(ctx, *id);
    }

    // A zoomed workspace renders only the zoomed pane; the tree is untouched,
    // so restoring the layout needs no reconstruction.
    if ctx.state.borrow().workspaces.active().is_zoomed() {
        if let Some(pane) = zoomed {
            if let Some(widget) = ctx.state.borrow().pane(pane) {
                let store = ctx.state.borrow().store.clone();
                let colour = ctx.state.borrow().workspaces.active().colour;
                let restore = Rc::new({
                    let ctx = ctx.handle();
                    move || restore_expanded(&ctx, pane, generation)
                });
                ctx.pane_area
                    .append(&widget.build_container(&store, colour, Some(restore)));
                return;
            }
        }
    }

    let tree = ctx.state.borrow().workspaces.active().nodes.clone();
    let colour = ctx.state.borrow().workspaces.active().colour;
    let area = (ctx.pane_area.width(), ctx.pane_area.height());
    ctx.pane_area
        .append(&build_node(ctx, &tree, &mut Vec::new(), colour, area));
}

fn apply_focus(ctx: &Window) {
    let focused = ctx.state.borrow().workspaces.active().focused;
    let ids = ctx.state.borrow().workspaces.active().panes();
    for id in ids {
        if let Some(pane) = ctx.state.borrow().pane(id) {
            pane.set_focused(id == focused);
        }
    }
}

/// Create a pane widget for an id if it does not exist yet.
fn ensure_pane(ctx: &Window, id: PaneId) {
    {
        let state = ctx.state.borrow();
        if state.panes.contains_key(&id) {
            return;
        }
    }

    let signals = PaneSignals {
        menu: Some(crate::context_menu::Callbacks {
            prepare: Rc::new({
                let ctx = ctx.handle();
                move |id| {
                    if !menu_target_valid(&ctx, id) {
                        return None;
                    }
                    let presentation = {
                        let mut state = ctx.state.borrow_mut();
                        state.workspaces.active_mut().focused = id;
                        crate::context_menu::Presentation {
                            zoomed: state.workspaces.active().zoomed == Some(id),
                            split_accel: state
                                .bindings
                                .accel_for(Action::SplitPane)
                                .map(str::to_owned),
                            zoom_accel: state
                                .bindings
                                .accel_for(Action::ToggleZoom)
                                .map(str::to_owned),
                            close_accel: state
                                .bindings
                                .accel_for(Action::ClosePane)
                                .map(str::to_owned),
                        }
                    };
                    apply_focus(&ctx);
                    refresh_slots(&ctx);
                    Some(presentation)
                }
            }),
            valid: Rc::new({
                let ctx = ctx.handle();
                move |id| menu_target_valid(&ctx, id)
            }),
            command: Rc::new({
                let ctx = ctx.handle();
                move |id, command| {
                    if !menu_target_valid(&ctx, id) {
                        return;
                    }
                    ctx.state.borrow_mut().workspaces.active_mut().focused = id;
                    match command {
                        crate::context_menu::Command::Split => split_focused(&ctx),
                        crate::context_menu::Command::Zoom => toggle_zoom(&ctx),
                        crate::context_menu::Command::Close => close_pane(&ctx, id),
                        crate::context_menu::Command::OpenLink(uri) => {
                            open_uri(&ctx.window, &uri);
                        }
                    }
                }
            }),
            dismiss: Rc::new({
                let ctx = ctx.handle();
                move |id| {
                    if menu_target_valid(&ctx, id)
                        && ctx.state.borrow().workspaces.active().focused == id
                    {
                        apply_focus(&ctx);
                    }
                }
            }),
        }),
        on_focus: Some(Box::new({
            let state = ctx.state.clone();
            let refresh = ctx.handle();
            move |pane: PaneId| {
                let known = {
                    let mut borrowed = state.borrow_mut();
                    // Only a rendered pane may take focus. A pane hidden behind an
                    // expansion is detached from the window, but the rule must not
                    // depend on the toolkit never delivering its focus event.
                    if !borrowed.workspaces.active().visible_panes().contains(&pane)
                        || borrowed.workspaces.active().focused == pane
                    {
                        return;
                    }
                    borrowed.workspaces.active_mut().focused = pane;
                    true
                };
                if known {
                    apply_focus(&refresh);
                    refresh_slots(&refresh);
                }
            }
        })),
        on_drag_prepare: Some(Rc::new({
            let state = ctx.state.clone();
            move |pane: PaneId| {
                let state = state.borrow();
                pane_drag_allowed(
                    state.session_ready,
                    state.session_closing,
                    state.exiting,
                    state.renaming.is_some(),
                ) && state.workspaces.active().panes().contains(&pane)
            }
        })),
        on_drag_begin: Some(Rc::new({
            let state = ctx.state.clone();
            move |pane: PaneId| {
                let drag = {
                    let state = state.borrow();
                    if !pane_drag_allowed(
                        state.session_ready,
                        state.session_closing,
                        state.exiting,
                        state.renaming.is_some(),
                    ) {
                        None
                    } else {
                        PaneDragState::new(
                            &state.workspaces,
                            state.workspace_order_revision,
                            pane,
                            state.sidebar_collapsed,
                        )
                    }
                };
                state.borrow_mut().pane_drag = drag;
            }
        })),
        on_open_link: Some(Rc::new({
            let ctx = ctx.handle();
            move |id, uri| {
                // The same liveness rule as the context menu: only a live,
                // visible pane in a ready session that is not closing may
                // launch. A press can still arrive while its pane is closing
                // or after its process exited.
                if menu_target_valid(&ctx, id) {
                    open_uri(&ctx.window, &uri);
                }
            }
        })),
        on_drag_end: Some(Rc::new({
            let refresh = ctx.handle();
            move || {
                // Every pane clears its indication, because the drag may have
                // left one behind on a pane the pointer never re-entered.
                let state = refresh.state.borrow();
                for pane in state.panes.values() {
                    pane.clear_drop_indication();
                }
                drop(state);
                finish_pane_drag(&refresh, true);
            }
        })),
        on_drop: Some(Rc::new({
            let refresh = ctx.handle();
            move |source: PaneId, target: PaneId, side: crate::tree::DropSide| {
                move_pane_over(&refresh, source, target, side);
            }
        })),
        on_title: Some(Box::new({
            let refresh = ctx.handle();
            move |pane: PaneId, title: String| {
                if let Some(widget) = refresh.state.borrow().pane(pane) {
                    widget.set_title(title);
                }
            }
        })),
        on_exit: Some(Box::new({
            let state = ctx.state.clone();
            let refresh = ctx.handle();
            move |pane: PaneId, status: i32| {
                if state.borrow().exiting || state.borrow().session_closing {
                    return;
                }
                {
                    let mut borrowed = state.borrow_mut();
                    borrowed.exited.insert(pane, status);
                    broadcast_plugin_event(
                        &mut borrowed,
                        EventKind::ProcessExited { status },
                        pane.0,
                        None,
                    );
                }
                // Revoke before deferred pane removal: an open native popover
                // must not keep actions live while its terminal has already exited.
                if let Some(widget) = state.borrow().pane(pane) {
                    widget.invalidate_menu();
                }
                // Reported before the pane goes, so the status is available
                // even though the pane will not be.
                refresh.report_exit(pane, status);
                // Closing is deferred out of this signal: the handler is being
                // called by the terminal that the close will destroy.
                let closer = refresh.handle();
                glib::idle_add_local_once(move || close_pane(&closer, pane));
            }
        })),
        on_cwd: Some(Box::new({
            let state = ctx.state.clone();
            let refresh = ctx.handle();
            move |pane: PaneId, dir: Option<String>| {
                for workspace in state.borrow_mut().workspaces.workspaces_mut() {
                    if workspace.panes().contains(&pane) {
                        workspace.set_cwd(pane, dir.clone());
                        break;
                    }
                }
                broadcast_plugin_event(
                    &mut state.borrow_mut(),
                    EventKind::WorkingDirectoryChanged,
                    pane.0,
                    dir,
                );
                refresh_slots(&refresh);
            }
        })),
    };

    let requested = ctx
        .state
        .borrow()
        .workspaces
        .workspaces()
        .iter()
        .flat_map(|workspace| workspace.cwd.iter())
        .find(|(pane, _)| *pane == id)
        .and_then(|(_, cwd)| cwd.clone());
    let (cwd, fallback) = crate::session::initial_directory(requested.as_deref());
    if fallback {
        session_restore_warning(
            ctx,
            &format!(
                "Terminal {}: the requested directory is unavailable; using a fallback directory.",
                id.0
            ),
        );
    }
    let expected = cwd.clone();
    let refresh = ctx.handle();
    let colours = {
        let state = ctx.state.borrow();
        crate::pane::terminal_colours(&state.terminal_appearance)
    };
    let pane = match Pane::new(
        id,
        signals,
        cwd,
        &colours,
        Rc::new(move |result| match result {
            Ok(actual) => {
                if actual != expected {
                    session_restore_warning(
                        &refresh,
                        &format!("Terminal {}: shell started in a fallback directory.", id.0),
                    );
                }
                for workspace in refresh.state.borrow_mut().workspaces.workspaces_mut() {
                    if workspace.panes().contains(&id) {
                        workspace.set_cwd(id, actual.clone());
                        break;
                    }
                }
            }
            Err(error) => session_restore_warning(&refresh, &format!("Terminal {}: {error}", id.0)),
        }),
    ) {
        Ok(pane) => pane,
        Err(error) => {
            session_restore_warning(ctx, &format!("Terminal {}: {error}", id.0));
            return;
        }
    };
    let mut state = ctx.state.borrow_mut();
    if let Some(bells) = &state.bells {
        bells.attach(id.0, pane.terminal());
    }
    state.panes.insert(id, pane);
    broadcast_plugin_event(&mut state, EventKind::PaneOpened, id.0, None);
}

/// Build the widget for one node, carrying the path used to write ratios back.
///
/// `area` is the pixel size the node is about to occupy, derived from the tree
/// the same way the split-shape decision derives it. A new `Paned` has no
/// allocation yet and would otherwise show its default divider position (the
/// start child's natural size) for the frames before the periodic ratio sync
/// runs, which reads as the layout jumping every time a workspace is shown.
/// With a known area the divider is placed before the first allocation; an
/// unknown area (zero, before the window has been laid out) leaves the
/// placement to that sync, as before.
fn build_node(
    ctx: &Window,
    node: &Node,
    path: &mut Vec<usize>,
    colour: usize,
    area: (i32, i32),
) -> gtk::Widget {
    match node {
        // The terminal is taken out of its previous parent before being
        // re-inserted: GTK rejects re-parenting a widget that already has one,
        // which is why the container is rebuilt while the terminal is reused.
        Node::Pane { id } => match ctx.state.borrow().pane(*id) {
            Some(pane) => {
                let store = ctx.state.borrow().store.clone();
                pane.build_container(&store, colour, None).upcast()
            }
            None => gtk::Box::new(gtk::Orientation::Vertical, 0).upcast(),
        },
        Node::Split {
            orientation,
            ratio,
            first,
            second,
        } => {
            let total = match orientation {
                Orientation::Vertical => area.0,
                Orientation::Horizontal => area.1,
            };
            let (first_size, second_size) = crate::size::split_sizes(total, *ratio);
            let (first_area, second_area) = match orientation {
                Orientation::Vertical => ((first_size, area.1), (second_size, area.1)),
                Orientation::Horizontal => ((area.0, first_size), (area.0, second_size)),
            };
            let paned = gtk::Paned::new(match orientation {
                Orientation::Vertical => gtk::Orientation::Horizontal,
                Orientation::Horizontal => gtk::Orientation::Vertical,
            });
            paned.set_hexpand(true);
            paned.set_vexpand(true);
            paned.set_resize_start_child(true);
            paned.set_shrink_start_child(false);

            let split_path = path.clone();
            let initialized = Rc::new(std::cell::Cell::new(false));
            let extent = Rc::new(std::cell::Cell::new(0));
            ctx.paneds.borrow_mut().push(SplitWidget {
                widget: paned.clone(),
                path: split_path.clone(),
                initialized: initialized.clone(),
                extent: extent.clone(),
            });

            path.push(0);
            let first_widget = build_node(ctx, first, path, colour, first_area);
            path.pop();
            path.push(1);
            let second_widget = build_node(ctx, second, path, colour, second_area);
            path.pop();

            paned.set_start_child(Some(&first_widget));
            paned.set_end_child(Some(&second_widget));
            if total > 1 {
                paned.set_position(first_size);
                extent.set(total);
                initialized.set(true);
            }

            // GTK reports pixels; the tree stores ratios. Converting on each
            // change keeps the tree authoritative instead of letting the widget
            // drift from it.
            let state = ctx.state.clone();
            let generation = state.borrow().layout_generation;
            let workspace_reference = state.borrow().workspaces.active().reference;
            paned.connect_notify_local(Some("position"), move |paned, _| {
                if !initialized.get() {
                    return;
                }
                let total = match paned.orientation() {
                    gtk::Orientation::Horizontal => paned.width(),
                    _ => paned.height(),
                };
                // Allocation changes can notify a new pixel position too; only
                // a divider moved within the same extent edits the layout ratio.
                if extent.replace(total) != total {
                    return;
                }
                let usable = children_extent(paned);
                if usable <= 0 {
                    return;
                }
                let new_ratio = (paned.position().max(0) as f64) / usable as f64;
                let mut borrowed = state.borrow_mut();
                if borrowed.layout_generation != generation
                    || borrowed.workspaces.active().reference != workspace_reference
                {
                    return;
                }
                let active = borrowed.workspaces.active_index();
                if let Some(workspace) = borrowed.workspaces.get_mut(active) {
                    workspace.nodes.set_ratio_at(&split_path, new_ratio);
                }
            });

            paned.upcast()
        }
    }
}

/// Apply every stored ratio to its widget, once real extents are known.
///
/// The tree holds ratios and GTK holds pixels, so the conversion happens after
/// allocation rather than at build time — a position set before a `Paned` knows
/// its size is meaningless and collapses one child to nothing.
fn sync_ratios_to_widgets(ctx: &Window) {
    let active = ctx.state.borrow().workspaces.active_index();

    for split in ctx.paneds.borrow().iter() {
        let paned = &split.widget;
        let path = &split.path;
        let ratio = {
            let state = ctx.state.borrow();
            match state.workspaces.workspaces().get(active) {
                Some(workspace) => workspace.nodes.ratio_at(path),
                None => None,
            }
        };
        let Some(ratio) = ratio else { continue };

        let total = match paned.orientation() {
            gtk::Orientation::Horizontal => paned.width(),
            _ => paned.height(),
        };
        let usable = children_extent(paned);
        if usable <= 0 {
            continue;
        }
        let target = (f64::from(usable) * ratio).round() as i32;
        split.extent.set(total);
        // A one-pixel difference is the rounding boundary between the widget's
        // pixel position and the ratio it produced. Writing it back would make
        // the periodic pass a second writer during a drag; anything larger is a
        // real layout change from a window resize or a restored ratio.
        if (paned.position() - target).abs() > 1 {
            split.initialized.set(false);
            paned.set_position(target);
        }
        split.initialized.set(true);
    }
}

fn refresh_slots(ctx: &Window) {
    let state = ctx.state.borrow();
    slots::render_slot(
        &state.store,
        Scope::WorkspaceHeader,
        &ctx.workspace_header,
        SLOT_MAX_CHARS,
    );
    slots::render_slot(
        &state.store,
        Scope::AppHeader,
        &ctx.app_header,
        SLOT_MAX_CHARS,
    );
    slots::render_slot(
        &state.store,
        Scope::AppFooter,
        &ctx.app_footer,
        SLOT_MAX_CHARS,
    );

    for workspace in state.workspaces.workspaces() {
        for id in workspace.panes() {
            if let Some(pane) = state.pane(id) {
                pane.refresh_slots(&state.store);
            }
        }
    }
    let _ = &ctx.split_view;
    drop(state);
    notification_ui::refresh(ctx);
}

/// Install the shortcut controller.
///
/// A `ShortcutController` added to the window sees accelerators before the
/// focused widget, so a recognised sequence never reaches the terminal while an
/// unrecognised one falls through untouched.
fn install_shortcuts(ctx: &Window) {
    install_bindings_into(ctx);
}

/// Register every action with GTK and bind its accelerator.
///
/// Actions are installed as `gio::SimpleAction`s on the window and the
/// accelerators through `Application::set_accels_for_action`, which GTK handles
/// *before* the focused widget. A `ShortcutController` would not do: its default
/// LOCAL scope is consulted after the focused widget, and a terminal consumes
/// every key it receives, so no application shortcut would ever fire while a
/// terminal had focus.
fn install_bindings_into(ctx: &Window) {
    invalidate_terminal_menus(ctx);
    let group = gio::SimpleActionGroup::new();

    let mut installed = 0u32;
    let mut unparsable = Vec::new();

    for (binding, trigger) in shortcuts::resolve(&ctx.state.borrow().bindings) {
        let name = shortcuts::action_name(binding.action);
        let action = binding.action;
        let accel = binding.accel.clone();
        let child = ctx.handle();

        let simple = gio::SimpleAction::new(&name, None);
        simple.connect_activate(move |_, _| {
            {
                let mut state = child.state.borrow_mut();
                state.shortcuts_fired += 1;
            }
            run_action(&child, action);
        });
        group.add_action(&simple);

        match trigger {
            Some(_) => {
                let detailed = format!("win.{name}");
                if let Some(app) = ctx.window.application() {
                    app.set_accels_for_action(&detailed, &[accel.as_str()]);
                }
                installed += 1;
            }
            None => {
                // GTK rejected the accelerator, so the action would silently
                // never fire; recorded rather than left to be noticed.
                unparsable.push(accel);
            }
        }
    }

    // Replace any previous group so a rebind takes effect without a restart.
    ctx.window.insert_action_group("win", Some(&group));
    ctx.state.borrow_mut().shortcuts_installed = installed;
    if !unparsable.is_empty() {
        eprintln!("among: accelerators GTK could not parse: {unparsable:?}");
    }
}

/// Report an action that has no binding.
///
/// An action with no key sequence would otherwise be unreachable and its
/// absence invisible, so invoking one by name says so plainly.
fn report_unbound(ctx: &Window, action: Action) -> bool {
    if ctx.state.borrow().bindings.is_bound(action) {
        return false;
    }
    eprintln!("among: `{}` has no key binding", action.label());
    true
}

/// Perform an action, or report that it has no binding.
fn run_action(ctx: &Window, action: Action) {
    if !ctx.state.borrow().session_ready || ctx.state.borrow().session_closing {
        return;
    }
    match action {
        Action::FocusDirection(direction) => focus_direction(ctx, direction),
        Action::ActivateWorkspace(index) => {
            if ctx.state.borrow_mut().workspaces.activate(index) {
                rebuild(ctx);
            }
            // A digit beyond the last workspace changes nothing. The marker is
            // moved in every case: the rebuild leaves the sidebar rows alone
            // while a rename or a drag owns them, and a repeated press on the
            // workspace that is already active must still correct a marker
            // left behind by such a skipped rebuild.
            mark_active_row(ctx);
        }
        Action::CycleWorkspace(cycle) => {
            let mut state = ctx.state.borrow_mut();
            match cycle {
                Cycle::Next => state.workspaces.activate_next(),
                Cycle::Previous => state.workspaces.activate_previous(),
            }
            drop(state);
            rebuild(ctx);
            mark_active_row(ctx);
        }
        Action::NewWorkspace => new_workspace(ctx),
        Action::SplitPane => split_focused(ctx),
        Action::ClosePane => close_focused(ctx),
        Action::ResizeDivider(resize) => resize_focused_divider(ctx, resize),
        Action::OpenPreferences => open_preferences(ctx),
        Action::ToggleFullscreen => toggle_fullscreen(ctx),
        Action::ToggleZoom => toggle_zoom(ctx),
    }
}

/// Ask the desktop to open a URI, reporting a refused launch.
///
/// The context menu and the Ctrl+click gesture both come through here, so a
/// failure reads the same way whichever asked for the target and there is one
/// place that owns the asynchronous launcher call.
fn open_uri(window: &adw::ApplicationWindow, uri: &str) {
    let launcher = gtk::UriLauncher::new(uri);
    launcher.launch(Some(window), None::<&gio::Cancellable>, move |result| {
        if let Err(error) = result {
            eprintln!("among: Could not open link: {error}");
        }
    });
}

fn menu_target_valid(ctx: &Window, id: PaneId) -> bool {
    let state = ctx.state.borrow();
    state.session_ready
        && !state.session_closing
        && !state.exiting
        && state.panes.contains_key(&id)
        && !state.exited.contains_key(&id)
        && state.workspaces.active().visible_panes().contains(&id)
}

fn invalidate_terminal_menus(ctx: &Window) {
    // A popdown emits signals: collect no mutable host borrow across that call.
    // Its dismissal callback runs later, after this immutable borrow is released.
    let state = ctx.state.borrow();
    for pane in state.panes.values() {
        pane.invalidate_menu();
    }
}

/// Move a dropped pane beside its target and rebuild the layout.
///
/// The move is a tree operation, so the pane keeps its terminal and the target's
/// area is divided exactly as a split created there by hand would be.
fn move_pane_over(ctx: &Window, source: PaneId, target: PaneId, side: crate::tree::DropSide) {
    if source == target {
        return;
    }
    let moved = {
        let mut state = ctx.state.borrow_mut();
        let active = state.workspaces.active_index();
        let Some(workspace) = state.workspaces.get_mut(active) else {
            return;
        };
        let nodes = workspace.nodes.clone();
        match nodes.move_pane(source, target, side.orientation(), side.placement()) {
            Some(next) => {
                workspace.nodes = next;
                // Focus follows the pane the user just placed.
                workspace.focused = source;
                true
            }
            None => false,
        }
    };
    if moved {
        rebuild_panes(ctx);
        apply_focus(ctx);
        refresh_slots(ctx);
    }
}

/// Switch the window between fullscreen and its previous size.
fn toggle_fullscreen(ctx: &Window) {
    if ctx.window.is_fullscreen() {
        ctx.window.unfullscreen();
    } else {
        ctx.window.fullscreen();
    }
}

/// Expand the focused pane to fill the workspace, or restore the layout.
///
/// Only the rendering changes: the tree is left exactly as it was, so restoring
/// brings back every nested divider and ratio untouched.
fn toggle_zoom(ctx: &Window) {
    ctx.state.borrow_mut().workspaces.active_mut().toggle_zoom();
    rebuild_panes(ctx);
    apply_focus(ctx);
}

fn restore_expanded(ctx: &Window, pane: PaneId, generation: u64) {
    {
        let mut state = ctx.state.borrow_mut();
        // the same pane can have a newly rebuilt header: identity alone would
        // leave the previous control live after a layout or workspace change.
        if state.layout_generation != generation || state.exited.contains_key(&pane) {
            return;
        }
        if !state.workspaces.active_mut().restore_expanded(pane) {
            return;
        }
    }
    rebuild_panes(ctx);
    apply_focus(ctx);
}

fn terminal_view(state: &AppState) -> prefs::terminal::TerminalView {
    use crate::terminal_appearance::{PaletteResolution, TextBackgroundResolution};

    let appearance = &state.terminal_appearance;
    let text_background_note = match &appearance.text_background {
        TextBackgroundResolution::Exact(pair) => {
            if appearance.text_background_id()
                == crate::terminal_appearance::TextBackgroundId::GnomeTerminalDefault
                && !matches_builtin_text_background(pair)
            {
                prefs::terminal::custom_source_note().to_string()
            } else {
                String::new()
            }
        }
        TextBackgroundResolution::GrayOnBlackFallback { reason } => format!(
            "GNOME Terminal default unavailable ({}). Using Gray on black.",
            source_failure_text(reason)
        ),
    };
    let palette_note = match &appearance.palette {
        PaletteResolution::Exact(colours) => {
            if appearance.ansi_palette_id()
                == crate::terminal_appearance::AnsiPaletteId::GnomeTerminalDefault
                && !matches_builtin_palette(colours)
            {
                "GNOME Terminal default (custom palette)".to_string()
            } else {
                String::new()
            }
        }
        PaletteResolution::VteCompiledDefaults { reason } => format!(
            "GNOME Terminal default palette unavailable ({}). Using VTE's compiled-in palette.",
            source_failure_text(reason)
        ),
    };
    prefs::terminal::TerminalView {
        text_background: appearance.text_background_id(),
        ansi_palette: appearance.ansi_palette_id(),
        text_background_note,
        palette_note,
    }
}

fn matches_builtin_text_background(pair: &crate::terminal_appearance::TextBackgroundPair) -> bool {
    crate::terminal_appearance::TEXT_BACKGROUND_CATALOGUE
        .iter()
        .any(|preset| preset.pair == *pair)
}

fn matches_builtin_palette(colours: &[crate::terminal_appearance::Rgba; 16]) -> bool {
    crate::terminal_appearance::ANSI_PALETTE_CATALOGUE
        .iter()
        .any(|preset| preset.colours == *colours)
}

fn source_failure_text(reason: &crate::terminal_appearance::SourceFailure) -> &'static str {
    (*reason).description()
}

fn update_terminal_appearance(
    ctx: &Window,
    edit: crate::settings::TerminalEdit,
) -> prefs::terminal::TerminalView {
    let (view, colours, terminals) = {
        let mut state = ctx.state.borrow_mut();
        match edit {
            crate::settings::TerminalEdit::TextBackground(id) => {
                state.terminal_stored.text_background = id;
            }
            crate::settings::TerminalEdit::AnsiPalette(id) => {
                state.terminal_stored.ansi_palette = id;
            }
        }
        let stored = state.terminal_stored;
        let appearance = crate::terminal_appearance::resolve(stored, &state.terminal_source);
        state.terminal_appearance = appearance;
        let view = terminal_view(&state);
        let colours = crate::pane::terminal_colours(&state.terminal_appearance);
        let terminals = state
            .panes
            .values()
            .map(|pane| pane.terminal().clone())
            .collect::<Vec<_>>();
        (view, colours, terminals)
    };
    for terminal in terminals {
        crate::pane::apply_terminal_colours(&terminal, &colours);
    }
    let result = ctx
        .state
        .borrow_mut()
        .settings
        .terminal_appearance_changed(edit);
    report_settings_save(ctx, result);
    view
}

/// Open the preferences window, wiring it to the live application state.
///
/// Closures rather than a reference to the window, so the preferences module
/// does not have to know how the application stores its state.
fn open_preferences(ctx: &Window) {
    prefs::present(&ctx.window, preferences_context(ctx));
}

/// What the preferences window needs from this running application.
fn preferences_context(ctx: &Window) -> prefs::PreferencesContext {
    // Opening an editor must not consume the live map: GTK keeps installed
    // accelerators working, which otherwise hides the loss until the next open.
    let bindings = Rc::new(RefCell::new(ctx.state.borrow().bindings.clone()));

    prefs::PreferencesContext {
        general: general_context(ctx),
        on_closed: Rc::new({
            let window = ctx.handle();
            move || {
                let window = window.clone();
                glib::idle_add_local_once(move || apply_focus(&window));
            }
        }),
        storage_status: ctx.state.borrow().settings_status.clone(),
        bindings: bindings.clone(),
        terminal: prefs::terminal::Context {
            view: {
                let state = ctx.state.borrow();
                terminal_view(&state)
            },
            text_background_changed: Rc::new({
                let ctx = ctx.handle();
                move |id| {
                    update_terminal_appearance(
                        &ctx,
                        crate::settings::TerminalEdit::TextBackground(id),
                    )
                }
            }),
            ansi_palette_changed: Rc::new({
                let ctx = ctx.handle();
                move |id| {
                    update_terminal_appearance(&ctx, crate::settings::TerminalEdit::AnsiPalette(id))
                }
            }),
        },
        plugin_inventory: Rc::new({
            let state = ctx.state.clone();
            move || state.borrow().plugins.overview()
        }),
        installations_changed: installation_observer(ctx),
        package_action: Rc::new({
            let window = ctx.handle();
            move |receipt, action, parent, events| {
                confirm_package_action(&window, receipt, action, parent.as_ref(), events)
            }
        }),
        retained_settings: Rc::new({
            let state = ctx.state.clone();
            move || {
                if state.borrow().exiting {
                    return Err(
                        "This window is retiring; reopen preferences in the current window.".into(),
                    );
                }
                let root = crate::plugin::inventory::root()
                    .ok_or("Managed data directory is unavailable")?;
                let installed: std::collections::BTreeSet<_> =
                    crate::plugin::inventory::read(&root)
                        .map_err(|problem| problem.to_string())?
                        .into_iter()
                        .map(|entry| entry.key())
                        .collect();
                let entries = state
                    .borrow_mut()
                    .settings
                    .retained_settings()
                    .map_err(|error| error.to_string())?;
                Ok(entries
                    .into_iter()
                    .filter(|entry| {
                        !installed.contains(&entry.identity().key())
                            && state
                                .borrow()
                                .plugins
                                .managed_details(&entry.identity().key())
                                .is_none()
                    })
                    .collect())
            }
        }),
        delete_retained_settings: Rc::new({
            let window = ctx.handle();
            move |expected| {
                let key = expected.identity().key();
                if window.state.borrow().exiting {
                    return Err("This window is retiring; no settings were deleted.".into());
                }
                if window
                    .state
                    .borrow()
                    .plugins
                    .managed_details(&key)
                    .is_some()
                {
                    return Err(
                        "Plugin is installed; uninstall it before deleting retained settings."
                            .into(),
                    );
                }
                let root = crate::plugin::inventory::root()
                    .ok_or("Managed data directory is unavailable")?;
                let result = crate::plugin::install::store::while_uninstalled(
                    &root,
                    expected.identity().clone(),
                    || {
                        window
                            .state
                            .borrow_mut()
                            .settings
                            .delete_retained_settings(expected)
                    },
                )
                .map_err(|problem| problem.to_string())?;
                let durability = match &result {
                    Ok(()) => Ok(crate::settings::Durability::Durable),
                    Err(error) if error.replaced => Ok(crate::settings::Durability::Uncertain),
                    Err(error) => Err(format!("No settings deletion accepted: {error}")),
                };
                report_settings_save(&window, result);
                durability
            }
        }),
        plugin_details: Rc::new({
            let state = ctx.state.clone();
            move |name| state.borrow().plugins.managed_details(name)
        }),
        plugin_configuration: Rc::new({
            let state = ctx.state.clone();
            move |name| state.borrow().plugins.configuration(name)
        }),
        restart_plugin: Rc::new({
            let window = ctx.handle();
            move |name, generation, parent| {
                confirm_managed_restart(&window, name, generation, parent.as_ref())
            }
        }),
        save_plugin_settings: Rc::new({
            let window = ctx.handle();
            move |name, generation, changes| {
                let (entry, stored) = window
                    .state
                    .borrow()
                    .plugins
                    .managed_details(name)
                    .filter(|(entry, _)| entry.receipt.generation == generation)
                    .ok_or_else(|| "Settings are unavailable for this plugin".to_string())?;
                let schema = entry
                    .inspected
                    .ok()
                    .and_then(|inspected| inspected.manifest.settings)
                    .ok_or_else(|| "Settings are unavailable for this plugin".to_string())?;
                let accepted = schema
                    .merge_edit(stored.as_ref(), changes)
                    .map_err(|problem| problem.to_string())?;
                let result = window
                    .state
                    .borrow_mut()
                    .settings
                    .managed_settings_changed(name, &schema, changes);
                match result {
                    Ok(stored) => {
                        window
                            .state
                            .borrow_mut()
                            .plugins
                            .stored_settings_changed(name, stored);
                        report_settings_save(&window, Ok(()));
                        Ok(crate::settings::Durability::Durable)
                    }
                    Err(error) => {
                        let durability = if error.replaced {
                            crate::settings::Durability::Uncertain
                        } else {
                            crate::settings::Durability::SessionOnly
                        };
                        window
                            .state
                            .borrow_mut()
                            .plugins
                            .stored_settings_changed(name, accepted);
                        report_settings_save(&window, Err(error));
                        Ok(durability)
                    }
                }
            }
        }),
        enable_plugin: Rc::new({
            let state = ctx.state.clone();
            let window = ctx.handle();
            move |name: &str, parent| {
                if state.borrow().plugins.managed_details(name).is_some()
                    && state.borrow().plugins.access_review(name).is_err()
                {
                    review_managed_access(&window, name, parent.as_ref(), true);
                    return;
                }
                state.borrow_mut().plugins.enable(name);
                let installation = state
                    .borrow()
                    .plugins
                    .managed_details(name)
                    .and_then(|(entry, _)| entry.receipt.installation);
                let result = if name.starts_with("github:") {
                    state.borrow_mut().settings.managed_enable_changed(
                        name,
                        true,
                        installation.as_deref(),
                    )
                } else {
                    state.borrow_mut().settings.plugin_changed(name, true)
                };
                report_settings_save(&window, result);
            }
        }),
        allow_reduced_protection: Rc::new({
            let state = ctx.state.clone();
            let window = ctx.handle();
            move |name: &str, token: &str| {
                let level = crate::plugin::sandbox::level::Protection::from_token(token)
                    .ok_or_else(|| "unknown protection level".to_string())?;
                state
                    .borrow_mut()
                    .plugins
                    .allow_reduced_protection(name, level)
                    .map_err(|problem| problem.to_string())?;
                // the consent lives in the plugin's local record, beside its switch.
                let result = state
                    .borrow_mut()
                    .settings
                    .managed_protection_consent_changed(name, &level.token());
                report_settings_save(&window, result);
                Ok(())
            }
        }),
        disable_plugin: Rc::new({
            let state = ctx.state.clone();
            let window = ctx.handle();
            move |name: &str| {
                state.borrow_mut().plugins.disable(name);
                // removing data here consumes poll's change signal too, so both
                // slot widgets and the sidebar must be refreshed by this path.
                let changed = state.borrow_mut().store.remove_source(name);
                let result = state.borrow_mut().settings.plugin_changed(name, false);
                report_settings_save(&window, result);
                if changed {
                    refresh_slots(&window);
                    rebuild_sidebar(&window, false);
                }
            }
        }),
        bindings_changed: Rc::new({
            let state = ctx.state.clone();
            let window = ctx.handle();
            move || {
                let new_bindings = bindings.borrow().clone();
                let changes = new_bindings.changes_from(&state.borrow().bindings);
                if changes.is_empty() {
                    return;
                }
                state.borrow_mut().bindings = new_bindings;
                reinstall_shortcuts(&window);
                let result = state.borrow_mut().settings.shortcuts_changed(changes);
                report_settings_save(&window, result);
            }
        }),
    }
}

fn general_context(ctx: &Window) -> Option<prefs::general::Context> {
    let backend = ctx.state.borrow().bells.clone()?;
    Some(prefs::general::Context {
        query: Rc::new({
            let backend = backend.clone();
            move || backend.preferences()
        }),
        edit: Rc::new({
            let backend = backend.clone();
            let ctx = ctx.handle();
            move |edit| {
                backend.edit(&edit).map_err(str::to_owned)?;
                present_attention(&ctx);
                Ok(persist_general(&ctx, edit))
            }
        }),
        select: Rc::new({
            let backend = backend.clone();
            let ctx = ctx.handle();
            move |source, finished| {
                let ctx = ctx.handle();
                let accepted = source.clone();
                let notes = backend.clone();
                backend.select_sound(
                    source,
                    Box::new(move |result| {
                        // The row shows one problem line after a refused file
                        // and nothing after an accepted one.
                        match &result {
                            Ok(()) => notes.sound_accepted(),
                            Err(problem) => notes.sound_problem(problem.clone()),
                        }
                        finished(result.map(|()| {
                            persist_general(
                                &ctx,
                                among::notifications::preferences::Edit::Sound(accepted),
                            )
                        }));
                    }),
                );
            }
        }),
        preview: Rc::new({
            let backend = backend.clone();
            move || backend.preview()
        }),
        cancel_audio: Rc::new({
            let backend = backend.clone();
            move || backend.cancel_audio()
        }),
        audio_state: Rc::new({
            let backend = backend.clone();
            move || backend.audio_state()
        }),
        providers: Rc::new({
            let backend = backend.clone();
            move || backend.provider_inventory()
        }),
        roles: Rc::new({
            let state = ctx.state.clone();
            move || {
                let state = state.borrow();
                state
                    .plugins
                    .overview()
                    .into_iter()
                    .filter(|entry| {
                        state
                            .plugins
                            .managed_details(&entry.key)
                            .is_some_and(|(entry, _)| {
                                entry.inspected.as_ref().is_ok_and(|inspected| {
                                    inspected
                                        .manifest
                                        .required_features
                                        .iter()
                                        .chain(&inspected.manifest.optional_features)
                                        .any(|feature| prefs::notification_role::is_role(feature))
                                })
                            })
                    })
                    .collect()
            }
        }),
        review_role: Rc::new({
            let window = ctx.handle();
            move |name, parent| review_managed_access(&window, name, parent.as_ref(), false)
        }),
        desktop_report: Rc::new({
            let backend = backend.clone();
            move || backend.desktop_report().map(str::to_owned)
        }),
        audio_report: Rc::new(move || backend.audio_report()),
    })
}

fn persist_general(
    ctx: &Window,
    edit: among::notifications::preferences::Edit,
) -> crate::settings::Durability {
    let result = ctx.state.borrow_mut().settings.general_changed(edit);
    let durability = match &result {
        Ok(()) => crate::settings::Durability::Durable,
        Err(error) if error.replaced => crate::settings::Durability::Uncertain,
        Err(_) => crate::settings::Durability::SessionOnly,
    };
    report_settings_save(ctx, result);
    durability
}

fn installation_observer(ctx: &Window) -> Rc<dyn Fn()> {
    let admission = ctx
        .window
        .application()
        .and_then(|app| app.downcast::<adw::Application>().ok())
        .map(|app| application_plugins(&app));
    let fallback = Rc::downgrade(&ctx.state);
    Rc::new(move || {
        // installer completions belong to the application, not the window which
        // opened their view. never register code into an exiting/retiring host.
        let current = admission
            .as_ref()
            .and_then(|entry| entry.current.borrow().upgrade())
            .or_else(|| fallback.upgrade());
        if let Some(current) = current.filter(|state| !state.borrow().exiting) {
            reconcile_managed_installations(&current);
        }
    })
}

/// Loads the plugin settings after dropping any approval that belongs to an
/// installation a development generation replaced. Left in place, it would
/// return with the stable update of that generation, which keeps its token.
fn settings_after_replacements(
    state: &Rc<RefCell<AppState>>,
    entries: &[crate::plugin::inventory::Entry],
) -> Option<serde_json::Value> {
    let mut state = state.borrow_mut();
    let kind = crate::settings::Document::ManagedPlugins;
    let document = state.settings.load(kind);
    let stale = entries.iter().filter(|entry| {
        entry.receipt.requires_development()
            && document
                .as_ref()
                .and_then(|document| crate::plugin::inventory::local(document, &entry.key()))
                .and_then(|local| local.get("review"))
                .is_some_and(|review| !entry.receipt.matches_review(review))
    });
    let mut retired = false;
    for entry in stale {
        if let Err(error) = state.settings.retire_review(&entry.key()) {
            eprintln!("among: settings save failed: {error}");
        }
        retired = true;
    }
    if retired {
        state.settings.load(kind)
    } else {
        document
    }
}

fn reconcile_managed_installations(state: &Rc<RefCell<AppState>>) {
    if state.borrow().exiting {
        return;
    }
    let Some(root) = crate::plugin::inventory::root() else {
        return;
    };
    match crate::plugin::inventory::read(&root) {
        Ok(entries) => {
            let selected = entries.iter().map(|entry| entry.key()).collect();
            state.borrow_mut().plugins.reconcile_removed(&selected);
            let document = settings_after_replacements(state, &entries);
            for entry in entries {
                let local = document
                    .as_ref()
                    .and_then(|document| crate::plugin::inventory::local(document, &entry.key()));
                state.borrow_mut().plugins.reconcile_managed(entry, local);
            }
        }
        Err(problem) => eprintln!("among: committed installation reconciliation failed: {problem}"),
    }
}

fn report_settings_save(ctx: &Window, result: Result<(), crate::settings::StorageError>) {
    let (model, status) = {
        let state = ctx.state.borrow();
        (state.settings_status.clone(), state.storage_status())
    };
    model.splice(0, 1, &[&status]);
    if let Err(error) = result {
        eprintln!("among: settings save failed: {error}");
    }
}

fn confirm_package_action(
    ctx: &Window,
    expected: crate::plugin::inventory::Receipt,
    action: crate::plugin::install::mutation::Action,
    parent: Option<&gtk::Window>,
    events: Rc<dyn Fn(prefs::PackageEvent)>,
) {
    use crate::plugin::install::mutation::{Action, Job};
    use prefs::PackageEvent;
    let key = match expected.identity() {
        Ok(identity) => identity.key(),
        Err(_) => return,
    };
    if ctx.state.borrow().exiting
        || ctx
            .state
            .borrow()
            .plugins
            .managed_details(&key)
            .is_none_or(|(entry, _)| entry.receipt != expected)
    {
        return;
    }
    let parent = parent
        .cloned()
        .unwrap_or_else(|| ctx.window.clone().upcast());
    let uninstall = action == Action::Uninstall;
    let name = ctx
        .state
        .borrow()
        .plugins
        .managed_details(&key)
        .and_then(|(entry, _)| {
            entry
                .inspected
                .ok()
                .map(|inspected| inspected.manifest.name)
        })
        .unwrap_or_else(|| key.clone());
    let dialog = adw::AlertDialog::builder()
        .heading(if uninstall {
            format!("Uninstall {name}?")
        } else {
            format!("Recover the previous package of {name}?")
        })
        .body(if uninstall {
            "It stops now if it is running. Your settings are kept.".to_string()
        } else {
            "Reselect the retained previous verified generation and restart only this plugin if it is still enabled. Local settings are retained; unsupported migrations are refused. Publisher and access review and runtime admission still apply. Independent filesystem and network effects cannot be rolled back.".to_string()
        })
        .build();
    dialog.add_response("cancel", "Cancel");
    dialog.add_response(
        "apply",
        if uninstall {
            "Uninstall"
        } else {
            "Recover previous"
        },
    );
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");
    if uninstall {
        dialog.set_response_appearance("apply", adw::ResponseAppearance::Destructive);
    }
    dialog.connect_response(None, {
        let window = ctx.handle();
        let parent = parent.downgrade();
        let observer = installation_observer(ctx);
        move |_, response| {
            if response != "apply" || window.state.borrow().exiting {
                return;
            }
            if parent.upgrade().is_none_or(|parent| !parent.is_visible()) {
                return;
            }
            let Some((entry, stored)) = window
                .state
                .borrow()
                .plugins
                .managed_details(&key)
                .filter(|(entry, _)| entry.receipt == expected)
            else {
                return;
            };
            let job = crate::plugin::inventory::root()
                .ok_or(crate::plugin::data::Problem(
                    "managed data directory is unavailable",
                ))
                .and_then(|root| Job::start(root, entry.receipt.clone(), action, stored));
            let job = match job {
                Ok(job) => job,
                Err(problem) => {
                    events(PackageEvent::Finished(Err(problem.to_string())));
                    return;
                }
            };
            if uninstall {
                if let Err(problem) = window.state.borrow_mut().plugins.begin_removal(&expected) {
                    events(PackageEvent::Finished(Err(problem.to_string())));
                    return;
                }
                let result = window
                    .state
                    .borrow_mut()
                    .settings
                    .plugin_changed(&key, false);
                report_settings_save(&window, result);
                window.state.borrow_mut().store.remove_source(&key);
                refresh_slots(&window);
                rebuild_sidebar(&window, false);
            }
            events(PackageEvent::Started);
            events(PackageEvent::Phase(job.phase().to_string()));
            let state = window.state.clone();
            let key = key.clone();
            let observer = observer.clone();
            let events = events.clone();
            glib::timeout_add_local(Duration::from_millis(50), move || {
                if uninstall && state.borrow().plugins.supervised_stopped(&key) {
                    job.supervised_stopped();
                }
                let Some(outcome) = job.poll() else {
                    events(PackageEvent::Phase(job.phase().to_string()));
                    return glib::ControlFlow::Continue;
                };
                match outcome {
                    Ok(commit) => {
                        observer();
                        events(PackageEvent::Finished(Ok(commit.durability)));
                        if let Some(root) = crate::plugin::inventory::root() {
                            start_store_recovery(root);
                        }
                    }
                    Err(problem) => {
                        if uninstall {
                            state.borrow_mut().plugins.removal_failed(&key);
                        }
                        observer();
                        events(PackageEvent::Finished(Err(problem.to_string())));
                    }
                }
                glib::ControlFlow::Break
            });
        }
    });
    dialog.present(Some(&parent));
}

fn start_store_recovery(root: std::path::PathBuf) {
    match crate::plugin::install::store::RecoveryJob::start(root) {
        Ok(job) => {
            glib::timeout_add_local(Duration::from_millis(100), move || {
                let Some(outcome) = job.poll() else {
                    return glib::ControlFlow::Continue;
                };
                if let Err(problem) = outcome {
                    eprintln!("among: managed-store recovery deferred: {problem}");
                }
                glib::ControlFlow::Break
            });
        }
        Err(problem) => eprintln!("among: managed-store recovery deferred: {problem}"),
    }
}

fn confirm_managed_restart(
    ctx: &Window,
    name: &str,
    generation: &str,
    parent: Option<&gtk::Window>,
) {
    let state = ctx.state.borrow();
    let Some((entry, _)) = state
        .plugins
        .managed_details(name)
        .filter(|(entry, _)| entry.receipt.generation == generation)
    else {
        return;
    };
    if state.plugins.configuration(name) != crate::plugin::host::Configuration::RestartRequired {
        return;
    }
    let Some(process_generation) = state.plugins.running_generation(name) else {
        return;
    };
    drop(state);
    let parent = parent
        .cloned()
        .unwrap_or_else(|| ctx.window.clone().upcast());
    let dialog=adw::AlertDialog::builder().heading("Restart this plugin?")
        .body("Only this plugin will restart to apply its accepted settings. Live terminals and the saved enabled choice are preserved.").build();
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("restart", "Restart plugin");
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");
    let window = ctx.handle();
    let key = name.to_string();
    let weak_parent = parent.downgrade();
    dialog.connect_response(None, move |_, response| {
        if response != "restart"
            || window.state.borrow().exiting
            || !weak_parent
                .upgrade()
                .is_some_and(|parent| parent.is_visible())
        {
            return;
        }
        let mut state = window.state.borrow_mut();
        if !state
            .plugins
            .managed_details(&key)
            .is_some_and(|(current, _)| current.receipt == entry.receipt)
            || state.plugins.configuration(&key)
                != crate::plugin::host::Configuration::RestartRequired
        {
            return;
        }
        let restarted = state.plugins.restart_managed(&key, &process_generation);
        let changed = restarted && state.store.remove_source(&key);
        drop(state);
        if changed {
            refresh_slots(&window);
            rebuild_sidebar(&window, false);
        }
    });
    dialog.present(Some(&parent));
}

/// How many characters wide the access review wants its text.
const REVIEW_WIDTH_CHARS: i32 = 64;

/// An empty label whose only job is to make an alert dialog ask for a readable
/// width (see `review_managed_access`).
fn wide_ruler() -> gtk::Label {
    let ruler = gtk::Label::new(None);
    ruler.set_wrap(true);
    ruler.set_width_chars(REVIEW_WIDTH_CHARS);
    ruler.set_max_width_chars(REVIEW_WIDTH_CHARS);
    ruler
}

fn review_managed_access(ctx: &Window, name: &str, parent: Option<&gtk::Window>, enable: bool) {
    let Some((entry, _)) = ctx.state.borrow().plugins.managed_details(name) else {
        return;
    };
    let parent = parent
        .cloned()
        .unwrap_or_else(|| ctx.window.clone().upcast());
    let dialog = adw::AlertDialog::builder()
        .heading("Review plugin access")
        .body(crate::plugin::sandbox::level::review_intro(
            crate::plugin::sandbox::level::probe().best(),
        ))
        .build();
    // The review text is long: the default alert width wraps it to a narrow
    // column that needs scrolling. The dialog shrinks to its parent when that
    // is narrower, so this is a ceiling, not a minimum window size.
    // An alert's labels wrap at a narrow default width, so this long review
    // text became a column of about 35 characters that needed scrolling. A
    // wrapping label asks for width_chars wide but can shrink to its longest
    // word, so the dialog grows to a readable width and still fits a narrow
    // window. The same width comes from the labels of the full review below.
    dialog.set_extra_child(Some(&wide_ruler()));
    dialog.add_response("cancel", "Cancel");
    dialog.set_close_response("cancel");
    dialog.set_default_response(Some("cancel"));
    let busy = ctx
        .state
        .borrow()
        .plugins
        .overview()
        .into_iter()
        .find(|entry| entry.key == name)
        .filter(|entry| {
            entry.enabled
                || matches!(
                    entry.state,
                    crate::plugin::host::PluginState::Starting
                        | crate::plugin::host::PluginState::Running
                        | crate::plugin::host::PluginState::Stopping { .. }
                )
        });
    if let Some(busy) = busy {
        dialog.set_body("Stop this plugin before changing its reviewed access. This revokes its current notification authority and disables automatic restart. After retirement, open Review role / access again. Channels and other plugins are not changed.");
        if busy.enabled {
            dialog.add_response("stop", "Stop and disable plugin");
            dialog.set_response_appearance("stop", adw::ResponseAppearance::Destructive);
            let window = ctx.handle();
            let key = name.to_string();
            let receipt = entry.receipt.clone();
            let parent = parent.downgrade();
            dialog.connect_response(None, move |_, response| {
                if response != "stop"
                    || window.state.borrow().exiting
                    || !parent.upgrade().is_some_and(|parent| parent.is_visible())
                    || !window
                        .state
                        .borrow()
                        .plugins
                        .managed_details(&key)
                        .is_some_and(|(entry, _)| entry.receipt == receipt)
                {
                    return;
                }
                let mut state = window.state.borrow_mut();
                state.plugins.disable(&key);
                let changed = state.store.remove_source(&key);
                let result = state.settings.managed_enable_changed(
                    &key,
                    false,
                    receipt.installation.as_deref(),
                );
                drop(state);
                report_settings_save(&window, result);
                if changed {
                    refresh_slots(&window);
                    rebuild_sidebar(&window, false);
                }
            });
        }
        dialog.present(Some(&parent));
        return;
    }
    let Ok(inspected) = entry.inspected.as_ref() else {
        dialog.set_body("The selected package is invalid or unavailable. No code will run.");
        dialog.present(Some(&parent));
        return;
    };
    let supported = ctx.state.borrow().plugins.supported_features();
    if let Err(problem) = crate::plugin::managed::required_notification_role(&inspected.manifest)
        .map_err(crate::plugin::managed::NotificationRoleConflict::problem)
    {
        dialog.set_body(&problem.to_string());
        dialog.present(Some(&parent));
        return;
    }
    if let Err(problem) = inspected.manifest.compatibility(
        crate::plugin::managed::MAJOR,
        crate::plugin::managed::MINOR,
        &supported,
    ) {
        dialog.set_body(&problem.to_string());
        dialog.present(Some(&parent));
        return;
    }
    let controls = gtk::Box::new(gtk::Orientation::Vertical, 8);
    let source = entry.receipt.release().map_or_else(
        || crate::plugin::inventory::LOCAL_SOURCE_LABEL.to_string(),
        |release| format!("{}/{}", release.owner, release.repository),
    );
    let origin = gtk::Label::new(Some(&format!("{source} · {}", entry.key())));
    origin.set_wrap(true);
    origin.set_width_chars(REVIEW_WIDTH_CHARS);
    origin.set_max_width_chars(REVIEW_WIDTH_CHARS);
    controls.append(&origin);
    let reviewed = ctx.state.borrow().plugins.reviewed_notification_role(name);
    let admitted = ctx.state.borrow().plugins.admitted_notification_role(name);
    let status = gtk::Label::new(Some(&format!("Reviewed role: {} · Admitted role: {}. Stop the current generation before changing access; no restart is automatic.",
        reviewed.as_ref().map(|role| prefs::notification_role::label(*role)).unwrap_or("Not accepted"),
        prefs::notification_role::label(admitted))));
    status.set_wrap(true);
    status.set_width_chars(REVIEW_WIDTH_CHARS);
    status.set_max_width_chars(REVIEW_WIDTH_CHARS);
    status.set_widget_name("notification-reviewed-admitted-role");
    controls.append(&status);
    let role_picker =
        match prefs::notification_role::Picker::new(&inspected.manifest, reviewed, &supported) {
            Ok(picker) => picker,
            Err(problem) => {
                dialog.set_body(&problem.to_string());
                dialog.present(Some(&parent));
                return;
            }
        };
    if let Some(picker) = &role_picker {
        controls.append(&picker.group);
    }
    let mut features = Vec::new();
    let retained = ctx
        .state
        .borrow()
        .plugins
        .reviewed_features(name)
        .unwrap_or_default();
    for (feature, required) in inspected
        .manifest
        .required_features
        .iter()
        .map(|feature| (feature, true))
        .chain(
            inspected
                .manifest
                .optional_features
                .iter()
                .map(|feature| (feature, false)),
        )
    {
        if prefs::notification_role::is_role(feature) {
            continue;
        }
        let available = supported.contains(&feature.as_str());
        let label = if required {
            format!("{feature} (required)")
        } else if available {
            feature.clone()
        } else {
            format!("{feature} (unavailable)")
        };
        let control = gtk::CheckButton::with_label(&label);
        control.set_active(required || (available && retained.contains(feature)));
        control.set_sensitive(available && !required);
        controls.append(&control);
        features.push((feature.clone(), control));
    }
    dialog.set_extra_child(Some(&controls));
    dialog.add_response(
        "enable",
        if enable {
            "Accept and enable"
        } else {
            "Save reviewed access"
        },
    );
    if let Some(picker) = &role_picker {
        dialog.set_response_enabled("enable", picker.selected().is_ok());
        picker.row.connect_selected_notify({
            let dialog = dialog.downgrade();
            let picker = Rc::downgrade(picker);
            move |_| {
                if let (Some(dialog), Some(picker)) = (dialog.upgrade(), picker.upgrade()) {
                    dialog.set_response_enabled("enable", picker.selected().is_ok());
                }
            }
        });
    }
    dialog.set_response_appearance("enable", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("cancel"));
    let window = ctx.handle();
    let key = name.to_string();
    let weak_parent = parent.downgrade();
    dialog.connect_response(None, move |_, response| {
        if response != "enable" {
            return;
        }
        if window.state.borrow().exiting {
            return;
        }
        let Some(parent) = weak_parent.upgrade().filter(|parent| parent.is_visible()) else {
            return;
        };
        let current = window
            .state
            .borrow()
            .plugins
            .managed_details(&key)
            .filter(|(current, _)| {
                current.receipt.generation == entry.receipt.generation
                    && current.receipt == entry.receipt
            });
        let Some((current, _)) = current else { return };
        let mut selected: Vec<_> = features
            .iter()
            .filter(|(_, control)| control.is_active())
            .map(|(feature, _)| feature.clone())
            .collect();
        if let Some(picker) = &role_picker {
            match picker.selected() {
                Ok(Some(role)) => selected.push(prefs::notification_role::feature(role).into()),
                Ok(None) => {}
                Err(_) => return,
            }
        }
        let review = current.receipt.review(selected);
        let valid = current
            .inspected
            .as_ref()
            .map_err(|problem| *problem)
            .and_then(|inspected| {
                crate::plugin::managed::granted_features_with(
                    &inspected.manifest,
                    &current.receipt,
                    Some(&serde_json::json!({"review":review})),
                    &window.state.borrow().plugins.supported_features(),
                )
            })
            .and_then(|_| {
                window
                    .state
                    .borrow_mut()
                    .plugins
                    .review_access(&key, review.clone())
            });
        if let Err(problem) = valid {
            let explanation = adw::AlertDialog::builder()
                .heading("Plugin access was not accepted")
                .body(problem.to_string())
                .build();
            explanation.add_response("close", "Close");
            explanation.present(Some(&parent));
            return;
        }
        let result = if enable {
            window
                .state
                .borrow_mut()
                .settings
                .managed_review_for_installation(
                    &key,
                    review,
                    current.receipt.installation.as_deref(),
                )
        } else {
            window
                .state
                .borrow_mut()
                .settings
                .managed_access_review_for_installation(
                    &key,
                    review,
                    current.receipt.installation.as_deref(),
                )
        };
        // consent was accepted by the stopped runtime above; a persistence
        // failure is reported separately without revoking this session's consent.
        report_settings_save(&window, result);
        if enable {
            window.state.borrow_mut().plugins.enable(&key);
        }
    });
    dialog.present(Some(&parent));
}

/// Rebuild the shortcut controller so a rebind takes effect without a restart.
fn reinstall_shortcuts(ctx: &Window) {
    install_bindings_into(ctx);
}

/// Move the divider bounding the focused pane by one keyboard step.
///
/// Only the two panes on that divider change; everything outside the split is
/// untouched, which is the point of adjusting the divider rather than resizing
/// the window. The step is a share of the space the children actually share,
/// then the same cell grid the pointer uses, so both inputs stop together.
fn resize_focused_divider(ctx: &Window, direction: Direction) {
    let axis = match direction {
        Direction::Left | Direction::Right => Orientation::Vertical,
        Direction::Up | Direction::Down => Orientation::Horizontal,
    };
    let grows = matches!(direction, Direction::Right | Direction::Down);
    let (path, active, paned, cell) = {
        let state = ctx.state.borrow();
        let active = state.workspaces.active_index();
        let Some(workspace) = state.workspaces.workspaces().get(active) else {
            return;
        };
        let Some(path) = divider_path_for_pane(&workspace.nodes, workspace.focused, axis) else {
            return;
        };
        let paned = ctx
            .paneds
            .borrow()
            .iter()
            .find(|split| split.path == path)
            .map(|split| split.widget.clone());
        let Some(paned) = paned else {
            return;
        };
        let cell = split_cell_size(&state, workspace, &path);
        (path, active, paned, cell)
    };

    let children = children_extent(&paned);
    if children <= 0 {
        return;
    }
    let step = ((f64::from(children) * RESIZE_STEP).round() as i32).max(1);
    let current = paned.position();
    let cell_extent = cell_extent(cell, paned.orientation());
    let (leading, trailing) = split_chrome(ctx, &path);
    let target = crate::size::stepped_position(
        current,
        step,
        cell_extent,
        children,
        paned.min_position(),
        paned.max_position(),
        chrome_along(leading, paned.orientation()),
        chrome_along(trailing, paned.orientation()),
        grows,
    );
    if target == current {
        return;
    }
    paned.set_position(target);
    let ratio = target as f64 / children as f64;
    if let Some(workspace) = ctx.state.borrow_mut().workspaces.get_mut(active) {
        workspace.nodes.set_ratio_at(&path, ratio);
    }
    sync_ratios_to_widgets(ctx);
    reconcile_panes(ctx);
}

/// The nearest split of `axis` above `pane`, as a path from the root.
///
/// Left and Right act on the nearest side-by-side split above the pane, Up and
/// Down on the nearest stacked split: that is the divider which bounds the pane
/// on the arrow's axis, even when a split of the other orientation sits
/// between them.
fn divider_path_for_pane(nodes: &Node, pane: PaneId, axis: Orientation) -> Option<Vec<usize>> {
    let path = find_pane_path(nodes, pane)?;
    // Every prefix of the path names a split above the pane; the longest one
    // is the nearest.
    for depth in (0..path.len()).rev() {
        let split = &path[..depth];
        if nodes.orientation_at(split) == Some(axis) {
            return Some(split.to_vec());
        }
    }
    None
}

/// The cell metrics that define the grid of the split at `path`.
///
/// The leading leaf owns the grid because the divider quantises its extent.
/// When that terminal has not reported metrics, the trailing leaf is used
/// instead; two terminals in one window share one font and therefore one cell
/// size.
fn split_cell_size(state: &AppState, workspace: &Workspace, path: &[usize]) -> Option<CellSize> {
    split_cell_size_with(&workspace.nodes, path, |id| {
        state.pane(id).and_then(Pane::cell_size)
    })
}

/// Resolve the grid metrics of a split from whichever side has reported them.
///
/// Kept separate from the live state so the fallback order is testable without
/// a terminal.
fn split_cell_size_with(
    nodes: &Node,
    path: &[usize],
    cell_of: impl Fn(PaneId) -> Option<CellSize>,
) -> Option<CellSize> {
    let leading = nodes.first_pane_at(path)?;
    if let Some(cell) = cell_of(leading) {
        return Some(cell);
    }
    let mut trailing = path.to_vec();
    trailing.push(1);
    let trailing = nodes.first_pane_at(&trailing)?;
    cell_of(trailing)
}

/// The cell extent along the divider's axis, or zero while metrics are unknown.
fn cell_extent(cell: Option<CellSize>, orientation: gtk::Orientation) -> i32 {
    let Some(cell) = cell else {
        return 0;
    };
    // GTK names the divider; the tree names the split the same way.
    let axis = if orientation == gtk::Orientation::Horizontal {
        Orientation::Vertical
    } else {
        Orientation::Horizontal
    };
    crate::size::minimum_cell(cell, axis)
}

/// The space the two children of a paned share, with the divider excluded.
///
/// Taken from the children's allocations rather than `total - 1`: a theme
/// divider can be wider than one pixel, and using the wrong extent makes the
/// ratio round-trip land one or more pixels away from the position the pointer
/// chose.
fn children_extent(paned: &gtk::Paned) -> i32 {
    let horizontal = paned.orientation() == gtk::Orientation::Horizontal;
    let measure = |child: gtk::Widget| {
        if horizontal {
            child.width()
        } else {
            child.height()
        }
    };
    let start = paned.start_child().map(measure).unwrap_or(0);
    let end = paned.end_child().map(measure).unwrap_or(0);
    if start > 0 && end > 0 {
        start + end
    } else {
        // No allocation yet: the space is unknown rather than one pixel. A
        // caller that treated this as usable would divide by a made-up extent
        // and write a bogus ratio after a split or workspace switch.
        0
    }
}

/// The divider's own extent, measured from the space its children do not use.
fn divider_extent(paned: &gtk::Paned) -> i32 {
    let children = children_extent(paned);
    if children <= 0 {
        return 0;
    }
    let total = if paned.orientation() == gtk::Orientation::Horizontal {
        paned.width()
    } else {
        paned.height()
    };
    (total - children).max(1)
}

/// The chrome the leading and trailing sides of a split spend along both axes.
///
/// The split's path names the two branches, and each branch's first pane owns
/// the frame that the divider actually sizes. A pane that has not been built or
/// allocated contributes zero, which falls back to the cell-only floor.
fn split_chrome(ctx: &Window, path: &[usize]) -> ((i32, i32), (i32, i32)) {
    let state = ctx.state.borrow();
    let workspace = state.workspaces.active();
    let chrome = |id: Option<crate::tree::PaneId>| {
        id.and_then(|id| state.pane(id))
            .map(|pane| pane.chrome())
            .unwrap_or((0, 0))
    };
    let leading = chrome(workspace.nodes.first_pane_at(path));
    let mut trailing_path = path.to_vec();
    trailing_path.push(1);
    let trailing = chrome(workspace.nodes.first_pane_at(&trailing_path));
    (leading, trailing)
}

/// The leading leaf's live frame dimensions for a split.
///
/// The paned's own size is the whole leading branch, which can contain a
/// nested split; the hint must describe the terminal that actually leads, so
/// the leaf's frame is measured instead.
fn leading_frame_size(ctx: &Window, path: &[usize]) -> Option<(i32, i32)> {
    let state = ctx.state.borrow();
    let workspace = state.workspaces.active();
    let id = workspace.nodes.first_pane_at(path)?;
    state.pane(id)?.frame_size()
}

/// Pick the chrome extent that lies along a paned's divider axis.
fn chrome_along(chrome: (i32, i32), orientation: gtk::Orientation) -> i32 {
    if orientation == gtk::Orientation::Horizontal {
        chrome.0
    } else {
        chrome.1
    }
}

/// The leading edge of a divider in the paned's own coordinates.
///
/// GTK mirrors a right-to-left horizontal paned: the stored position counts
/// from the start side, which is the right edge on screen. Hit-testing and hint
/// placement need the edge the user can see, so the mirror is applied here.
fn physical_divider_position(paned: &gtk::Paned) -> i32 {
    let horizontal = paned.orientation() == gtk::Orientation::Horizontal;
    if horizontal && paned.direction() == gtk::TextDirection::Rtl {
        (paned.width() - paned.position() - divider_extent(paned)).max(0)
    } else {
        paned.position()
    }
}

/// The split whose divider is under `(x, y)` in pane-area coordinates.
fn split_at(ctx: &Window, x: f64, y: f64) -> Option<(Vec<usize>, gtk::Paned)> {
    // Innermost first: overlapping bands must resolve to the divider the user
    // can actually see, which is the deepest one.
    for split in ctx.paneds.borrow().iter().rev() {
        let paned = &split.widget;
        if paned.width() <= 0 || paned.height() <= 0 {
            continue;
        }
        // The point arrives in pane-area coordinates. `compute_point` converts
        // from the receiver to the target, so the receiver must be the area;
        // the reverse call fed nested paneds their offset twice.
        let point = match ctx
            .pane_area
            .compute_point(paned, &gtk::graphene::Point::new(x as f32, y as f32))
        {
            Some(point) => point,
            None => continue,
        };
        let horizontal = paned.orientation() == gtk::Orientation::Horizontal;
        let along = f64::from(if horizontal { point.x() } else { point.y() });
        let cross = f64::from(if horizontal { point.y() } else { point.x() });
        let cross_extent = if horizontal {
            paned.height()
        } else {
            paned.width()
        };
        if cross < 0.0 || cross >= f64::from(cross_extent) {
            continue;
        }
        // The visible handle is mirrored in RTL; `position()` is the logical
        // start, so hit-testing it directly would miss the handle the user sees.
        let start = f64::from(physical_divider_position(paned));
        let end = start + f64::from(divider_extent(paned));
        if (start - DIVIDER_SLOP..=end + DIVIDER_SLOP).contains(&along) {
            return Some((split.path.clone(), paned.clone()));
        }
    }
    None
}

/// Install the application's pointer handling for split dividers.
///
/// GTK's own drag claims the handle before a controller added later can drive
/// it, and its `set_position` cannot be snapped without a second writer. The
/// controller on the pane area is an ancestor: it claims the press when it is
/// in a divider band, before the paned's own gesture sees it, and then drives
/// the divider with snapped positions. A click gesture is added first so it
/// can claim the second press of a double click before the drag starts.
fn install_divider_pointer(ctx: &Window) {
    let drag = gtk::GestureDrag::new();
    drag.set_button(gtk::gdk::BUTTON_PRIMARY);
    drag.set_propagation_phase(gtk::PropagationPhase::Capture);
    drag.connect_begin({
        let ctx = ctx.handle();
        move |gesture, sequence| begin_divider_press(&ctx, gesture, sequence)
    });
    drag.connect_drag_begin({
        let ctx = ctx.handle();
        move |_, _, _| show_divider_hint(&ctx)
    });
    drag.connect_drag_update({
        let ctx = ctx.handle();
        move |_, dx, dy| update_divider_drag(&ctx, dx, dy)
    });
    drag.connect_drag_end({
        let ctx = ctx.handle();
        move |_, _, _| end_divider_drag(&ctx)
    });
    drag.connect_end({
        let ctx = ctx.handle();
        move |_, _| end_divider_drag(&ctx)
    });
    drag.connect_cancel({
        let ctx = ctx.handle();
        move |_, _| cancel_divider_drag(&ctx)
    });
    ctx.pane_area.add_controller(drag);
}

/// Claim a press that falls on a divider, before the paned's own drag does.
fn begin_divider_press(
    ctx: &Window,
    gesture: &gtk::GestureDrag,
    sequence: Option<&gtk::gdk::EventSequence>,
) {
    {
        let state = ctx.state.borrow();
        if state.exiting || state.session_closing {
            return;
        }
    }
    let Some((x, y)) = gesture.point(sequence) else {
        return;
    };
    let Some((path, paned)) = split_at(ctx, x, y) else {
        return;
    };
    let now = glib::monotonic_time();
    let double = ctx.divider_press.borrow().as_ref().is_some_and(|last| {
        last.path == path
            && now.saturating_sub(last.at) <= 400_000
            && (x - last.x).hypot(y - last.y) <= DIVIDER_CLICK_SLOP
    });
    if double {
        ctx.divider_press.borrow_mut().take();
        gesture.set_state(gtk::EventSequenceState::Claimed);
        reset_split_to_even(ctx, &paned, &path);
        return;
    }
    *ctx.divider_press.borrow_mut() = Some(DividerPress {
        path: path.clone(),
        at: now,
        x,
        y,
    });
    gesture.set_state(gtk::EventSequenceState::Claimed);
    let cell = {
        let state = ctx.state.borrow();
        let workspace = state.workspaces.active();
        split_cell_size(&state, workspace, &path)
    };
    *ctx.divider_drag.borrow_mut() = Some(DividerDrag {
        start_position: paned.position(),
        paned,
        cell,
        path,
    });
}

/// Show the hint once the claimed press has become a drag.
fn show_divider_hint(ctx: &Window) {
    let Some((paned, cell, path)) = ctx
        .divider_drag
        .borrow()
        .as_ref()
        .map(|drag| (drag.paned.clone(), drag.cell, drag.path.clone()))
    else {
        return;
    };
    let (leading, _) = split_chrome(ctx, &path);
    let frame = leading_frame_size(ctx, &path);
    update_resize_hint(ctx, &paned, paned.position(), cell, leading, frame);
}

fn update_divider_drag(ctx: &Window, dx: f64, dy: f64) {
    let Some((paned, start, cell, path)) = ctx.divider_drag.borrow().as_ref().map(|drag| {
        (
            drag.paned.clone(),
            drag.start_position,
            drag.cell,
            drag.path.clone(),
        )
    }) else {
        return;
    };
    // A small movement during a click is tolerated by the double-click
    // distance check, so only motion beyond that tolerance makes this a drag.
    // `drag-begin` is not enough to decide: GTK emits it for a claimed press
    // before any motion.
    if dx.hypot(dy) > DIVIDER_CLICK_SLOP {
        ctx.divider_press.borrow_mut().take();
    }
    let horizontal = paned.orientation() == gtk::Orientation::Horizontal;
    let rtl = horizontal && paned.direction() == gtk::TextDirection::Rtl;
    let offset = divider_offset(horizontal, rtl, dx, dy);
    let children = children_extent(&paned);
    if children <= 0 {
        return;
    }
    let (leading, trailing) = split_chrome(ctx, &path);
    let desired = start.saturating_add(offset.round() as i32);
    let target = crate::size::snap_position(
        desired,
        cell_extent(cell, paned.orientation()),
        children,
        paned.min_position(),
        paned.max_position(),
        chrome_along(leading, paned.orientation()),
        chrome_along(trailing, paned.orientation()),
    );
    paned.set_position(target);
    let frame = leading_frame_size(ctx, &path);
    update_resize_hint(ctx, &paned, target, cell, leading, frame);
}

/// The pointer distance along a divider's axis, mirrored for a right-to-left
/// horizontal paned exactly as GTK's own drag does.
fn divider_offset(horizontal: bool, rtl: bool, dx: f64, dy: f64) -> f64 {
    let offset = if horizontal { dx } else { dy };
    if horizontal && rtl {
        -offset
    } else {
        offset
    }
}

fn end_divider_drag(ctx: &Window) {
    if ctx.divider_drag.borrow_mut().take().is_none() {
        return;
    }
    ctx.resize_hint.set_visible(false);
    sync_ratios_to_widgets(ctx);
    reconcile_panes(ctx);
}

/// End a cancelled drag, dropping the double-click candidate with it.
///
/// A cancelled gesture was never a completed click; keeping the press would
/// let the next press on the same divider reset the split.
fn cancel_divider_drag(ctx: &Window) {
    ctx.divider_press.borrow_mut().take();
    end_divider_drag(ctx);
}

fn reset_split_to_even(ctx: &Window, paned: &gtk::Paned, path: &[usize]) {
    let children = children_extent(paned);
    if children <= 0 {
        return;
    }
    let target = ((f64::from(children) * 0.5).round() as i32)
        .clamp(paned.min_position(), paned.max_position());
    paned.set_position(target);
    {
        let mut state = ctx.state.borrow_mut();
        state.workspaces.active_mut().nodes.set_ratio_at(path, 0.5);
    }
    sync_ratios_to_widgets(ctx);
    reconcile_panes(ctx);
}

/// The hint's text: a share, and the leading pane's cells when they are known.
///
/// Kept separate from the widget so the wording and the no-metrics case are
/// testable without a display.
fn resize_hint_text(percent: i32, sizes: Option<(i32, i32)>) -> String {
    match sizes {
        Some((columns, rows)) => format!("{percent}% · {}×{}", columns.max(1), rows.max(1)),
        None => format!("{percent}%"),
    }
}

/// Show or refresh the size hint beside the divider.
///
/// `chrome` is the leading pane's frame-minus-terminal extents and `frame` its
/// live frame size. They report the terminal's own size: the frame can have
/// room for a row while the terminal inside it has none, and a nested leading
/// branch is larger than the leaf the hint describes.
fn update_resize_hint(
    ctx: &Window,
    paned: &gtk::Paned,
    position: i32,
    cell: Option<CellSize>,
    chrome: (i32, i32),
    frame: Option<(i32, i32)>,
) {
    let children = children_extent(paned);
    if children <= 0 {
        ctx.resize_hint.set_visible(false);
        return;
    }
    let percent = ((f64::from(position) / f64::from(children)) * 100.0)
        .round()
        .clamp(0.0, 100.0) as i32;
    let sizes = match (cell.filter(|cell| cell.is_usable()), frame) {
        (Some(cell), Some((width, height))) => {
            let horizontal = paned.orientation() == gtk::Orientation::Horizontal;
            let (along, cross) = if horizontal {
                (width, height)
            } else {
                (height, width)
            };
            Some(crate::size::hint_terminal_size(
                horizontal, along, cross, cell, chrome,
            ))
        }
        _ => None,
    };
    let text = resize_hint_text(percent, sizes);
    ctx.resize_hint.set_text(&text);
    ctx.resize_hint.set_visible(true);
    // Both positions can produce the same label size, so changing the text
    // alone does not guarantee another overlay allocation.
    ctx.pane_overlay.queue_allocate();
}

// GTK allocates the main child before positioning overlays. At this point
// the visible frame has moved, even if the drag event ran before layout.
// Using an allocation also keeps previous margins out of the measured size.
fn resize_hint_bounds(
    overlay: &gtk::Overlay,
    hint: &gtk::Widget,
    paned: &gtk::Paned,
) -> Option<gtk::gdk::Rectangle> {
    let horizontal = paned.orientation() == gtk::Orientation::Horizontal;
    let adjacent = if horizontal && paned.direction() == gtk::TextDirection::Rtl {
        paned.start_child()
    } else {
        paned.end_child()
    }?;
    let bounds = adjacent.compute_bounds(overlay)?;
    let (_, width, _, _) = hint.measure(gtk::Orientation::Horizontal, -1);
    let (_, height, _, _) = hint.measure(gtk::Orientation::Vertical, -1);
    let gap = 8.0;
    let (x, y) = if horizontal {
        (
            bounds.x() + gap,
            bounds.y() + (bounds.height() - height as f32) / 2.0,
        )
    } else {
        (
            bounds.x() + (bounds.width() - width as f32) / 2.0,
            bounds.y() + gap,
        )
    };
    Some(gtk::gdk::Rectangle::new(
        (x.round() as i32).clamp(0, (overlay.width() - width).max(0)),
        (y.round() as i32).clamp(0, (overlay.height() - height).max(0)),
        width,
        height,
    ))
}

/// The path from the root to the split holding `pane`.
fn find_pane_path(nodes: &Node, pane: PaneId) -> Option<Vec<usize>> {
    fn walk(node: &Node, pane: PaneId, path: &mut Vec<usize>) -> Option<Vec<usize>> {
        match node {
            Node::Pane { id } => (*id == pane).then(|| path.clone()),
            Node::Split { first, second, .. } => {
                path.push(0);
                if let Some(found) = walk(first, pane, path) {
                    return Some(found);
                }
                path.pop();
                path.push(1);
                if let Some(found) = walk(second, pane, path) {
                    return Some(found);
                }
                path.pop();
                None
            }
        }
    }
    walk(nodes, pane, &mut Vec::new())
}

fn focus_direction(ctx: &Window, direction: Direction) {
    let moved = ctx
        .state
        .borrow_mut()
        .workspaces
        .active_mut()
        .focus_direction(direction.into());
    if moved {
        apply_focus(ctx);
        refresh_slots(ctx);
    }
}

fn new_workspace(ctx: &Window) {
    if !ctx.state.borrow().session_ready || ctx.state.borrow().session_closing {
        return;
    }
    let id = ctx.state.borrow_mut().allocate();
    let Some(id) = id else {
        eprintln!("among: cannot create another terminal: pane identifiers are exhausted");
        return;
    };
    {
        // The borrow is confined to this block: `rebuild` borrows the state
        // again, and holding it here would panic.
        let mut state = ctx.state.borrow_mut();
        let count = state.workspaces.len() + 1;
        let name = format!("project {count}");
        // The colour comes from the set, which is what knows what is taken.
        let colour = state.workspaces.next_colour();
        state
            .workspaces
            .push_active(Workspace::new(name, id, colour));
    }
    ctx.summary_requested.borrow_mut().clear();
    rebuild(ctx);
}

fn split_focused(ctx: &Window) {
    // An expanded pane is the only pane on screen. Splitting it would create and
    // focus a pane hidden behind the expansion, so the request waits until the
    // layout is restored. Checking here also keeps a refused request from
    // consuming a pane id.
    if ctx.state.borrow().workspaces.active().is_zoomed() {
        return;
    }
    let focused = ctx.state.borrow().workspaces.active().focused;
    let new_id = ctx.state.borrow_mut().allocate();
    let Some(new_id) = new_id else {
        eprintln!("among: cannot create another terminal: pane identifiers are exhausted");
        return;
    };

    // Orientation comes from the focused pane's own shape, computed from the
    // tree and the area's size. Reading a widget instead would use an
    // allocation that is stale or absent right after a rebuild, which is why
    // splits used to come out vertical every time.
    let area = (ctx.pane_area.width(), ctx.pane_area.height());
    let (width, height) = {
        let state = ctx.state.borrow();
        let workspace = state.workspaces.active();
        crate::size::pane_box(&workspace.nodes, area.0, area.1, focused)
            .unwrap_or_else(|| state.pane(focused).map(|p| p.extent()).unwrap_or((0, 0)))
    };

    let created = ctx
        .state
        .borrow_mut()
        .workspaces
        .active_mut()
        .split_focused(width, height, new_id);

    if created.is_none() {
        // The model refuses a split while a pane is expanded; the guard above
        // answers that request before an id is allocated. Reaching this branch
        // means the tree could not find the focused pane.
        return;
    }
    rebuild(ctx);
}

/// Close the focused pane, cascading to the workspace and then to exit.
fn close_focused(ctx: &Window) {
    let focused = ctx.state.borrow().workspaces.active().focused;
    close_pane(ctx, focused);
}

/// Close a pane, cascading to its workspace and then to the application.
///
/// One implementation for every way a pane ends — by key binding, by the pane
/// closing itself when its process exits, or by any future caller — so the
/// cascade cannot differ between them.
fn close_pane(ctx: &Window, pane: PaneId) {
    // Which workspace holds it, since an exit can arrive for a pane in a
    // workspace the user is not looking at.
    let owner = {
        let state = ctx.state.borrow();
        state
            .workspaces
            .workspaces()
            .iter()
            .position(|ws| ws.panes().contains(&pane))
    };
    let Some(owner) = owner else {
        // Already gone: closing twice must not disturb a second pane.
        return;
    };

    let was_last_pane = {
        let mut state = ctx.state.borrow_mut();
        update_plugin_context(&mut state);
        let Some(workspace) = state.workspaces.get_mut(owner) else {
            return;
        };
        let last = workspace.panes().len() <= 1;
        if !last {
            workspace.close(pane);
        }
        last
    };

    if !was_last_pane {
        ctx.state
            .borrow_mut()
            .plugins
            .broadcast_event(EventKind::PaneClosed, pane.0, None);
        prune_panes(ctx);
        rebuild(ctx);
        // Reparenting on process exit can unmap the survivor until this turn
        // finishes. Restore keyboard focus once GTK has attached it again.
        if owner == ctx.state.borrow().workspaces.active_index() {
            let refresh = ctx.handle();
            glib::idle_add_local_once(move || apply_focus(&refresh));
        }
        return;
    }

    // It was the workspace's last pane, so the workspace goes with it.
    if ctx.state.borrow().workspaces.len() > 1 {
        broadcast_plugin_event(
            &mut ctx.state.borrow_mut(),
            EventKind::PaneClosed,
            pane.0,
            None,
        );
        if ctx.state.borrow_mut().workspaces.remove(owner).is_some() {
            ctx.summary_requested.borrow_mut().clear();
            prune_panes(ctx);
            rebuild(ctx);
        }
        return;
    }

    // The last workspace is left, so closing it ends the application — but only
    // after the user confirms, because every terminal's process goes with it.
    confirm_exit(ctx);
}

/// Drop pane widgets whose panes no longer exist in any workspace.
fn prune_panes(ctx: &Window) {
    let live: Vec<PaneId> = {
        let state = ctx.state.borrow();
        state
            .workspaces
            .workspaces()
            .iter()
            .flat_map(|workspace| workspace.panes())
            .collect()
    };
    let mut state = ctx.state.borrow_mut();
    if let Some(bells) = &state.bells {
        bells.retain(&live);
    }
    state.panes.retain(|id, _| live.contains(id));
    update_plugin_context(&mut state);
    let count = state.workspaces.len();
    state.store.retain_panes(&live);
    state.store.retain_workspaces(count);
}

/// Ask whether to exit, showing how much is still running.
///
/// The count matters: closing one idle terminal and closing three panes running
/// a deployment are not the same decision, and the dialog should say which it is.
///
/// The dialog is asynchronous, so nothing is closed here: `Cancel` is the
/// default and the close response, which means an unattended close cannot end
/// the session. Only an explicit `Exit` response shuts the application down.
fn confirm_exit(ctx: &Window) {
    let running: usize = {
        let state = ctx.state.borrow();
        state
            .workspaces
            .workspaces()
            .iter()
            .map(|workspace| workspace.panes().len())
            .sum()
    };

    let dialog = adw::AlertDialog::builder()
        .heading("Close the last terminal?")
        .body(format!(
            "This ends the application and the {running} terminal{} still running in it.",
            if running == 1 { "" } else { "s" }
        ))
        .build();
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("exit", "Exit");
    dialog.set_response_appearance("exit", adw::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");

    dialog.connect_response(None, {
        let ctx = ctx.handle();
        move |dialog, response| {
            if response == "exit" {
                quit(&ctx);
            }
            dialog.close();
        }
    });

    dialog.present(Some(&ctx.window));
}

/// Shut down cleanly: stop the plugins, then close the window.
fn quit(ctx: &Window) {
    if ctx.state.borrow().session_closing {
        return;
    }
    if ctx.state.borrow().session_ready {
        let snapshot = capture_session(ctx);
        match snapshot {
            Ok(snapshot) => {
                let mut state = ctx.state.borrow_mut();
                if let Some(writer) = &state.session_writer {
                    writer.submit(snapshot, true);
                    state.session_closing = true;
                    return;
                }
                drop(state);
                session_warning(
                    ctx,
                    "Session storage is unavailable; the current session has not been saved.",
                );
            }
            Err(error) => {
                session_warning(ctx, &error);
            }
        }
        ctx.state.borrow_mut().session_closing = true;
        confirm_unsaved_exit(ctx);
        return;
    }
    finish_quit(ctx);
}

fn confirm_unsaved_exit(ctx: &Window) {
    let dialog = adw::AlertDialog::builder().heading("Close without saving the session?")
        .body("The current session could not be saved. The previous complete snapshot, if any, is retained unless a durability warning reports otherwise.").build();
    dialog.add_response("cancel", "Keep open");
    dialog.add_response("exit", "Exit anyway");
    dialog.set_response_appearance("exit", adw::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");
    dialog.connect_response(None, {
        let ctx = ctx.handle();
        move |_, response| {
            if response == "exit" {
                finish_quit(&ctx);
            } else {
                let writer = crate::session::path()
                    .ok_or_else(|| "session storage path is unavailable".to_string())
                    .and_then(crate::session::Writer::new);
                {
                    let mut state = ctx.state.borrow_mut();
                    state.session_closing = false;
                    state.session_saved = None;
                    state.session_submitted = None;
                    state.session_writer = None;
                }
                match writer {
                    Ok(writer) => ctx.state.borrow_mut().session_writer = Some(writer),
                    Err(error) => session_warning(&ctx, &error),
                }
                let focus = ctx.handle();
                glib::idle_add_local_once(move || apply_focus(&focus));
            }
        }
    });
    dialog.present(Some(&ctx.window));
}

fn finish_quit(ctx: &Window) {
    // Recorded first, so the window's close handler lets the close through
    // instead of asking a second time.
    ctx.state.borrow_mut().exiting = true;
    ctx.state.borrow_mut().session_closing = false;
    // Shutdown is already confirmed and its final snapshot committed (or the
    // user explicitly chose unsaved exit). A closing modal must not intercept
    // another close request and leave a blank application window alive.
    ctx.window.destroy();
}

fn capture_session(ctx: &Window) -> Result<crate::session::Snapshot, String> {
    let state = ctx.state.borrow();
    crate::session::Snapshot::capture(&state.workspaces, |id| {
        state.pane(id).and_then(Pane::cwd).or_else(|| {
            state
                .workspaces
                .workspaces()
                .iter()
                .flat_map(|workspace| &workspace.cwd)
                .find(|(pane, _)| *pane == id)
                .and_then(|(_, cwd)| cwd.clone())
        })
    })
}

fn session_warning(ctx: &Window, message: &str) {
    let mut state = ctx.state.borrow_mut();
    if state.session_problem == message {
        return;
    }
    eprintln!("among: session: {message}");
    state.session_problem = message.to_string();
    let status = state.storage_status();
    state.settings_status.splice(0, 1, &[&status]);
}

fn session_restore_warning(ctx: &Window, message: &str) {
    let mut state = ctx.state.borrow_mut();
    if !state
        .session_restore_warnings
        .iter()
        .any(|warning| warning == message)
    {
        eprintln!("among: session restore: {message}");
        state.session_restore_warnings.push(message.into());
        let status = state.storage_status();
        state.settings_status.splice(0, 1, &[&status]);
    }
}

fn start_session(ctx: &Window, snapshot: Option<&crate::session::Snapshot>) {
    if ctx.state.borrow().session_ready {
        return;
    }
    if let Some(snapshot) = snapshot {
        match snapshot.restore() {
            Ok((workspaces, allocator)) => {
                let mut state = ctx.state.borrow_mut();
                state.workspaces = workspaces;
                state.allocator = allocator;
                ctx.summary_requested.borrow_mut().clear();
            }
            Err(error) => session_warning(ctx, &error),
        }
    }
    let ids: Vec<_> = ctx
        .state
        .borrow()
        .workspaces
        .workspaces()
        .iter()
        .flat_map(Workspace::panes)
        .collect();
    for id in ids {
        ensure_pane(ctx, id);
    }
    ctx.state.borrow_mut().session_ready = true;
    rebuild(ctx);
    let focus = ctx.handle();
    glib::idle_add_local_once(move || apply_focus(&focus));
}

fn begin_session(
    ctx: &Window,
    writer: fn(std::path::PathBuf) -> Result<crate::session::Writer, String>,
) {
    let Some(path) = crate::session::path() else {
        session_warning(
            ctx,
            "HOME and XDG_DATA_HOME are unset; session storage is unavailable.",
        );
        start_session(ctx, None);
        return;
    };
    let previous = match crate::session::load(&path) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            session_warning(ctx, &error);
            None
        }
    };
    match writer(path) {
        Ok(writer) => ctx.state.borrow_mut().session_writer = Some(writer),
        Err(error) => session_warning(ctx, &error),
    }
    install_session_checkpoints(ctx);
    let Some(previous) = previous else {
        start_session(ctx, None);
        return;
    };
    let dialog = adw::AlertDialog::builder()
        .heading("Restore the previous session?")
        .body("Restore workspace names, pane layouts and directories. Terminals start fresh shells; previous commands and processes will not resume.")
        .build();
    dialog.add_response("new", "Start new");
    dialog.add_response("restore", "Restore");
    dialog.set_default_response(Some("new"));
    dialog.set_close_response("exit");
    if std::env::var_os("AMONG_SELFCHECK").is_some() {
        dialog.connect_close_attempt(|_| eprintln!("among: restore_dialog_close_attempt"));
    }
    // Adw routes a window-manager close through the modal dialog first. Treat
    // that as exit, not an implicit decision to overwrite the saved session.
    let escape = gtk::EventControllerKey::new();
    escape.set_propagation_phase(gtk::PropagationPhase::Capture);
    let weak_dialog = dialog.downgrade();
    escape.connect_key_pressed(move |_, key, _, modifiers| {
        if std::env::var_os("AMONG_SELFCHECK").is_some() {
            eprintln!("among: restore_dialog_key={key:?} modifiers={modifiers:?}");
        }
        if key == gtk::gdk::Key::Escape {
            if let Some(dialog) = weak_dialog.upgrade() {
                dialog.set_close_response("new");
                dialog.force_close();
            }
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    dialog.add_controller(escape);
    dialog.connect_response(None, {
        let ctx = ctx.handle();
        move |_, response| {
            if std::env::var_os("AMONG_SELFCHECK").is_some() {
                eprintln!("among: restore_dialog_response={response}");
            }
            if ctx.state.borrow().exiting {
                return;
            }
            if response == "exit" {
                finish_quit(&ctx);
                return;
            }
            start_session(&ctx, (response == "restore").then_some(&previous));
        }
    });
    dialog.present(Some(&ctx.window));
}

fn install_session_checkpoints(ctx: &Window) {
    let checkpoint = ctx.handle();
    glib::timeout_add_local(Duration::from_secs(2), move || {
        if checkpoint.state.borrow().exiting {
            return glib::ControlFlow::Break;
        }
        if !checkpoint.state.borrow().session_ready || checkpoint.state.borrow().session_closing {
            return glib::ControlFlow::Continue;
        }
        if checkpoint.state.borrow().session_writer.is_none() {
            if let Some(path) = crate::session::path() {
                match crate::session::Writer::new(path) {
                    Ok(writer) => checkpoint.state.borrow_mut().session_writer = Some(writer),
                    Err(error) => session_warning(&checkpoint, &error),
                }
            }
        }
        match capture_session(&checkpoint) {
            Ok(snapshot) => {
                let mut state = checkpoint.state.borrow_mut();
                if state.session_saved.as_ref() != Some(&snapshot)
                    && state.session_submitted.as_ref() != Some(&snapshot)
                {
                    if let Some(writer) = &state.session_writer {
                        writer.submit(snapshot.clone(), false);
                        if std::env::var_os("AMONG_SELFCHECK").is_some() {
                            eprintln!("among[session-write]: checkpoint_submitted=true");
                        }
                        state.session_submitted = Some(snapshot);
                    }
                }
            }
            Err(error) => session_warning(&checkpoint, &error),
        }
        glib::ControlFlow::Continue
    });
    let poll = ctx.handle();
    glib::timeout_add_local(Duration::from_millis(50), move || {
        if poll.state.borrow().exiting {
            return glib::ControlFlow::Break;
        }
        let completions = poll
            .state
            .borrow()
            .session_writer
            .as_ref()
            .map(|writer| writer.drain())
            .unwrap_or_default();
        for completion in completions {
            {
                let mut state = poll.state.borrow_mut();
                if state.session_submitted.as_ref() == Some(&completion.snapshot) {
                    state.session_submitted = None;
                }
            }
            match completion.result {
                Ok(()) => {
                    let mut state = poll.state.borrow_mut();
                    state.session_saved = Some(completion.snapshot);
                    state.session_problem.clear();
                    let status = state.storage_status();
                    state.settings_status.splice(0, 1, &[&status]);
                    drop(state);
                    if completion.final_write {
                        if std::env::var_os("AMONG_SELFCHECK").is_some() {
                            eprintln!("among[session-write]: final_saved=true");
                        }
                        finish_quit(&poll);
                    }
                }
                Err(error) => {
                    session_warning(&poll, &error);
                    if completion.final_write {
                        confirm_unsaved_exit(&poll);
                    }
                }
            }
        }
        glib::ControlFlow::Continue
    });
}

/// Width of the sidebar when it is showing the strip.
///
/// Wide enough for a terminal icon and a two-digit count, which is all the strip
/// shows, and narrow enough that the terminals keep almost the whole window.
const STRIP_WIDTH: f64 = 56.0;
const EXPANDED_MIN_WIDTH: f64 = 180.0;
const EXPANDED_MAX_WIDTH: f64 = 320.0;

/// Show the sidebar as either the full list or the narrow strip.
///
/// One path for the header button and anything else that toggles it, so the
/// model, the width, and the rebuilt rows cannot disagree.
fn set_sidebar_collapsed(ctx: &Window, collapsed: bool) {
    {
        let mut state = ctx.state.borrow_mut();
        if state.sidebar_collapsed == collapsed {
            return;
        }
        state.sidebar_collapsed = collapsed;
    }
    apply_sidebar_width(ctx);
    rebuild_sidebar(ctx, false);
}

/// Apply the sidebar's width for the current presentation.
fn apply_sidebar_width(ctx: &Window) {
    let (collapsed, preferred) = {
        let state = ctx.state.borrow();
        (state.sidebar_collapsed, state.sidebar_width)
    };
    let split_view = &ctx.split_view;
    ctx.sidebar_resize.set_visible(!collapsed);
    if collapsed {
        split_view.set_sidebar_width_unit(adw::LengthUnit::Sp);
        split_view.set_min_sidebar_width(STRIP_WIDTH);
        split_view.set_max_sidebar_width(STRIP_WIDTH);
    } else if let Some(preferred) = preferred {
        let available = if split_view.width() > 0 {
            split_view.width()
        } else {
            ctx.window.default_width()
        };
        let (minimum, maximum) = sidebar_width_limits(available);
        let width = preferred.clamp(minimum, maximum);
        split_view.set_sidebar_width_unit(adw::LengthUnit::Px);
        // Keep a small minimum: fixing both limits to the preferred width would
        // prevent the window manager from shrinking a wide saved sidebar.
        split_view.set_min_sidebar_width(minimum);
        split_view.set_max_sidebar_width(width);
        split_view
            .set_sidebar_width_fraction((width / f64::from(available.max(1))).clamp(0.0, 1.0));
    } else {
        split_view.set_sidebar_width_unit(adw::LengthUnit::Sp);
        split_view.set_min_sidebar_width(EXPANDED_MIN_WIDTH);
        split_view.set_max_sidebar_width(EXPANDED_MAX_WIDTH);
        split_view.set_sidebar_width_fraction(0.25);
    }
}

fn sidebar_width_limits(available: i32) -> (f64, f64) {
    let maximum = (f64::from(available) - 240.0).max(1.0);
    (EXPANDED_MIN_WIDTH.min(maximum), maximum)
}

fn install_sidebar_resize(ctx: &Window) {
    let drag = gtk::GestureDrag::new();
    drag.set_button(1);
    drag.set_propagation_phase(gtk::PropagationPhase::Capture);
    let start = Rc::new(std::cell::Cell::new(None));
    drag.connect_drag_begin({
        let ctx = ctx.handle();
        let start = start.clone();
        move |gesture, x, y| {
            start.set(None);
            let on_edge = ctx
                .sidebar_resize
                .compute_bounds(&ctx.split_view)
                .is_some_and(|rect| {
                    x >= f64::from(rect.x())
                        && x < f64::from(rect.x() + rect.width())
                        && y >= f64::from(rect.y())
                        && y < f64::from(rect.y() + rect.height())
                });
            if ctx.state.borrow().sidebar_collapsed || !on_edge {
                gesture.set_state(gtk::EventSequenceState::Denied);
                return;
            }
            start.set(
                ctx.split_view
                    .sidebar()
                    .map(|sidebar| f64::from(sidebar.width())),
            );
            gesture.set_state(gtk::EventSequenceState::Claimed);
        }
    });
    drag.connect_drag_update({
        let ctx = ctx.handle();
        let start = start.clone();
        move |_, offset, _| {
            if let Some(initial) = start.get() {
                resize_sidebar(&ctx, initial + offset);
            }
        }
    });
    drag.connect_drag_end({
        let ctx = ctx.handle();
        move |_, offset, _| {
            if let Some(initial) = start.take() {
                if offset.abs() >= 1.0 && !ctx.state.borrow().sidebar_collapsed {
                    resize_sidebar(&ctx, initial + offset);
                    let preferred = ctx.state.borrow().sidebar_width;
                    if let Some(width) = preferred {
                        let result = ctx.state.borrow_mut().settings.sidebar_width_changed(width);
                        report_settings_save(&ctx, result);
                    }
                }
                apply_focus(&ctx);
            }
        }
    });
    // Gesture offsets must be relative to a stationary widget. Attaching to the
    // moving edge subtracts its own movement and makes the width lag the pointer.
    ctx.split_view.add_controller(drag);
}

fn resize_sidebar(ctx: &Window, width: f64) {
    if !width.is_finite() || ctx.state.borrow().sidebar_collapsed {
        return;
    }
    let (minimum, maximum) = sidebar_width_limits(ctx.split_view.width());
    ctx.state.borrow_mut().sidebar_width = Some(width.clamp(minimum, maximum));
    apply_sidebar_width(ctx);
}

/// Whether anything would be lost by closing the window now.
fn has_running_terminals(ctx: &Window) -> bool {
    ctx.state
        .borrow()
        .workspaces
        .workspaces()
        .iter()
        .any(|workspace| !workspace.panes().is_empty())
}

/// Pump plugins, re-derive sizes, and refresh slots on a timer.
fn install_tick(ctx: &Window) {
    let tick = ctx.handle();
    glib::timeout_add_local(Duration::from_millis(TICK_MS.into()), move || {
        if tick.state.borrow().exiting {
            return glib::ControlFlow::Break;
        }
        tick.on_tick();
        glib::ControlFlow::Continue
    });
}

impl Window {
    /// A handle to the same window state, used by signal handlers.
    fn handle(&self) -> Window {
        Window {
            state: self.state.clone(),
            workspace_list: self.workspace_list.clone(),
            sidebar_scroller: self.sidebar_scroller.clone(),
            workspace_drag_source: self.workspace_drag_source.clone(),
            pane_area: self.pane_area.clone(),
            pane_overlay: self.pane_overlay.clone(),
            resize_hint: self.resize_hint.clone(),
            divider_drag: self.divider_drag.clone(),
            divider_press: self.divider_press.clone(),
            header_bar: self.header_bar.clone(),
            workspace_header: self.workspace_header.clone(),
            app_header: self.app_header.clone(),
            app_footer: self.app_footer.clone(),
            sidebar_resize: self.sidebar_resize.clone(),
            split_view: self.split_view.clone(),
            window: self.window.clone(),
            paneds: self.paneds.clone(),
            summary_requested: self.summary_requested.clone(),
            collection_cursor: self.collection_cursor.clone(),
            notification_renderer: self.notification_renderer.clone(),
        }
    }

    /// Report that a pane's process exited, naming the status when it is not
    /// zero, because a non-zero status is the part worth noticing.
    fn report_exit(&self, pane: PaneId, status: i32) {
        let message = if status == 0 {
            format!("Terminal {} exited", pane.0)
        } else {
            format!("Terminal {} exited with status {status}", pane.0)
        };
        {
            let mut state = self.state.borrow_mut();
            state.notices_recorded += 1;
            state.last_notice = Some(message.clone());
        }
        eprintln!("among: {message}");
    }

    fn on_tick(&self) {
        if self.state.borrow().exiting {
            return;
        }
        if let Some(bells) = &self.state.borrow().bells {
            bells.observe_focus();
        }
        present_attention(self);
        apply_sidebar_width(self);
        // A pane can settle over several allocations after the pointer stops,
        // especially when returning from the minimum terminal width.
        if self.resize_hint.is_visible() {
            show_divider_hint(self);
        }
        if !self.state.borrow().session_ready || self.state.borrow().session_closing {
            if let Some(bells) = self.state.borrow().bells.clone() {
                bells.poll();
            }
            return;
        }
        // 1. Read whatever plugins wrote, then ask for whatever is missing.
        //    `poll` must come first: without it nothing ever drains a plugin's
        //    output and every slot stays empty.
        {
            let mut state = self.state.borrow_mut();
            update_plugin_context(&mut state);
            state.plugins.poll();
        }
        if let Some(bells) = self.state.borrow().bells.clone() {
            bells.poll();
        }
        notification_ui::refresh(self);
        log_plugin_notices(self);
        collect_plugin_results(self);
        request_plugin_status(self);

        // 2. Push the tree's ratios onto the dividers, then re-derive every
        //    pane's reported size from its allocation.
        sync_ratios_to_widgets(self);
        sync_ratios_to_widgets(self);
        reconcile_panes(self);

        // 3. Refresh slot content, but only where a plugin asked for it.
        let due: Vec<Scope> = {
            let state = self.state.borrow();
            let mut due = Vec::new();
            for workspace in state.workspaces.workspaces() {
                for id in workspace.panes() {
                    if state
                        .store
                        .needs_refresh(Scope::PaneHeader(id), slots::now_ms())
                    {
                        due.push(Scope::PaneHeader(id));
                    }
                    if state
                        .store
                        .needs_refresh(Scope::PaneFooter(id), slots::now_ms())
                    {
                        due.push(Scope::PaneFooter(id));
                    }
                }
            }
            due
        };
        if !due.is_empty() {
            refresh_slots(self);
        }
    }
}

/// Drain plugin notifications without adding UI or changing keyboard focus.
fn log_plugin_notices(ctx: &Window) {
    let notices = ctx.state.borrow_mut().plugins.drain_notices();
    for (plugin, message, _style) in notices {
        eprintln!("among: {plugin}: {message}");
        {
            let mut borrowed = ctx.state.borrow_mut();
            borrowed.notices_recorded += 1;
            borrowed.last_notice = Some(format!("{plugin}: {message}"));
        }
    }
}

/// Turn plugin answers into slot content.
fn collect_plugin_results(ctx: &Window) {
    let results = ctx.state.borrow_mut().plugins.drain_results();
    let mut changed = false;
    let now = slots::now_ms();
    {
        let mut state = ctx.state.borrow_mut();
        for source in state.plugins.drain_invalidated_sources() {
            changed |= state.store.remove_source(&source);
            ctx.summary_requested
                .borrow_mut()
                .retain(|(_, name), _| name != &source);
        }
        for result in results {
            if let Some(index) = parse_summary_scope(&result.scope) {
                // A summary is the compact content shown beside a workspace's
                // name; several plugins may contribute one each.
                if let Some(first) = result.fragments.first() {
                    PluginHost::apply_summary(
                        &mut state.store,
                        index,
                        &result.plugin,
                        &crate::plugin::IncomingSummary {
                            text: first.text.clone(),
                            icon: first.icon.clone(),
                            tooltip: first.tooltip.clone(),
                            style: first.style.as_deref().and_then(|s| s.parse().ok()),
                        },
                    );
                    changed = true;
                }
                continue;
            }
            let Some(scope) = parse_scope(&result.scope) else {
                // A scope the host does not recognise is ignored rather than
                // guessed at, so a plugin cannot target an arbitrary widget.
                continue;
            };
            PluginHost::apply_fragments(
                &mut state.store,
                scope,
                &result.plugin,
                &result.fragments,
                result.refresh,
            );
            // The refresh clock restarts once the answer is in. Without this the
            // contribution's timestamp stays unset and every slot is considered
            // due on every tick, which turns one slow plugin into a request
            // storm that starves the others.
            state.store.mark_collected(scope, &result.plugin, now);
            changed = true;
        }
        // Content from a plugin that has stopped working is withdrawn, so a
        // stale fragment is never left frozen on screen.
        for source in state.plugins.faulted_sources() {
            changed |= state.store.remove_source(&source);
        }
    }
    if changed {
        refresh_slots(ctx);
        rebuild_sidebar(ctx, false);
    }
}

/// Ask healthy plugins for the slots that are due.
fn request_plugin_status(ctx: &Window) {
    #[derive(Clone, Copy)]
    enum Target {
        Slot(Scope),
        Summary(usize),
    }
    let now = slots::now_ms();
    let mut state = ctx.state.borrow_mut();
    update_plugin_context(&mut state);
    let healthy = state.plugins.healthy();

    let mut scopes = vec![
        Target::Slot(Scope::WorkspaceHeader),
        Target::Slot(Scope::AppHeader),
        Target::Slot(Scope::AppFooter),
    ];
    for (index, workspace) in state.workspaces.workspaces().iter().enumerate() {
        scopes.push(Target::Summary(index));
        for id in workspace.panes() {
            scopes.push(Target::Slot(Scope::PaneHeader(id)));
            scopes.push(Target::Slot(Scope::PaneFooter(id)));
        }
    }

    ctx.summary_requested
        .borrow_mut()
        .retain(|(index, name), _| *index < state.workspaces.len() && healthy.contains(name));
    // rotate scopes as well as plugins: even an interval-zero early scope must
    // not repeatedly take queue capacity from a deferred later pane or summary.
    let first = ctx.collection_cursor.get() % scopes.len();
    ctx.collection_cursor.set((first + 1) % scopes.len());
    for offset in 0..scopes.len() {
        match scopes[(first + offset) % scopes.len()] {
            Target::Slot(scope) => {
                let scope_name = crate::plugin::protocol::scope_name(&scope);
                for name in &healthy {
                    if state.store.needs_collection(scope, name, now)
                        && state.plugins.request_status(name, &scope_name).is_some()
                    {
                        state.store.mark_collected(scope, name, now);
                    }
                }
            }
            Target::Summary(index) => {
                let scope_name = crate::plugin::protocol::summary_scope(index);
                for name in &healthy {
                    let key = (index, name.clone());
                    let due = ctx.summary_requested.borrow().get(&key).is_none_or(|last| {
                        *last == 0 || now.saturating_sub(*last) >= SUMMARY_REFRESH_MS
                    });
                    if due && state.plugins.request_status(name, &scope_name).is_some() {
                        ctx.summary_requested.borrow_mut().insert(key, now);
                    }
                }
            }
        }
    }
}

/// Parse a workspace-summary scope, which carries a workspace index.
fn parse_summary_scope(raw: &str) -> Option<usize> {
    raw.strip_prefix("workspace_summary:")?
        .parse::<usize>()
        .ok()
}

/// Parse a scope string sent by the host or returned by a plugin.
fn parse_scope(raw: &str) -> Option<Scope> {
    use crate::slots::Scope;
    // Scopes without an argument carry no colon, so they are matched before
    // the argument-taking ones are split.
    match raw {
        "app_header" => return Some(Scope::AppHeader),
        "app_footer" => return Some(Scope::AppFooter),
        "workspace_header" => return Some(Scope::WorkspaceHeader),
        _ => {}
    }
    let (kind, argument) = raw.split_once(':')?;
    let pane_id = || argument.parse::<u64>().ok().map(PaneId);
    match kind {
        "pane_header" => pane_id().map(Scope::PaneHeader),
        "pane_footer" => pane_id().map(Scope::PaneFooter),
        _ => None,
    }
}

fn reconcile_panes(ctx: &Window) {
    let ids = ctx.state.borrow().workspaces.active().visible_panes();
    for id in ids {
        if let Some(pane) = ctx.state.borrow().pane(id) {
            pane.reconcile();
        }
    }
}

#[cfg(test)]
mod plugin_tests;

#[cfg(test)]
mod bell_tests;
#[cfg(test)]
mod desktop_failure_tests;
#[cfg(test)]
mod desktop_notification_tests;
#[cfg(test)]
mod notification_ui_tests;

#[cfg(test)]
mod tests {
    #[test]
    fn workspace_reorder_remaps_summary_clocks_and_makes_every_source_due() {
        use super::*;
        let mut set = WorkspaceSet::new(Workspace::new("one".into(), PaneId(1), 0));
        set.push_active(Workspace::new("two".into(), PaneId(2), 1));
        let mut clocks = std::collections::BTreeMap::from([
            ((0, "alpha".into()), 100),
            ((1, "beta".into()), 200),
        ]);
        let movement = set.reorder(0, 2).unwrap();
        remap_summary_clocks(&mut clocks, movement);
        assert_eq!(
            clocks,
            std::collections::BTreeMap::from([((1, "alpha".into()), 0), ((0, "beta".into()), 0),])
        );
    }

    #[test]
    fn plugin_context_follows_a_moved_pane_without_touching_its_identity() {
        use super::*;
        let mut set = WorkspaceSet::new(Workspace::new("one".into(), PaneId(1), 0));
        set.push_active(Workspace::new("two".into(), PaneId(2), 1));
        let source = set.workspaces()[0].reference;
        let target = set.workspaces()[1].reference;
        set.move_pane_between(source, target, PaneId(1), Orientation::Vertical)
            .unwrap();
        let indices = workspace_pane_indices(&set);
        assert!(indices.contains(&(PaneId(1), 0)));
        assert!(indices.contains(&(PaneId(2), 0)));
        assert!(!indices.contains(&(PaneId(1), 1)));
        assert_eq!(set.active_index(), 0);
    }

    #[test]
    fn pane_drop_orientation_uses_the_destinations_last_pane() {
        use super::*;
        let mut set = WorkspaceSet::new(Workspace::new("one".into(), PaneId(1), 0));
        set.push_active(Workspace::new("two".into(), PaneId(2), 1));
        let first = set.workspaces()[0].reference;
        let second = set.workspaces()[1].reference;
        assert_eq!(
            pane_drop_orientation(&set, first, (1000, 500)),
            Some(Orientation::Vertical)
        );
        assert_eq!(
            pane_drop_orientation(&set, second, (500, 1000)),
            Some(Orientation::Horizontal)
        );
        set.get_mut(0)
            .unwrap()
            .split_focused(600, 300, PaneId(3))
            .unwrap();
        // The last pane is the newly created one; in a side-by-side split it is
        // narrow and tall even though the workspace is wide.
        assert_eq!(
            pane_drop_orientation(&set, first, (1000, 500)),
            Some(Orientation::Horizontal)
        );
        assert_eq!(pane_drop_orientation(&set, 999, (1000, 500)), None);
    }

    #[test]
    fn pane_drag_rejects_other_panes_stale_sources_exited_processes_and_blocked_interactions() {
        use super::*;
        let none = std::collections::HashMap::new();
        let mut set = WorkspaceSet::new(Workspace::new("one".into(), PaneId(1), 0));
        set.push_active(Workspace::new("two".into(), PaneId(2), 1));
        set.get_mut(0)
            .unwrap()
            .split_focused(600, 300, PaneId(3))
            .unwrap();
        let drag = PaneDragState::new(&set, 7, PaneId(3), false).unwrap();
        assert!(drag.accepts(&PaneDrag { pane: 3 }));
        assert!(!drag.accepts(&PaneDrag { pane: 1 }));
        assert!(drag.valid(&set, 7, false, &none));
        assert!(!drag.valid(&set, 7, true, &none));
        assert!(!drag.valid(&set, 8, false, &none));
        // The dragged pane's process exited but its deferred close has not run:
        // the pane is still in the model, yet it must not be moved.
        let exited = std::collections::HashMap::from([(PaneId(3), 0)]);
        assert!(!drag.valid(&set, 7, false, &exited));
        // Another pane exiting does not invalidate this gesture.
        let other = std::collections::HashMap::from([(PaneId(1), 0)]);
        assert!(drag.valid(&set, 7, false, &other));
        assert!(PaneDragState::new(&set, 7, PaneId(99), false).is_none());
        assert!(!pane_drag_allowed(false, false, false, false));
        assert!(!pane_drag_allowed(true, true, false, false));
        assert!(!pane_drag_allowed(true, false, true, false));
        assert!(!pane_drag_allowed(true, false, false, true));
        assert!(pane_drag_allowed(true, false, false, false));
        let source = set.workspaces()[0].reference;
        let target = set.workspaces()[1].reference;
        set.move_pane_between(source, target, PaneId(3), Orientation::Vertical)
            .unwrap();
        assert!(!drag.valid(&set, 7, false, &none));

        let mut set = WorkspaceSet::new(Workspace::new("one".into(), PaneId(1), 0));
        set.push_active(Workspace::new("two".into(), PaneId(2), 1));
        set.get_mut(0)
            .unwrap()
            .split_focused(600, 300, PaneId(3))
            .unwrap();
        let drag = PaneDragState::new(&set, 7, PaneId(3), false).unwrap();
        set.get_mut(0).unwrap().close(PaneId(3)).unwrap();
        assert!(!drag.valid(&set, 7, false, &none));
        let drag = PaneDragState::new(&set, 8, PaneId(1), false).unwrap();
        set.remove(0).unwrap();
        assert!(!drag.valid(&set, 8, false, &none));
    }

    #[test]
    fn workspace_drag_and_deferred_rename_reject_changed_order_membership_and_identity() {
        use super::*;
        let mut set = WorkspaceSet::new(Workspace::new("same".into(), PaneId(1), 0));
        set.push_active(Workspace::new("same".into(), PaneId(2), 0));
        let drag = WorkspaceDrag::new(&set, 7, 0, false).unwrap();
        assert!(drag.accepts(&drag));
        let mut foreign = drag.clone();
        foreign.token = "another window".into();
        assert!(!drag.accepts(&foreign));
        assert!(drag.valid(&set, 7, false));
        assert!(!drag.valid(&set, 7, true));
        assert!(!drag.valid(&set, 8, false));
        assert!(workspace_target_is_current(&set, 0, 1, 7, 7));
        assert!(!workspace_target_is_current(&set, 0, 1, 7, 8));
        set.reorder(0, 2).unwrap();
        assert!(!drag.valid(&set, 7, false));
        assert!(!workspace_target_is_current(&set, 0, 1, 7, 7));
        let drag = WorkspaceDrag::new(&set, 8, 0, false).unwrap();
        set.push_active(Workspace::new("same".into(), PaneId(3), 0));
        assert!(!drag.valid(&set, 9, false));
        assert!(!workspace_target_is_current(&set, 0, 2, 8, 9));
        set.remove(0).unwrap();
        assert!(!workspace_target_is_current(&set, 0, 2, 9, 10));
        let restored = WorkspaceSet::new(Workspace::new("same".into(), PaneId(2), 0));
        assert!(!workspace_target_is_current(&restored, 0, 2, 9, 10));
    }

    /// Showing a workspace rebuilds its dividers. Each divider must already
    /// stand at its stored ratio when the rebuild returns, before any frame is
    /// drawn; otherwise it shows its default position (the start child's
    /// natural size) until the periodic ratio sync runs and the layout visibly
    /// jumps on every switch.
    #[test]
    #[ignore = "requires an isolated graphical session"]
    fn switching_to_a_split_workspace_places_dividers_before_the_first_frame() {
        use super::*;

        fn pump() {
            let deadline = std::time::Instant::now() + Duration::from_millis(500);
            while std::time::Instant::now() < deadline {
                while glib::MainContext::default().pending() {
                    glib::MainContext::default().iteration(false);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        fn descendants(widget: &gtk::Widget) -> Vec<gtk::Widget> {
            let mut widgets = vec![widget.clone()];
            let mut child = widget.first_child();
            while let Some(node) = child {
                widgets.extend(descendants(&node));
                child = node.next_sibling();
            }
            widgets
        }
        fn paneds(window: &gtk::Window) -> Vec<gtk::Paned> {
            descendants(window.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Paned>().ok())
                .collect()
        }
        fn activate(window: &gtk::Window, action: Action, settle: bool) {
            window
                .activate_action(&format!("win.{}", shortcuts::action_name(action)), None)
                .unwrap();
            if settle {
                pump();
            }
        }
        let config = std::env::var_os("XDG_CONFIG_HOME").unwrap();
        crate::test_isolation::assert_below_check_root(std::path::Path::new(&config));
        let app = adw::Application::builder()
            .application_id("com.github.among-terminal.divider-switch-test")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gio::Cancellable>).unwrap();
        let ctx = build_with_writer(&app, None, crate::session::Writer::new).unwrap();
        pump();
        let window = app.active_window().unwrap();
        window.set_default_size(1400, 1000);
        pump();

        activate(&window, Action::SplitPane, true);
        for _ in 0..4 {
            activate(
                &window,
                Action::ResizeDivider(crate::shortcuts::Direction::Left),
                true,
            );
        }
        let ratio = ctx.state.borrow().workspaces.active().nodes.ratio_at(&[]);
        let ratio = ratio.expect("the workspace has a split");
        assert!(
            ratio < 0.45,
            "the divider was not moved off-centre: {ratio}"
        );
        activate(&window, Action::NewWorkspace, true);
        assert!(paneds(&window).is_empty());

        // No pump after the switch: the check is made the moment the rebuild
        // returns, which is what the first frame will be drawn from.
        activate(&window, Action::ActivateWorkspace(0), false);
        let split = paneds(&window);
        assert_eq!(split.len(), 1);
        let ratio = ctx.state.borrow().workspaces.active().nodes.ratio_at(&[]);
        let area_width = ctx.pane_area.width();
        assert!(area_width > 0);
        let expected = crate::size::split_sizes(area_width, ratio.unwrap()).0;
        assert_eq!(
            split[0].position(),
            expected,
            "the divider was not at its stored ratio when the workspace was shown"
        );
        println!("PASS a shown workspace has its divider at {expected} of {area_width} px before any frame");
    }

    /// A pointer drag must land on a whole terminal cell, show the hint while
    /// it moves, and hide it afterwards. GTK's own divider drag cannot be
    /// snapped, so this exercises the application's drag on an owned display.
    #[test]
    #[ignore = "requires an isolated graphical session"]
    fn pointer_divider_drag_snaps_to_cells_and_shows_the_hint() {
        use super::bell_tests::{pump_for, wait, xdo};
        use super::*;

        fn descendants(widget: &gtk::Widget) -> Vec<gtk::Widget> {
            let mut widgets = vec![widget.clone()];
            let mut child = widget.first_child();
            while let Some(node) = child {
                widgets.extend(descendants(&node));
                child = node.next_sibling();
            }
            widgets
        }
        fn paned(window: &gtk::Window) -> gtk::Paned {
            descendants(window.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Paned>().ok())
                .next()
                .expect("the split has a paned")
        }
        fn native_id(window: &gtk::Window) -> String {
            let ids = xdo(&[
                "search",
                "--onlyvisible",
                "--pid",
                &std::process::id().to_string(),
                "--name",
                &window.title().unwrap(),
            ]);
            ids.lines().last().expect("the window has an X11 id").into()
        }
        fn divider_point(window: &gtk::Window, paned: &gtk::Paned) -> (i32, i32) {
            let origin = paned.compute_bounds(window).unwrap();
            let (sx, sy) = window.surface_transform();
            let divider = divider_extent(paned) as f32;
            let x = origin.x() + paned.position() as f32 + divider / 2.0 + sx as f32;
            let y = origin.y() + origin.height() / 2.0 + sy as f32;
            (x.round() as i32, y.round() as i32)
        }

        let config = std::env::var_os("XDG_CONFIG_HOME").unwrap();
        crate::test_isolation::assert_below_check_root(std::path::Path::new(&config));
        let app = adw::Application::builder()
            .application_id("com.github.among-terminal.divider-drag-test")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gio::Cancellable>).unwrap();
        let ctx = build_with_writer(&app, None, crate::session::Writer::new).unwrap();
        pump_for(Duration::from_millis(500));
        let window = app.active_window().unwrap();
        window.set_default_size(1400, 1000);
        pump_for(Duration::from_millis(300));
        assert!(!ctx.resize_hint.is_visible(), "the hint starts hidden");
        assert!(!ctx.resize_hint.can_target(), "the hint never takes input");
        let id = native_id(&window);
        xdo(&["windowactivate", "--sync", &id]);
        wait(|| window.is_active(), "window activation");
        window
            .activate_action(
                &format!("win.{}", shortcuts::action_name(Action::SplitPane)),
                None,
            )
            .unwrap();
        wait(
            || ctx.state.borrow().workspaces.active().panes().len() == 2,
            "the split exists",
        );
        pump_for(Duration::from_millis(400));
        wait(
            || {
                ctx.state
                    .borrow()
                    .pane(PaneId(1))
                    .and_then(|pane| pane.cell_size())
                    .is_some()
            },
            "VTE reports the cell size",
        );
        let cell = ctx
            .state
            .borrow()
            .pane(PaneId(1))
            .and_then(|pane| pane.cell_size())
            .unwrap();
        let split = paned(&window);
        let before = split.position();
        // The divider sizes the pane frame; the terminal starts after its
        // border, so the cell grid is counted from there.
        let leading_chrome = ctx
            .state
            .borrow()
            .pane(PaneId(1))
            .map(|pane| pane.chrome().0)
            .unwrap_or(0);
        let (x, y) = divider_point(&window, &split);
        xdo(&["mousemove", "--window", &id, &x.to_string(), &y.to_string()]);
        xdo(&["mousedown", "1"]);
        for step in 1..=8 {
            xdo(&[
                "mousemove",
                "--window",
                &id,
                &(x + 37 * step / 8).to_string(),
                &y.to_string(),
            ]);
            pump_for(Duration::from_millis(30));
        }
        assert!(
            ctx.resize_hint.is_visible(),
            "the hint is visible while the divider is dragged"
        );
        // The frame allocation is queued after `set_position`; the hint is
        // refreshed once it settles, so it reports the leading terminal's size.
        let leading = ctx
            .state
            .borrow()
            .pane(PaneId(1))
            .map(|pane| pane.terminal().clone())
            .expect("the leading pane exists");
        let expected = format!(
            "{}×{}",
            leading.width() / cell.width,
            leading.height() / cell.height
        );
        wait(
            || ctx.resize_hint.is_visible() && ctx.resize_hint.text().contains(&expected),
            "the hint matches the settled terminal size",
        );
        let hint = ctx.resize_hint.text().to_string();
        assert!(hint.contains('%'), "the hint shows a share: {hint}");
        xdo(&["mouseup", "1"]);
        pump_for(Duration::from_millis(400));
        assert!(
            !ctx.resize_hint.is_visible(),
            "the hint is hidden after release"
        );
        let after = split.position();
        assert_ne!(after, before, "the drag moved the divider");
        assert_eq!(
            (after - leading_chrome).rem_euclid(cell.width),
            0,
            "the terminal content landed on a cell boundary: ({after} - {leading_chrome}) % {}",
            cell.width
        );
        // Independent of the chrome measurement, the allocated terminal content
        // must be a whole number of cells once the frame has settled.
        let settled = ctx
            .state
            .borrow()
            .pane(PaneId(1))
            .map(|pane| pane.terminal().clone())
            .expect("the leading pane exists");
        assert_eq!(
            settled.width() % cell.width,
            0,
            "the settled terminal content is a whole number of cells: {} % {}",
            settled.width(),
            cell.width
        );
        // The hint reports the leading terminal's own size, not the frame's.
        // It is read while the last motion may still be settling, so the exact
        // column count is checked by the `hint_terminal_size` unit test rather
        // than by racing the live allocation here.
        assert!(
            hint.contains('×'),
            "the hint should include the terminal size: {hint}"
        );
        // A drag that starts in the terminal is the terminal's, not the
        // divider's: no hint appears and the divider stays where it was.
        let terminal = ctx
            .state
            .borrow()
            .pane(PaneId(2))
            .unwrap()
            .terminal_rect(window.upcast_ref())
            .expect("the terminal has an allocation");
        let (sx, sy) = window.surface_transform();
        let tx = (terminal.x() + terminal.width() / 2.0 + sx as f32).round() as i32;
        let ty = (terminal.y() + terminal.height() / 2.0 + sy as f32).round() as i32;
        xdo(&[
            "mousemove",
            "--window",
            &id,
            &tx.to_string(),
            &ty.to_string(),
        ]);
        xdo(&["mousedown", "1"]);
        for step in 1..=6 {
            xdo(&[
                "mousemove",
                "--window",
                &id,
                &(tx - 20 * step).to_string(),
                &ty.to_string(),
            ]);
            pump_for(Duration::from_millis(30));
        }
        xdo(&["mouseup", "1"]);
        pump_for(Duration::from_millis(200));
        assert!(
            !ctx.resize_hint.is_visible(),
            "a terminal drag shows no hint"
        );
        assert_eq!(
            split.position(),
            after,
            "a terminal drag does not move the divider"
        );
        // Locate the handle from its children, independently of the mirrored
        // position calculation used by the drag controller.
        for direction in [gtk::TextDirection::Rtl, gtk::TextDirection::Ltr] {
            split.set_direction(direction);
            let rtl = direction == gtk::TextDirection::Rtl;
            let right = if rtl {
                split.start_child()
            } else {
                split.end_child()
            }
            .unwrap();
            split.set_position(if rtl {
                split.width() / 3
            } else {
                split.width() * 2 / 3
            });
            pump_for(Duration::from_millis(400));
            let edge = right.compute_bounds(&window).unwrap();
            let x = (edge.x() - divider_extent(&split) as f32 / 2.0 + sx as f32).round() as i32;
            let y = (edge.y() + edge.height() / 2.0 + sy as f32).round() as i32;
            let move_to = |x: i32| {
                xdo(&["mousemove", "--window", &id, &x.to_string(), &y.to_string()]);
            };
            move_to(x);
            xdo(&["mousedown", "1"]);
            let overlay = &ctx.pane_overlay;
            let end = overlay.compute_bounds(&window).unwrap();
            let limit = (end.x() + end.width() + sx as f32) as i32 - 5;
            for target in [x + 37, limit, x - 100] {
                let before = right.compute_bounds(overlay).unwrap().x();
                move_to(target);
                pump_for(Duration::from_millis(300));
                assert!(ctx.resize_hint.is_visible());
                let hint = ctx.resize_hint.compute_bounds(overlay).unwrap();
                let divider = right.compute_bounds(overlay).unwrap().x();
                if target < x {
                    assert!(divider < before, "the handle moved back from the edge");
                } else {
                    assert!(divider > before, "the handle followed the pointer right");
                }
                let expected = if target == limit {
                    overlay.width() as f32 - hint.width()
                } else {
                    divider + 8.0
                };
                assert!(
                    (hint.x() - expected).abs() <= 1.0,
                    "{direction:?}: target {target}, divider {divider}, expected {expected}, hint {hint:?}, paned {:?}, position {}, overlay {}",
                    split.compute_bounds(overlay), split.position(), overlay.width()
                );
                assert!(
                    (hint.y() + hint.height() / 2.0 - overlay.height() as f32 / 2.0).abs() <= 1.0
                );
            }
            xdo(&["mouseup", "1"]);
            pump_for(Duration::from_millis(200));
            assert!(!ctx.resize_hint.is_visible());
        }
        // A rebuild while the press is still down must drop the hint and the
        // drag session instead of leaving them referring to a destroyed paned.
        let (dx, dy) = divider_point(&window, &split);
        xdo(&[
            "mousemove",
            "--window",
            &id,
            &dx.to_string(),
            &dy.to_string(),
        ]);
        xdo(&["mousedown", "1"]);
        xdo(&[
            "mousemove",
            "--window",
            &id,
            &(dx + 20).to_string(),
            &dy.to_string(),
        ]);
        pump_for(Duration::from_millis(150));
        window
            .activate_action(
                &format!("win.{}", shortcuts::action_name(Action::NewWorkspace)),
                None,
            )
            .unwrap();
        pump_for(Duration::from_millis(300));
        assert!(
            !ctx.resize_hint.is_visible(),
            "a rebuild during a drag hides the hint"
        );
        xdo(&["mouseup", "1"]);
        pump_for(Duration::from_millis(200));
        println!(
            "PASS pointer drag landed on {after}px, {leading_chrome}px of chrome plus a multiple of {}px; hint was {hint}",
            cell.width
        );
    }

    /// A double click on a divider returns that split to an even division; a
    /// double click in the terminal does not move it.
    #[test]
    #[ignore = "requires an isolated graphical session"]
    fn double_click_on_a_divider_centres_the_split() {
        use super::bell_tests::{pump_for, wait, xdo};
        use super::*;

        fn descendants(widget: &gtk::Widget) -> Vec<gtk::Widget> {
            let mut widgets = vec![widget.clone()];
            let mut child = widget.first_child();
            while let Some(node) = child {
                widgets.extend(descendants(&node));
                child = node.next_sibling();
            }
            widgets
        }
        fn paned(window: &gtk::Window) -> gtk::Paned {
            descendants(window.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Paned>().ok())
                .next()
                .expect("the split has a paned")
        }
        fn native_id(window: &gtk::Window) -> String {
            let ids = xdo(&[
                "search",
                "--onlyvisible",
                "--pid",
                &std::process::id().to_string(),
                "--name",
                &window.title().unwrap(),
            ]);
            ids.lines().last().expect("the window has an X11 id").into()
        }
        fn divider_point(window: &gtk::Window, paned: &gtk::Paned) -> (i32, i32) {
            let origin = paned.compute_bounds(window).unwrap();
            let (sx, sy) = window.surface_transform();
            let divider = divider_extent(paned) as f32;
            (
                (origin.x() + paned.position() as f32 + divider / 2.0 + sx as f32).round() as i32,
                (origin.y() + origin.height() / 2.0 + sy as f32).round() as i32,
            )
        }

        let config = std::env::var_os("XDG_CONFIG_HOME").unwrap();
        crate::test_isolation::assert_below_check_root(std::path::Path::new(&config));
        let app = adw::Application::builder()
            .application_id("com.github.among-terminal.divider-double-click-test")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gio::Cancellable>).unwrap();
        let ctx = build_with_writer(&app, None, crate::session::Writer::new).unwrap();
        pump_for(Duration::from_millis(500));
        let window = app.active_window().unwrap();
        window.set_default_size(1400, 1000);
        pump_for(Duration::from_millis(300));
        assert!(!ctx.resize_hint.is_visible(), "the hint starts hidden");
        assert!(!ctx.resize_hint.can_target(), "the hint never takes input");
        let id = native_id(&window);
        xdo(&["windowactivate", "--sync", &id]);
        wait(|| window.is_active(), "window activation");
        window
            .activate_action(
                &format!("win.{}", shortcuts::action_name(Action::SplitPane)),
                None,
            )
            .unwrap();
        wait(
            || ctx.state.borrow().workspaces.active().panes().len() == 2,
            "the split exists",
        );
        pump_for(Duration::from_millis(400));
        let split = paned(&window);
        // Move the divider away from the centre with the keyboard, then reset
        // it with a real double click on the handle.
        for _ in 0..3 {
            window
                .activate_action(
                    &format!(
                        "win.{}",
                        shortcuts::action_name(Action::ResizeDivider(
                            crate::shortcuts::Direction::Left
                        ))
                    ),
                    None,
                )
                .unwrap();
            pump_for(Duration::from_millis(120));
        }
        let off_centre = split.position();
        let children = children_extent(&split);
        assert!(
            (off_centre - children / 2).abs() > 8,
            "the divider was moved off centre"
        );
        let (x, y) = divider_point(&window, &split);
        xdo(&["mousemove", "--window", &id, &x.to_string(), &y.to_string()]);
        xdo(&["click", "--repeat", "2", "--delay", "80", "1"]);
        pump_for(Duration::from_millis(500));
        let centre = split.position();
        assert!(
            (centre - children / 2).abs() <= 1,
            "double click centred the split: {centre} vs {}",
            children / 2
        );
        // A completed drag must not seed a double click. Drag away and back to
        // the same point, release, then click there: keeping the drag's press
        // would make that click reset the split to centre.
        for _ in 0..4 {
            window
                .activate_action(
                    &format!(
                        "win.{}",
                        shortcuts::action_name(Action::ResizeDivider(
                            crate::shortcuts::Direction::Left
                        ))
                    ),
                    None,
                )
                .unwrap();
            pump_for(Duration::from_millis(120));
        }
        let off = split.position();
        assert!(
            (off - children / 2).abs() > 8,
            "the divider was moved off centre again"
        );
        let (dx, dy) = divider_point(&window, &split);
        xdo(&[
            "mousemove",
            "--window",
            &id,
            &dx.to_string(),
            &dy.to_string(),
        ]);
        xdo(&["mousedown", "1"]);
        xdo(&[
            "mousemove",
            "--window",
            &id,
            &(dx + 40).to_string(),
            &dy.to_string(),
        ]);
        pump_for(Duration::from_millis(80));
        xdo(&[
            "mousemove",
            "--window",
            &id,
            &dx.to_string(),
            &dy.to_string(),
        ]);
        pump_for(Duration::from_millis(80));
        xdo(&["mouseup", "1"]);
        pump_for(Duration::from_millis(150));
        let after_drag = split.position();
        assert!(
            (after_drag - children / 2).abs() > 8,
            "the drag left the divider off centre: {after_drag}"
        );
        xdo(&[
            "mousemove",
            "--window",
            &id,
            &dx.to_string(),
            &dy.to_string(),
        ]);
        xdo(&["click", "1"]);
        pump_for(Duration::from_millis(400));
        assert!(
            (split.position() - after_drag).abs() <= 1,
            "a completed drag was treated as the first click of a double click: {} vs {after_drag}",
            split.position()
        );
        // A double click inside the terminal must leave the divider alone.
        let terminal = ctx
            .state
            .borrow()
            .pane(PaneId(2))
            .unwrap()
            .terminal_rect(window.upcast_ref());
        let terminal = terminal.expect("the terminal has an allocation");
        let (sx, sy) = window.surface_transform();
        let tx = (terminal.x() + terminal.width() / 2.0 + sx as f32).round() as i32;
        let ty = (terminal.y() + terminal.height() / 2.0 + sy as f32).round() as i32;
        let before_terminal = split.position();
        xdo(&[
            "mousemove",
            "--window",
            &id,
            &tx.to_string(),
            &ty.to_string(),
        ]);
        xdo(&["click", "--repeat", "2", "--delay", "80", "1"]);
        pump_for(Duration::from_millis(300));
        assert_eq!(
            split.position(),
            before_terminal,
            "a double click in the terminal left the divider alone"
        );
        println!(
            "PASS double click moved {off_centre}px to {centre}px, and the terminal click left it"
        );
    }

    /// The workspace the model calls active and the one the sidebar marks must
    /// never disagree, however fast the digits are pressed.
    #[test]
    #[ignore = "requires an isolated graphical session"]
    fn the_sidebar_marks_the_workspace_the_digit_shortcuts_activated() {
        use super::*;

        fn pump_for(milliseconds: u64) {
            let deadline = std::time::Instant::now() + Duration::from_millis(milliseconds);
            loop {
                while glib::MainContext::default().pending() {
                    glib::MainContext::default().iteration(false);
                }
                if std::time::Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        fn activate(window: &gtk::Window, action: Action) {
            window
                .activate_action(&format!("win.{}", shortcuts::action_name(action)), None)
                .unwrap();
        }
        /// Model index, indices carrying the marker, selected row index.
        fn observe(ctx: &Window) -> (usize, Vec<usize>, i32) {
            let mut marked = Vec::new();
            let mut row = ctx.workspace_list.first_child();
            let mut index = 0usize;
            while let Some(node) = row {
                if node.has_css_class("active-workspace") {
                    marked.push(index);
                }
                index += 1;
                row = node.next_sibling();
            }
            let selected = ctx
                .workspace_list
                .selected_row()
                .map_or(-1, |row| row.index());
            (
                ctx.state.borrow().workspaces.active_index(),
                marked,
                selected,
            )
        }
        let config = std::env::var_os("XDG_CONFIG_HOME").unwrap();
        crate::test_isolation::assert_below_check_root(std::path::Path::new(&config));
        let app = adw::Application::builder()
            .application_id("com.github.among-terminal.digit-switch-test")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gio::Cancellable>).unwrap();
        let ctx = build_with_writer(&app, None, crate::session::Writer::new).unwrap();
        pump_for(500);
        let window = app.active_window().unwrap();
        activate(&window, Action::SplitPane);
        pump_for(200);
        activate(&window, Action::NewWorkspace);
        pump_for(200);
        activate(&window, Action::NewWorkspace);
        pump_for(200);
        for step in 0..400usize {
            let target = (step * 7 + step / 3) % 3;
            activate(&window, Action::ActivateWorkspace(target));
            for (when, wait) in [
                ("at once", 0u64),
                ("after settling", (step % 5) as u64 * 20),
            ] {
                pump_for(wait);
                let (active, marked, selected) = observe(&ctx);
                assert_eq!(active, target, "step {step} {when}: model");
                assert_eq!(marked, vec![target], "step {step} {when}: marker");
                assert_eq!(selected, target as i32, "step {step} {when}: selection");
            }
        }
        println!("PASS 400 digit switches kept model, marker and selection together");

        // The same through real key events, which reach the shortcut
        // controller through the focused terminal like a user's keystrokes.
        let xdo = |args: &[&str]| {
            let output = std::process::Command::new("xdotool")
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{args:?}: {output:?}");
            String::from_utf8(output.stdout).unwrap()
        };
        let ids = xdo(&[
            "search",
            "--onlyvisible",
            "--pid",
            &std::process::id().to_string(),
            "--name",
            &window.title().unwrap(),
        ]);
        let id = ids.lines().last().unwrap().to_string();
        xdo(&["windowactivate", "--sync", &id]);
        pump_for(300);
        for step in 0..200usize {
            let target = (step * 5 + step / 2) % 3;
            xdo(&["key", "--clearmodifiers", &format!("alt+{}", target + 1)]);
            let wait = [0u64, 10, 40, 120, 250][step % 5];
            pump_for(wait);
            let (active, marked, selected) = observe(&ctx);
            assert_eq!(active, target, "key step {step} after {wait} ms: model");
            assert_eq!(
                marked,
                vec![target],
                "key step {step} after {wait} ms: marker"
            );
            assert_eq!(selected, target as i32, "key step {step}: selection");
        }
        println!("PASS 200 Alt+digit key presses kept model, marker and selection together");

        // While a rename owns the rows the sidebar is not rebuilt, so a switch
        // made then must still move the marker, and a repeated press on the
        // already-active workspace must correct a marker that lagged.
        ctx.state.borrow_mut().renaming = Some(0);
        for target in [2usize, 1, 2] {
            activate(&window, Action::ActivateWorkspace(target));
            pump_for(60);
            let (active, marked, selected) = observe(&ctx);
            assert_eq!(active, target, "during a rename: model");
            assert_eq!(marked, vec![target], "during a rename: marker");
            assert_eq!(selected, target as i32, "during a rename: selection");
        }
        ctx.state.borrow_mut().renaming = None;
        println!("PASS the marker follows the active workspace while a rename owns the rows");
    }

    #[test]
    #[ignore = "requires an isolated graphical session and real pointer/keyboard input"]
    fn expanded_pane_restore_control_is_target_safe_and_keyboard_operable() {
        use super::*;
        use std::os::fd::AsRawFd;

        fn pump() {
            let deadline = std::time::Instant::now() + Duration::from_millis(500);
            while std::time::Instant::now() < deadline {
                while glib::MainContext::default().pending() {
                    glib::MainContext::default().iteration(false);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        fn descendants(widget: &gtk::Widget) -> Vec<gtk::Widget> {
            let mut widgets = vec![widget.clone()];
            let mut child = widget.first_child();
            while let Some(node) = child {
                widgets.extend(descendants(&node));
                child = node.next_sibling();
            }
            widgets
        }
        fn terminals(window: &gtk::Window) -> Vec<vte::Terminal> {
            descendants(window.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<vte::Terminal>().ok())
                .collect()
        }
        fn controls(window: &gtk::Window) -> Vec<gtk::Button> {
            descendants(window.upcast_ref())
                .into_iter()
                .filter(|widget| widget.has_css_class("pane-restore"))
                .map(|widget| widget.downcast::<gtk::Button>().unwrap())
                .collect()
        }
        fn layout(window: &gtk::Window) -> Vec<(gtk::Orientation, i32)> {
            descendants(window.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Paned>().ok())
                .map(|paned| (paned.orientation(), paned.position()))
                .collect()
        }
        /// Compare divider positions with the one-pixel tolerance the theme's
        /// divider extent can introduce; a pixel does not change terminal cells.
        fn assert_layout_close(
            actual: Vec<(gtk::Orientation, i32)>,
            expected: &[(gtk::Orientation, i32)],
        ) {
            assert_eq!(actual.len(), expected.len(), "divider count changed");
            for (index, ((a_orientation, a_position), (e_orientation, e_position))) in
                actual.iter().zip(expected).enumerate()
            {
                assert_eq!(
                    a_orientation, e_orientation,
                    "divider {index} changed orientation"
                );
                assert!(
                    (a_position - e_position).abs() <= 1,
                    "divider {index} moved from {e_position} to {a_position}"
                );
            }
        }
        /// The one visible pane header and the terminal under it. Both fill the
        /// pane's content width, so their widths must agree.
        fn header_and_terminal(window: &gtk::Window) -> (gtk::Widget, gtk::Widget) {
            let headers = descendants(window.upcast_ref())
                .into_iter()
                .filter(|widget| widget.has_css_class("pane-header") && widget.is_mapped())
                .collect::<Vec<_>>();
            assert_eq!(headers.len(), 1, "exactly one pane is shown");
            let terminal = descendants(&headers[0].parent().unwrap())
                .into_iter()
                .find(|widget| widget.is::<vte::Terminal>())
                .unwrap();
            (headers[0].clone(), terminal)
        }
        /// Left edge and width in window coordinates, padding and border
        /// included: the allocation the user sees, not the content size.
        fn extent(window: &gtk::Window, widget: &gtk::Widget) -> (f32, f32) {
            let bounds = widget.compute_bounds(window).unwrap();
            (bounds.x(), bounds.width())
        }
        fn xdo(args: &[&str]) -> String {
            let output = std::process::Command::new("xdotool")
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{args:?}: {output:?}");
            String::from_utf8(output.stdout).unwrap()
        }
        fn key(key: &str) {
            xdo(&["key", "--clearmodifiers", key]);
            pump();
        }
        fn action(window: &gtk::Window, action: Action) {
            window
                .activate_action(&format!("win.{}", shortcuts::action_name(action)), None)
                .unwrap();
            pump();
        }
        fn control(window: &gtk::Window) -> gtk::Button {
            let controls = controls(window);
            assert_eq!(controls.len(), 1);
            let button = controls[0].clone();
            assert!(button.is_mapped() && button.is_focusable());
            assert_eq!(button.tooltip_text().as_deref(), Some("Restore pane"));
            assert!(gtk::test_accessible_has_role(
                &button,
                gtk::AccessibleRole::Button
            ));
            let accessible = button.clone().upcast::<gtk::Accessible>();
            // this checks the built accessible value, not just the setter call.
            unsafe {
                let error = gtk::ffi::gtk_test_accessible_check_property(
                    accessible.as_ptr(),
                    gtk::ffi::GTK_ACCESSIBLE_PROPERTY_LABEL,
                    c"Restore pane".as_ptr(),
                );
                if !error.is_null() {
                    let message = std::ffi::CStr::from_ptr(error)
                        .to_string_lossy()
                        .into_owned();
                    glib::ffi::g_free(error.cast());
                    panic!("wrong accessible label: {message}");
                }
            }
            assert!(button.width() >= 24 && button.height() >= 24);
            button
        }
        std::env::set_var("GTK_A11Y", "test");
        let config = std::env::var_os("XDG_CONFIG_HOME").unwrap();
        crate::test_isolation::assert_below_check_root(std::path::Path::new(&config));
        let project = std::path::Path::new(&config)
            .parent()
            .unwrap()
            .join("demo-project");
        std::fs::create_dir(&project).unwrap();
        std::env::set_current_dir(&project).unwrap();
        let app = adw::Application::builder()
            .application_id("com.github.among-terminal.restore-test")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gio::Cancellable>).unwrap();
        let ctx = build_with_writer(&app, None, crate::session::Writer::new).unwrap();
        pump();
        let window = app.active_window().unwrap();
        let ids = xdo(&[
            "search",
            "--onlyvisible",
            "--pid",
            &std::process::id().to_string(),
            "--name",
            &window.title().unwrap(),
        ]);
        let id = ids.lines().last().unwrap();
        xdo(&["windowactivate", "--sync", id]);
        pump();
        assert!(controls(&window).is_empty());
        let (normal_header, normal_terminal) = header_and_terminal(&window);
        let normal_height = normal_header.height();
        let normal_terminal_height = normal_terminal.height();
        assert_eq!(
            extent(&window, &normal_header),
            extent(&window, &normal_terminal)
        );
        action(&window, Action::ToggleZoom);
        {
            // The Restore control is part of the header, not an addition to
            // it: expanding must leave the header exactly as tall as before,
            // exactly as wide as the terminal under it, and the terminal
            // exactly as tall as before.
            let (header, terminal) = header_and_terminal(&window);
            assert_eq!(
                header.height(),
                normal_height,
                "the expanded header grew taller than a normal header"
            );
            assert_eq!(extent(&window, &header), extent(&window, &terminal));
            assert_eq!(terminal.height(), normal_terminal_height);
            let button = control(&window);
            let bounds = button.compute_bounds(&header).unwrap();
            assert!(bounds.y() >= 0.0 && bounds.y() + bounds.height() <= header.height() as f32);
            println!("PASS expanded header keeps the normal height {normal_height} and the terminal's width, and the terminal keeps its height");
        }
        control(&window).emit_clicked();
        pump();
        assert!(controls(&window).is_empty());
        action(&window, Action::SplitPane);
        action(&window, Action::SplitPane);
        let original = terminals(&window);
        assert_eq!(original.len(), 3);
        let positions = layout(&window);
        let process_groups = original
            .iter()
            .map(|terminal| unsafe { libc::tcgetpgrp(terminal.pty().unwrap().fd().as_raw_fd()) })
            .collect::<Vec<_>>();
        assert!(process_groups.iter().all(|pid| *pid > 0));
        let source = original
            .iter()
            .find(|terminal| terminal.has_focus())
            .unwrap();

        action(&window, Action::ToggleZoom);
        let pointer = control(&window);
        let rect = pointer.compute_bounds(&window).unwrap();
        let (surface_x, surface_y) = window.surface_transform();
        xdo(&[
            "mousemove",
            "--window",
            id,
            &format!(
                "{:.0}",
                f64::from(rect.x() + rect.width() / 2.0) + surface_x
            ),
            &format!(
                "{:.0}",
                f64::from(rect.y() + rect.height() / 2.0) + surface_y
            ),
        ]);
        xdo(&["click", "1"]);
        pump();
        assert!(controls(&window).is_empty());
        assert!(source.has_focus());
        assert_eq!(terminals(&window), original);
        assert_layout_close(layout(&window), &positions);
        pointer.emit_clicked();
        pump();
        assert!(
            controls(&window).is_empty(),
            "late click re-expanded the pane"
        );
        println!("PASS real pointer Restore preserves nested layout, terminals and source focus; repeated activation is inert");

        for key_name in ["Return", "space"] {
            key("ctrl+shift+x");
            let button = control(&window);
            assert!(button.grab_focus());
            key(key_name);
            assert!(controls(&window).is_empty());
            assert!(source.has_focus());
        }
        assert_layout_close(layout(&window), &positions);
        assert_eq!(
            original
                .iter()
                .map(|terminal| unsafe {
                    libc::tcgetpgrp(terminal.pty().unwrap().fd().as_raw_fd())
                })
                .collect::<Vec<_>>(),
            process_groups
        );
        println!("PASS Enter and Space restore to the same running shell; built accessible role/name and hit area are valid");

        action(&window, Action::ToggleZoom);
        let stale = control(&window);
        action(&window, Action::NewWorkspace);
        let other = terminals(&window);
        stale.emit_clicked();
        pump();
        assert!(controls(&window).is_empty());
        assert_eq!(terminals(&window), other);
        assert!(other[0].has_focus());
        action(
            &window,
            Action::CycleWorkspace(crate::shortcuts::Cycle::Previous),
        );
        let current = control(&window);
        stale.emit_clicked();
        pump();
        assert_eq!(control(&window), current, "old header survived a rebuild");
        assert!(current.grab_focus());
        key("Return");
        assert_layout_close(layout(&window), &positions);
        println!("PASS stale actions cannot restore another workspace or a newly rebuilt header");

        action(&window, Action::ToggleZoom);
        let button = control(&window);
        let header = button.parent().unwrap();
        let slot = descendants(&header)
            .into_iter()
            .find(|widget| widget.has_css_class("pane-slot"))
            .unwrap()
            .downcast::<gtk::Box>()
            .unwrap();
        let source_id = ctx.state.borrow().workspaces.active().focused;
        ctx.state.borrow_mut().store.set(
            Scope::PaneHeader(source_id),
            "restore-layout-fixture",
            crate::slots::Contribution {
                source: "restore-layout-fixture".into(),
                fragments: vec![crate::slots::Fragment::text(
                    "restore-layout-fixture",
                    "provider status",
                )],
                refresh: crate::slots::Refresh::OnEvent,
                last_asked_ms: None,
            },
        );
        refresh_slots(&ctx);
        let output = std::path::PathBuf::from(config)
            .parent()
            .unwrap()
            .join("restore-screenshots");
        std::fs::create_dir(&output).unwrap();
        let style = adw::StyleManager::default();
        let contrast = gio::Settings::new("org.gnome.desktop.a11y.interface");
        for (theme, scheme, high_contrast) in [
            ("light", adw::ColorScheme::ForceLight, false),
            ("dark", adw::ColorScheme::ForceDark, false),
            ("high-contrast", adw::ColorScheme::ForceLight, true),
        ] {
            style.set_color_scheme(scheme);
            contrast
                .set_boolean("high-contrast", high_contrast)
                .unwrap();
            pump();
            assert_eq!(style.is_high_contrast(), high_contrast);
            for width in [1000, 620] {
                window.unmaximize();
                pump();
                xdo(&["windowsize", "--sync", id, &width.to_string(), "650"]);
                pump();
                let button = control(&window);
                let bounds = button.compute_bounds(&window).unwrap();
                let header_bounds = header.compute_bounds(&window).unwrap();
                // The fixture slot is taller than a bare header, so it sets the
                // content height here; the Restore control must add nothing.
                assert_eq!(
                    header.height(),
                    slot.compute_bounds(&window).unwrap().height().round() as i32,
                    "{theme} {width}: the Restore control grew the header"
                );
                assert_eq!(
                    extent(&window, &header),
                    extent(&window, &header_and_terminal(&window).1),
                    "{theme} {width}: the header must not be wider than its pane"
                );
                assert!(bounds.x() >= header_bounds.x());
                assert!(bounds.x() + bounds.width() <= header_bounds.x() + header_bounds.width());
                assert!(descendants(slot.upcast_ref()).into_iter().any(|widget| {
                    widget
                        .downcast::<gtk::Label>()
                        .is_ok_and(|label| label.text() == "provider status" && label.is_mapped())
                }));
                let screenshot = output.join(format!("{theme}-{width}.png"));
                assert!(std::process::Command::new("import")
                    .args(["-window", id])
                    .arg(&screenshot)
                    .status()
                    .unwrap()
                    .success());
                println!("PASS Restore theme={theme} requested_width={width} actual_width={} allocated={bounds:?} accessible=Restore pane; host-rendered slot fixture remains visible; screenshot={}", window.width(), screenshot.display());
            }
        }
        contrast.set_boolean("high-contrast", false).unwrap();
        let (surface_x, surface_y) = window.surface_transform();
        let rect = button.compute_bounds(&window).unwrap();
        let start_x = (f64::from(rect.x() + rect.width() / 2.0) + surface_x).round() as i32;
        let start_y = (f64::from(rect.y() + rect.height() / 2.0) + surface_y).round() as i32;
        xdo(&[
            "mousemove",
            "--window",
            id,
            &start_x.to_string(),
            &start_y.to_string(),
        ]);
        xdo(&["mousedown", "1"]);
        xdo(&[
            "mousemove",
            "--window",
            id,
            &(start_x - 100).to_string(),
            &(start_y + 100).to_string(),
        ]);
        pump();
        xdo(&["mouseup", "1"]);
        pump();
        assert_eq!(
            control(&window),
            button,
            "button gesture started a pane drag"
        );
        assert_eq!(terminals(&window).len(), 1);
        assert!(descendants(window.upcast_ref()).iter().all(|widget| {
            !["drop-left", "drop-right", "drop-top", "drop-bottom"]
                .iter()
                .any(|class| widget.has_css_class(class))
        }));
        button.emit_clicked();
        pump();
        assert_eq!(terminals(&window).len(), 3);
        assert!(descendants(window.upcast_ref()).into_iter().any(|widget| {
            widget
                .downcast::<gtk::Label>()
                .is_ok_and(|label| label.text() == "provider status" && label.is_mapped())
        }));
        println!("PASS a drag gesture on Restore does not become a pane drag");

        let frames = descendants(window.upcast_ref())
            .into_iter()
            .filter(|widget| widget.has_css_class("pane-frame"))
            .collect::<Vec<_>>();
        let drag_header = descendants(&frames[0])
            .into_iter()
            .find(|widget| widget.has_css_class("pane-header"))
            .unwrap();
        let from = drag_header.compute_bounds(&window).unwrap();
        let to = frames[2].compute_bounds(&window).unwrap();
        let (surface_x, surface_y) = window.surface_transform();
        let x = (f64::from(from.x() + from.width() / 2.0) + surface_x).round() as i32;
        let y = (f64::from(from.y() + from.height() / 2.0) + surface_y).round() as i32;
        let end_x = (f64::from(to.x() + to.width() / 2.0) + surface_x).round() as i32;
        let end_y = (f64::from(to.y() + to.height() - 8.0) + surface_y).round() as i32;
        let before_drag = layout(&window);
        xdo(&["mousemove", "--window", id, &x.to_string(), &y.to_string()]);
        xdo(&["mousedown", "1"]);
        for step in 1..=12 {
            xdo(&[
                "mousemove",
                "--window",
                id,
                &(x + (end_x - x) * step / 12).to_string(),
                &(y + (end_y - y) * step / 12).to_string(),
            ]);
            std::thread::sleep(Duration::from_millis(40));
            while glib::MainContext::default().pending() {
                glib::MainContext::default().iteration(false);
            }
        }
        xdo(&["mouseup", "1"]);
        pump();
        assert_ne!(
            layout(&window),
            before_drag,
            "normal header drag stopped working"
        );
        assert_eq!(terminals(&window).len(), 3);
        println!(
            "PASS real pane header drag still rearranges the layout outside the Restore button"
        );

        action(&window, Action::ToggleZoom);
        let closed = control(&window);
        action(&window, Action::ClosePane);
        assert_eq!(terminals(&window).len(), 2);
        closed.emit_clicked();
        pump();
        assert!(controls(&window).is_empty());
        assert_eq!(terminals(&window).len(), 2);
        println!("PASS a closed target's old Restore control cannot change the surviving panes");
        window.destroy();
        pump();
    }

    #[test]
    #[ignore = "requires an isolated graphical session and real keyboard input"]
    fn menu_hints_follow_live_preferences_and_unbound_actions_still_run() {
        use super::*;
        fn pump() {
            let end = std::time::Instant::now() + Duration::from_millis(700);
            while std::time::Instant::now() < end {
                while glib::MainContext::default().pending() {
                    glib::MainContext::default().iteration(false);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        fn descendants(widget: &gtk::Widget) -> Vec<gtk::Widget> {
            let mut result = vec![widget.clone()];
            let mut child = widget.first_child();
            while let Some(node) = child {
                result.extend(descendants(&node));
                child = node.next_sibling();
            }
            result
        }
        fn key(sequence: &str) {
            assert!(std::process::Command::new("xdotool")
                .args(["key", "--clearmodifiers", sequence])
                .status()
                .unwrap()
                .success());
            pump();
        }
        fn focus(window: &impl IsA<gtk::Window>) {
            let output = std::process::Command::new("xdotool")
                .args([
                    "search",
                    "--onlyvisible",
                    "--pid",
                    &std::process::id().to_string(),
                    "--name",
                    &window.as_ref().title().unwrap(),
                ])
                .output()
                .unwrap();
            let ids = String::from_utf8(output.stdout).unwrap();
            let id = ids.lines().last().unwrap();
            assert!(std::process::Command::new("xdotool")
                .args(["windowactivate", "--sync", id])
                .status()
                .unwrap()
                .success());
            pump();
        }
        fn menu(window: &gtk::Window) -> gtk::PopoverMenu {
            key("shift+F10");
            descendants(window.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::PopoverMenu>().ok())
                .find(|popover| popover.is_mapped())
                .expect("native mapped menu")
        }
        fn labels(menu: &gtk::PopoverMenu) -> Vec<String> {
            descendants(menu.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
                .map(|label| label.text().to_string())
                .collect()
        }
        fn activate(menu: &gtk::PopoverMenu, name: &str) {
            let button = descendants(menu.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
                .find(|button| {
                    descendants(button.upcast_ref()).into_iter().any(|widget| {
                        widget
                            .downcast::<gtk::Label>()
                            .is_ok_and(|label| label.text() == name)
                    })
                })
                .expect("named menu button");
            assert!(button.grab_focus());
            key("Return");
        }
        let config = std::env::var_os("XDG_CONFIG_HOME").unwrap();
        crate::test_isolation::assert_below_check_root(std::path::Path::new(&config));
        let app = adw::Application::builder()
            .application_id("com.github.among-terminal.menu-rebind-test")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gio::Cancellable>).unwrap();
        build(&app, None);
        pump();
        let window = app.active_window().unwrap();
        focus(&window);
        let initial = menu(&window);
        assert!(labels(&initial).contains(&"Shift+Ctrl+N".into()));
        key("Escape");
        window.activate_action("win.preferences", None).unwrap();
        pump();
        let prefs = gtk::Window::list_toplevels()
            .into_iter()
            .find_map(|widget| widget.downcast::<adw::PreferencesWindow>().ok())
            .unwrap();
        // Preferences opens on General; shortcut rows on the hidden Keyboard
        // page take focus but never receive the typed key sequence.
        prefs.set_visible_page_name("keyboard");
        pump();
        focus(&prefs);
        for (action, sequence) in [
            (Action::SplitPane, "F9"),
            (Action::ToggleZoom, "Escape"),
            (Action::ClosePane, "Escape"),
        ] {
            let row = descendants(prefs.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<adw::ActionRow>().ok())
                .find(|row| row.title() == action.label())
                .unwrap();
            assert!(row.grab_focus());
            key("Return");
            key(sequence);
        }
        prefs.close();
        pump();
        focus(&window);
        let rebound = menu(&window);
        let hints = labels(&rebound);
        assert!(hints.contains(&"F9".into()));
        assert!(!hints.contains(&"Shift+Ctrl+N".into()));
        assert!(!hints.contains(&"Shift+Ctrl+X".into()));
        assert!(!hints.contains(&"Shift+Ctrl+W".into()));
        activate(&rebound, "Split Pane");
        let terminals = descendants(window.upcast_ref())
            .into_iter()
            .filter_map(|widget| widget.downcast::<vte::Terminal>().ok())
            .collect::<Vec<_>>();
        assert_eq!(terminals.len(), 2);
        let expanded = menu(&window);
        activate(&expanded, "Expand Pane");
        let restore = menu(&window);
        assert!(labels(&restore).contains(&"Restore Pane".into()));
        activate(&restore, "Restore Pane");
        let close = menu(&window);
        activate(&close, "Close Terminal");
        let survivors = descendants(window.upcast_ref())
            .into_iter()
            .filter_map(|widget| widget.downcast::<vte::Terminal>().ok())
            .collect::<Vec<_>>();
        assert_eq!(survivors.len(), 1);
        assert!(survivors[0].has_focus());
        assert_eq!(toast_widget_count(window.upcast_ref()), 0);
        println!("PASS live Preferences rebind/unbind refreshes native menu hints; split, unbound zoom/restore and close dispatch after win-group replacement");
        window.destroy();
        pump();
    }

    #[test]
    #[ignore = "requires an isolated graphical session"]
    fn slow_session_writes_do_not_block_terminal_input() {
        use super::*;
        use std::path::PathBuf;
        fn slow_writer(path: PathBuf) -> Result<crate::session::Writer, String> {
            crate::session::Writer::with_save(path, |path, snapshot| {
                std::fs::write(path.with_extension("blocked"), b"waiting")
                    .map_err(|error| error.to_string())?;
                std::thread::sleep(Duration::from_secs(4));
                crate::session::save(path, snapshot)
            })
        }
        fn wait_for(predicate: impl Fn() -> bool, timeout: Duration) {
            let deadline = std::time::Instant::now() + timeout;
            while !predicate() && std::time::Instant::now() < deadline {
                while glib::MainContext::default().iteration(false) {}
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(predicate());
        }
        // This test replaces XDG_CONFIG_HOME itself, so its private
        // configuration must also live below the harness check root.
        let base = crate::test_isolation::check_root().join(format!(
            "among-session-slow-{}-{}",
            std::process::id(),
            glib::uuid_string_random()
        ));
        std::fs::create_dir_all(base.join("data/among")).unwrap();
        std::fs::create_dir_all(base.join("config/among")).unwrap();
        std::env::set_var("XDG_DATA_HOME", base.join("data"));
        std::env::set_var("XDG_CONFIG_HOME", base.join("config"));
        std::env::set_var("SHELL", "/bin/sh");
        let app = adw::Application::builder()
            .application_id("com.github.among-terminal.slow-session-test")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.connect_activate(|app| {
            let _ = build_with_writer(app, None, slow_writer);
        });
        app.register(None::<&gio::Cancellable>).unwrap();
        app.activate();
        let session = base.join("data/among/session.json");
        wait_for(
            || session.with_extension("blocked").exists(),
            Duration::from_secs(5),
        );
        let window = app.active_window().unwrap();
        window.present();
        let win = std::process::Command::new("xdotool")
            .args([
                "search",
                "--onlyvisible",
                "--pid",
                &std::process::id().to_string(),
            ])
            .output()
            .unwrap();
        let win = String::from_utf8(win.stdout)
            .unwrap()
            .split_whitespace()
            .last()
            .unwrap()
            .to_string();
        assert!(std::process::Command::new("xdotool")
            .args(["windowactivate", "--sync", &win])
            .status()
            .unwrap()
            .success());
        assert!(std::process::Command::new("xdotool")
            .args(["windowfocus", "--sync", &win])
            .status()
            .unwrap()
            .success());
        let output = base.join("typed-while-saving");
        assert!(std::process::Command::new("xdotool")
            .args([
                "type",
                "--clearmodifiers",
                &format!("printf alive > '{}'", output.display())
            ])
            .status()
            .unwrap()
            .success());
        assert!(std::process::Command::new("xdotool")
            .args(["key", "--clearmodifiers", "Return"])
            .status()
            .unwrap()
            .success());
        wait_for(|| output.exists(), Duration::from_secs(1));
        assert_eq!(std::fs::read_to_string(output).unwrap(), "alive");
        assert!(
            !session.exists(),
            "typing completed before the slow storage operation"
        );
        wait_for(|| session.exists(), Duration::from_secs(6));
        assert!(crate::session::load(&session).unwrap().is_some());
        window.destroy();
        println!(
            "PASS actual terminal input during four-second storage delay; evidence: {}",
            base.display()
        );
    }
    use super::*;

    #[test]
    #[ignore = "requires isolated XDG directories, display and xdotool; driven by among-tools check-preferences"]
    fn preferences_persist_across_fresh_processes() {
        const CLOCK: &str = "github:1431055733/clock";
        if super::plugin_tests::installation::published_lifecycle::prerelease_acceptance() {
            // Persistence uses its own synthetic receipts; the executable and
            // resource bytes must still belong to the pinned published input.
            let _ = super::plugin_tests::installation::published_lifecycle::observed();
        }
        fn seed_preferences_fixture() {
            use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
            let root = crate::plugin::inventory::root().unwrap();
            crate::test_isolation::assert_below_check_root(&root);
            if root.join("installed.json").exists() {
                return;
            }
            let inputs =
                std::path::PathBuf::from(std::env::var_os("AMONG_OFFICIAL_PLUGIN_INPUTS").unwrap());
            let catalogue_bytes = std::fs::read(inputs.join("among-plugins.json")).unwrap();
            let prepared: serde_json::Value =
                serde_json::from_slice(&std::fs::read(inputs.join("inputs.json")).unwrap())
                    .unwrap();
            assert_eq!(
                crate::plugin::inventory::checksum(&catalogue_bytes).unwrap(),
                prepared["catalogue_sha256"].as_str().unwrap()
            );
            let catalogue =
                crate::plugin::install::metadata::Catalogue::parse(&catalogue_bytes).unwrap();
            let platform = crate::plugin::install::metadata::Platform::current().unwrap();
            let mut receipts = Vec::new();
            for (index, plugin) in catalogue.plugins.iter().enumerate() {
                let version = &plugin.versions[0];
                let artifact = version.select(&platform).unwrap();
                // Persistence fixture only: real published executable/resource
                // bytes, synthetic local receipts, never installation acceptance.
                let receipt = crate::plugin::inventory::Receipt {
                    origin: crate::plugin::inventory::Provenance::Release(
                        crate::plugin::inventory::ReleaseOrigin {
                            repository_id: 1431055733,
                            owner: "fixture".into(),
                            repository: "preferences".into(),
                            release_id: 1,
                            asset_id: 2,
                            source: None,
                        },
                    ),
                    plugin_id: plugin.id.clone(),
                    revision: version.revision.clone(),
                    manifest_sha256: version.manifest_sha256.clone(),
                    package_sha256: artifact.sha256.clone(),
                    generation: format!("{:064x}", index + 1),
                    installation: None,
                };
                let package = receipt.package_path(&root);
                for member in &artifact.members {
                    let source = inputs.join(&plugin.id).join(&member.path);
                    let metadata = std::fs::symlink_metadata(&source).unwrap();
                    assert!(
                        metadata.is_file()
                            && metadata.len() == member.size
                            && metadata.len() <= 64 * 1024 * 1024
                    );
                    let bytes = std::fs::read(&source).unwrap();
                    assert_eq!(
                        crate::plugin::inventory::checksum(&bytes).unwrap(),
                        member.sha256
                    );
                    let target = package.join(&member.path);
                    std::fs::DirBuilder::new()
                        .recursive(true)
                        .mode(0o700)
                        .create(target.parent().unwrap())
                        .unwrap();
                    std::fs::write(&target, bytes).unwrap();
                    std::fs::set_permissions(
                        target,
                        std::fs::Permissions::from_mode(if member.executable {
                            0o700
                        } else {
                            0o600
                        }),
                    )
                    .unwrap();
                }
                receipts.push(receipt);
            }
            std::fs::write(
                root.join("installed.json"),
                serde_json::json!({"version":1,"installations":receipts}).to_string(),
            )
            .unwrap();
            std::fs::set_permissions(
                root.join("installed.json"),
                std::fs::Permissions::from_mode(0o600),
            )
            .unwrap();
            assert_eq!(crate::plugin::inventory::read(&root).unwrap().len(), 3);
        }
        fn pump() {
            let end = std::time::Instant::now() + Duration::from_millis(450);
            while std::time::Instant::now() < end {
                while glib::MainContext::default().pending() {
                    glib::MainContext::default().iteration(false);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        fn descendants(widget: &gtk::Widget) -> Vec<gtk::Widget> {
            let mut result = vec![widget.clone()];
            let mut child = widget.first_child();
            while let Some(node) = child {
                result.extend(descendants(&node));
                child = node.next_sibling();
            }
            result
        }
        fn xdo(args: &[&str]) -> String {
            let mut command = std::process::Command::new("xdotool");
            if matches!(args.first(), Some(&"key") | Some(&"type")) {
                command
                    .arg(args[0])
                    .arg("--clearmodifiers")
                    .args(&args[1..]);
            } else {
                command.args(args);
            }
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().into()
        }
        fn focus(window: &impl IsA<gtk::Window>) -> String {
            let pid = std::process::id().to_string();
            let title = window.as_ref().title().unwrap();
            let ids = xdo(&["search", "--onlyvisible", "--pid", &pid, "--name", &title]);
            let id = ids.lines().last().unwrap().to_string();
            xdo(&["windowactivate", "--sync", &id]);
            xdo(&["windowfocus", "--sync", &id]);
            pump();
            id
        }
        fn row(prefs: &adw::PreferencesWindow, title: &str) -> adw::ActionRow {
            descendants(prefs.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<adw::ActionRow>().ok())
                .find(|row| row.title() == title)
                .unwrap()
        }
        /// The review opens after the key event is dispatched; a slow runner can
        /// need longer than one pump. Fails if it never opens.
        fn await_review(prefs: &adw::PreferencesWindow) {
            let end = std::time::Instant::now() + Duration::from_secs(10);
            while prefs.visible_dialog().is_none() {
                assert!(
                    std::time::Instant::now() < end,
                    "the access review did not open"
                );
                while glib::MainContext::default().pending() {
                    glib::MainContext::default().iteration(false);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        fn accept_review(prefs: &adw::PreferencesWindow) {
            let Some(dialog) = prefs.visible_dialog() else {
                return;
            };
            let accept = descendants(dialog.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
                .find(|button| button.label().as_deref() == Some("Accept and enable"))
                .unwrap();
            assert!(accept.grab_focus());
            xdo(&["key", "Return"]);
            pump();
        }
        let phase = std::env::var("AMONG_PREFERENCES_TEST_PHASE").unwrap();
        let path = crate::settings::directory()
            .unwrap()
            .join("managed-plugins.json");
        crate::test_isolation::assert_below_check_root(&path);
        seed_preferences_fixture();
        let entries =
            crate::plugin::inventory::read(&crate::plugin::inventory::root().unwrap()).unwrap();
        let name = |id: &str| {
            entries
                .iter()
                .find(|entry| entry.receipt.plugin_id == id)
                .unwrap()
                .inspected
                .as_ref()
                .unwrap()
                .manifest
                .name
                .clone()
        };
        glib::set_prgname(Some("among-settings-test"));
        let app = adw::Application::builder()
            .application_id("com.github.among-terminal.settings-test")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gio::Cancellable>).unwrap();
        let ctx = build_with_writer(&app, None, crate::session::Writer::new).unwrap();
        pump();
        let window = ctx.window.clone();
        gtk::prelude::WidgetExt::activate_action(&window, "win.preferences", None).unwrap();
        pump();
        let prefs = gtk::Window::list_toplevels()
            .into_iter()
            .find_map(|window| window.downcast::<adw::PreferencesWindow>().ok())
            .unwrap();
        assert_eq!(prefs.visible_page_name().as_deref(), Some("plugins"));
        // The phases below start from the Notifications page, which used to be
        // the page shown on open.
        prefs.set_visible_page_name("notifications");
        pump();
        if phase.starts_with("invalid-") {
            prefs.set_visible_page_name("keyboard");
            pump();
            let broken_path = if phase == "invalid-plugins" {
                path.clone()
            } else {
                path.with_file_name("shortcuts.json")
            };
            let bytes = std::fs::read(&broken_path).unwrap();
            let storage = row(&prefs, "Some preferences could not be saved or loaded");
            assert!(storage
                .ancestor(adw::PreferencesGroup::static_type())
                .unwrap()
                .is_visible());
            assert!(storage
                .subtitle()
                .unwrap()
                .contains(if phase == "invalid-plugins" {
                    "managed-plugins.json"
                } else {
                    "shortcuts.json"
                }));
            let split = row(&prefs, &Action::SplitPane.label());
            assert_eq!(
                split.subtitle().unwrap(),
                if phase == "invalid-plugins" {
                    "F11"
                } else {
                    "<Control><Shift>n"
                }
            );
            focus(&prefs);
            assert!(split.grab_focus());
            xdo(&["key", "Return"]);
            pump();
            xdo(&["key", "F9"]);
            pump();
            if phase != "invalid-plugins" {
                assert!(storage.subtitle().unwrap().contains("session-only"));
                let plugin = row(&prefs, &name("clock"));
                let switch = descendants(plugin.upcast_ref())
                    .into_iter()
                    .find_map(|node| node.downcast::<gtk::Switch>().ok())
                    .unwrap();
                let page = switch
                    .ancestor(adw::PreferencesPage::static_type())
                    .unwrap()
                    .downcast::<adw::PreferencesPage>()
                    .unwrap();
                prefs.set_visible_page(&page);
                pump();
                assert!(switch.grab_focus());
                xdo(&["key", "space"]);
                pump();
                accept_review(&prefs);
                assert_eq!(
                    crate::settings::load(&path, crate::settings::Document::ManagedPlugins)
                        .unwrap()["plugins"][CLOCK]["enabled"],
                    true
                );
            } else {
                assert_eq!(
                    crate::settings::load(
                        &path.with_file_name("shortcuts.json"),
                        crate::settings::Document::Shortcuts
                    )
                    .unwrap()["overrides"]["split-pane"],
                    "F9"
                );
            }
            assert_eq!(
                std::fs::read(&broken_path).unwrap(),
                bytes,
                "bad document is never silently replaced"
            );
            if let Ok(file) = std::env::var("AMONG_PREFERENCES_SCREENSHOT") {
                let id = focus(&prefs);
                assert!(std::process::Command::new("import")
                    .args(["-window", &id, &file])
                    .status()
                    .unwrap()
                    .success());
            }
            prefs.destroy();
            pump();
            focus(&window);
            xdo(&["key", "F9"]);
            pump();
            assert_eq!(
                descendants(window.upcast_ref())
                    .iter()
                    .filter(|widget| widget.is::<vte::Terminal>())
                    .count(),
                2
            );
            eprintln!("PASS independent startup and failure handling: {phase}");
            window.destroy();
            return;
        }
        let plugin_row = row(&prefs, &name("clock"));
        for id in ["system-status", "pane-pwd"] {
            let plugin = row(&prefs, &name(id));
            let toggle = descendants(plugin.upcast_ref())
                .into_iter()
                .find_map(|node| node.downcast::<gtk::Switch>().ok())
                .unwrap();
            assert!(
                !toggle.is_active(),
                "untouched plugin choice remains disabled: {id}"
            );
        }
        if matches!(phase.as_str(), "edit" | "off" | "failure") {
            assert_eq!(
                ctx.state.borrow().plugins.supervised_count(),
                0,
                "disabled plugin must not be spawned"
            );
        }
        let switch = descendants(plugin_row.upcast_ref())
            .into_iter()
            .find_map(|widget| widget.downcast::<gtk::Switch>().ok())
            .unwrap();
        let plugin_page = switch
            .ancestor(adw::PreferencesPage::static_type())
            .unwrap()
            .downcast::<adw::PreferencesPage>()
            .unwrap();
        prefs.set_visible_page(&plugin_page);
        pump();
        focus(&prefs);
        if phase == "edit" {
            let cancelled = row(&prefs, &Action::SplitPane.label());
            cancelled.emit_by_name::<()>("activated", &[]);
            cancelled.emit_by_name::<()>("activated", &[]);
            assert!(
                !path.with_file_name("shortcuts.json").exists(),
                "cancelled capture does not save"
            );
            assert!(!switch.is_active());
            assert!(switch.grab_focus());
            // The key goes to the focused window, so let the focus change reach
            // the display first; then wait for the review that the key opens.
            pump();
            xdo(&["key", "space"]);
            pump();
            await_review(&prefs);
            accept_review(&prefs);
            // The row follows the host on a later pass; give a slow runner time
            // and name the host's states if the switch never turns on.
            for _ in 0..20 {
                if switch.is_active() {
                    break;
                }
                pump();
            }
            assert!(
                switch.is_active(),
                "the switch stayed off after the review was accepted; host states: {:?}",
                ctx.state.borrow().plugins.listing()
            );
            assert_eq!(
                crate::settings::load(&path, crate::settings::Document::ManagedPlugins).unwrap()
                    ["plugins"][CLOCK]["enabled"],
                true
            );
            let resource = row(&prefs, &name("system-status"));
            let resource_switch = descendants(resource.upcast_ref())
                .into_iter()
                .find_map(|node| node.downcast::<gtk::Switch>().ok())
                .unwrap();
            assert!(resource_switch.grab_focus());
            xdo(&["key", "space"]);
            pump();
            accept_review(&prefs);
            pump();
            assert!(resource_switch.is_active());
            assert!(
                descendants(window.upcast_ref())
                    .iter()
                    .filter(|widget| widget.is::<gtk::ProgressBar>())
                    .count()
                    >= 2,
                "enabled resource plugin renders real bars"
            );
            assert!(resource_switch.grab_focus());
            xdo(&["key", "space"]);
            pump();
            assert!(!resource_switch.is_active());
            assert_eq!(
                descendants(window.upcast_ref())
                    .iter()
                    .filter(|widget| widget.is::<gtk::ProgressBar>())
                    .count(),
                0,
                "disabling resources withdraws bars"
            );
            for (action, key) in [(Action::SplitPane, "F11"), (Action::ToggleZoom, "Escape")] {
                let row = row(&prefs, &action.label());
                let page = row
                    .ancestor(adw::PreferencesPage::static_type())
                    .unwrap()
                    .downcast::<adw::PreferencesPage>()
                    .unwrap();
                prefs.set_visible_page(&page);
                pump();
                assert!(row.grab_focus());
                xdo(&["key", "Return"]);
                pump();
                assert_eq!(row.subtitle().unwrap(), "Press a key combination…");
                xdo(&["key", key]);
                pump();
            }
            let stored = crate::settings::load(
                &path.with_file_name("shortcuts.json"),
                crate::settings::Document::Shortcuts,
            )
            .unwrap();
            assert_eq!(stored["overrides"]["split-pane"], "F11");
            assert!(stored["overrides"]
                .as_object()
                .unwrap()
                .contains_key("fullscreen"));
            assert!(stored["overrides"]["fullscreen"].is_null());
            assert!(stored["overrides"]["toggle-zoom"].is_null());
        } else {
            assert_eq!(
                switch.is_active(),
                phase != "off" && phase != "failure",
                "desired plugin choice restored"
            );
            assert_eq!(
                row(&prefs, &Action::SplitPane.label()).subtitle().unwrap(),
                "F11"
            );
            assert_eq!(
                row(&prefs, &Action::ToggleZoom.label()).subtitle().unwrap(),
                "Disabled"
            );
            assert_eq!(
                row(&prefs, &Action::ToggleFullscreen.label())
                    .subtitle()
                    .unwrap(),
                "Disabled"
            );
            if phase == "disable" {
                assert!(switch.grab_focus());
                xdo(&["key", "space"]);
                pump();
                assert!(!switch.is_active());
                assert_eq!(
                    crate::settings::load(&path, crate::settings::Document::ManagedPlugins)
                        .unwrap()["plugins"][CLOCK]["enabled"],
                    false
                );
            }
            if phase == "failure" {
                use std::os::unix::fs::PermissionsExt;
                let parent = path.parent().unwrap();
                let original = std::fs::read(&path).unwrap();
                std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o500)).unwrap();
                assert!(switch.grab_focus());
                xdo(&["key", "space"]);
                pump();
                assert!(switch.is_active(), "runtime edit remains active");
                assert_eq!(std::fs::read(&path).unwrap(), original);
                let storage = row(&prefs, "Some preferences could not be saved or loaded");
                assert!(storage.subtitle().unwrap().contains("session-only"));
                assert!(storage
                    .ancestor(adw::PreferencesGroup::static_type())
                    .unwrap()
                    .is_visible());
                std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700)).unwrap();
                focus(&prefs);
                assert!(switch.grab_focus());
                xdo(&["key", "space"]);
                pump();
                assert!(!switch.is_active());
                focus(&prefs);
                assert!(switch.grab_focus());
                xdo(&["key", "space"]);
                pump();
                assert_eq!(
                    crate::settings::load(&path, crate::settings::Document::ManagedPlugins)
                        .unwrap()["plugins"][CLOCK]["enabled"],
                    true
                );
                assert!(
                    !storage
                        .ancestor(adw::PreferencesGroup::static_type())
                        .unwrap()
                        .is_visible(),
                    "warning cleared after successful save"
                );
            }
            if phase == "fault" {
                let pids = ctx.state.borrow().plugins.supervised_pids();
                assert_eq!(
                    pids.len(),
                    1,
                    "only the explicitly enabled clock process exists"
                );
                assert!(std::process::Command::new("kill")
                    .args(["-KILL", &pids[0].to_string()])
                    .status()
                    .unwrap()
                    .success());
                pump();
                prefs.destroy();
                pump();
                gtk::prelude::WidgetExt::activate_action(&window, "win.preferences", None).unwrap();
                pump();
                let reopened = gtk::Window::list_toplevels()
                    .into_iter()
                    .find_map(|window| window.downcast::<adw::PreferencesWindow>().ok())
                    .unwrap();
                let fault_row = row(&reopened, &name("clock"));
                assert!(fault_row.subtitle().unwrap().contains("Stopped"));
                assert!(descendants(fault_row.upcast_ref())
                    .into_iter()
                    .find_map(|widget| widget.downcast::<gtk::Switch>().ok())
                    .unwrap()
                    .is_active());
                assert_eq!(
                    crate::settings::load(&path, crate::settings::Document::ManagedPlugins)
                        .unwrap()["plugins"][CLOCK]["enabled"],
                    true
                );
                reopened.destroy();
                pump();
            }
        }
        if phase != "fault" {
            if let Ok(file) = std::env::var("AMONG_PREFERENCES_SCREENSHOT") {
                let id = focus(&prefs);
                assert!(std::process::Command::new("import")
                    .args(["-window", &id, &file])
                    .status()
                    .unwrap()
                    .success());
            }
        }
        if phase != "fault" {
            prefs.destroy();
        }
        pump();
        focus(&window);
        if matches!(phase.as_str(), "restore" | "off") {
            xdo(&["key", "ctrl+shift+n"]);
            pump();
            assert_eq!(
                descendants(window.upcast_ref())
                    .iter()
                    .filter(|widget| widget.is::<vte::Terminal>())
                    .count(),
                1
            );
            xdo(&["key", "F11"]);
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while descendants(window.upcast_ref())
                .iter()
                .filter(|widget| widget.is::<vte::Terminal>())
                .count()
                != 2
                && std::time::Instant::now() < deadline
            {
                pump();
            }
            assert_eq!(
                descendants(window.upcast_ref())
                    .iter()
                    .filter(|widget| widget.is::<vte::Terminal>())
                    .count(),
                2
            );
            assert!(
                !window.is_fullscreen(),
                "displaced fullscreen remains unbound"
            );
        }
        let terminal = descendants(window.upcast_ref())
            .into_iter()
            .filter_map(|widget| widget.downcast::<vte::Terminal>().ok())
            .find(|term| term.has_focus())
            .unwrap();
        xdo(&["type", r#"printf '\033]0;persistence-input-ok\007'"#]);
        xdo(&["key", "Return"]);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while terminal.window_title().as_deref() != Some("persistence-input-ok")
            && std::time::Instant::now() < deadline
        {
            pump();
        }
        assert_eq!(terminal.window_title().unwrap(), "persistence-input-ok");
        assert_eq!(toast_widget_count(window.upcast_ref()), 0);
        eprintln!("PASS real Preferences {phase}, saved files and terminal typing");
        // End only this isolated test process; no shutdown save is invoked.
        window.destroy();
    }

    #[test]
    #[ignore = "requires an isolated display and private XDG roots"]
    fn opening_preferences_does_not_flush_a_pending_terminal_edit() {
        fn pump() {
            let end = std::time::Instant::now() + Duration::from_millis(500);
            while std::time::Instant::now() < end {
                while glib::MainContext::default().pending() {
                    glib::MainContext::default().iteration(false);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        let root =
            std::env::temp_dir().join(format!("among-terminal-open-prefs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("among")).unwrap();
        std::fs::set_permissions(
            root.join("among"),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        std::env::set_var("XDG_CONFIG_HOME", &root);
        let target = root.join("original-terminal.json");
        let original = br#"{"version":1,"external":true}"#.to_vec();
        std::fs::write(&target, &original).unwrap();
        let link = root.join("among/terminal.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        glib::set_prgname(Some("among-terminal-open-prefs-test"));
        let app = adw::Application::builder()
            .application_id("com.github.among-terminal.open-prefs-test")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gio::Cancellable>).unwrap();
        let app_window = build_with_writer(&app, None, crate::session::Writer::new)
            .expect("host window is built");
        pump();
        assert!(app_window
            .state
            .borrow_mut()
            .settings
            .terminal_appearance_changed(crate::settings::TerminalEdit::TextBackground(
                crate::terminal_appearance::TextBackgroundId::GrayOnBlack,
            ))
            .is_err());
        assert_eq!(std::fs::read(&target).unwrap(), original);

        // Repair the destination without changing its bytes. The old
        // open_preferences retry would flush the pending text edit here.
        std::fs::remove_file(&link).unwrap();
        std::fs::write(&link, &original).unwrap();
        open_preferences(&app_window);
        pump();
        let prefs = gtk::Window::list_toplevels()
            .into_iter()
            .find_map(|window| window.downcast::<adw::PreferencesWindow>().ok())
            .expect("Preferences window opens");
        prefs.destroy();
        pump();
        assert_eq!(
            std::fs::read(&link).unwrap(),
            original,
            "opening and closing Preferences must not flush pending edits"
        );

        app_window
            .state
            .borrow_mut()
            .settings
            .terminal_appearance_changed(crate::settings::TerminalEdit::AnsiPalette(
                crate::terminal_appearance::AnsiPaletteId::Tango,
            ))
            .unwrap();
        let value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&link).unwrap()).unwrap();
        assert_eq!(value["text_background"], "gray-on-black");
        assert_eq!(value["ansi_palette"], "tango");
        assert_eq!(value["external"], true);

        app_window.window.destroy();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    #[ignore = "requires a display, window manager and xdotool; run alone with --test-threads=1"]
    fn preferences_reopen_and_switch_geometry_work_in_a_live_window() {
        fn pump() {
            let end = std::time::Instant::now() + Duration::from_millis(500);
            while std::time::Instant::now() < end {
                while glib::MainContext::default().pending() {
                    glib::MainContext::default().iteration(false);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        fn descendants(widget: &gtk::Widget) -> Vec<gtk::Widget> {
            let mut out = vec![widget.clone()];
            let mut child = widget.first_child();
            while let Some(node) = child {
                out.extend(descendants(&node));
                child = node.next_sibling();
            }
            out
        }

        fn editor() -> adw::PreferencesWindow {
            gtk::Window::list_toplevels()
                .into_iter()
                .find_map(|window| window.downcast::<adw::PreferencesWindow>().ok())
                .expect("preferences window exists")
        }

        glib::set_prgname(Some("among-preferences-test"));
        let app = adw::Application::builder()
            .application_id("com.github.among-terminal.preferences-test")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gio::Cancellable>).unwrap();
        eprintln!("preferences test: building host");
        build(&app, None);
        pump();
        let window = app.active_window().expect("host window exists");
        let controls = descendants(window.upcast_ref());
        let settings = controls
            .iter()
            .find(|widget| widget.tooltip_text().as_deref() == Some("Settings"))
            .unwrap();
        let sidebar = controls
            .iter()
            .find(|widget| {
                widget.tooltip_text().as_deref() == Some("Collapse the sidebar to a strip")
            })
            .unwrap();
        assert!(
            settings.compute_bounds(&window).unwrap().x()
                < sidebar.compute_bounds(&window).unwrap().x()
        );
        let new_workspace = controls
            .iter()
            .find(|widget| widget.tooltip_text().as_deref() == Some("New workspace"))
            .unwrap();
        assert!(
            sidebar.compute_bounds(&window).unwrap().x()
                < new_workspace.compute_bounds(&window).unwrap().x()
        );
        assert!(settings.is_focusable() && sidebar.is_focusable() && new_workspace.is_focusable());

        // Exercise the actual host action twice. The old mem::take would make
        // the second editor describe every default binding as Disabled.
        for _ in 0..2 {
            eprintln!("preferences test: opening live editor");
            gtk::prelude::WidgetExt::activate_action(&window, "win.preferences", None).unwrap();
            pump();
            let prefs = editor();
            let rows: Vec<adw::ActionRow> = descendants(prefs.upcast_ref())
                .into_iter()
                .filter_map(|node| node.downcast().ok())
                .collect();
            for action in Bindings::default_actions() {
                let defaults = Bindings::defaults();
                let Some(bound) = defaults.accel_for(action) else {
                    continue;
                };
                let row = rows
                    .iter()
                    .find(|row| row.title() == action.label())
                    .expect("default action has a row");
                let subtitle = row.subtitle().expect("binding subtitle exists");
                assert_eq!(subtitle.as_str(), bound, "{}", action.label());
            }
            prefs.destroy();
            eprintln!("preferences test: default subtitles retained");
            pump();
        }

        let ids = std::process::Command::new("xdotool")
            .args([
                "search",
                "--onlyvisible",
                "--pid",
                &std::process::id().to_string(),
                "--name",
                window.title().unwrap().as_str(),
            ])
            .output()
            .unwrap();
        let text = String::from_utf8(ids.stdout).unwrap();
        let id = text.lines().last().expect("host X11 window");
        assert!(std::process::Command::new("xdotool")
            .args(["windowfocus", "--sync", id])
            .status()
            .unwrap()
            .success());
        assert!(std::process::Command::new("xdotool")
            .args(["key", "ctrl+shift+n"])
            .status()
            .unwrap()
            .success());
        pump();
        let terminals = descendants(window.upcast_ref())
            .iter()
            .filter(|node| node.is::<vte::Terminal>())
            .count();
        assert_eq!(
            terminals, 2,
            "default split shortcut still works after reopening preferences"
        );
        assert!(std::process::Command::new("xdotool")
            .args(["key", "--clearmodifiers", "ctrl+shift+t"])
            .status()
            .unwrap()
            .success());
        pump();
        assert_eq!(
            descendants(window.upcast_ref())
                .iter()
                .filter(|widget| widget.has_css_class("workspace-entry"))
                .count(),
            2,
            "new workspace remains available by keyboard"
        );
        assert!(new_workspace.grab_focus());
        assert!(std::process::Command::new("xdotool")
            .args(["key", "--clearmodifiers", "space"])
            .status()
            .unwrap()
            .success());
        pump();
        assert_eq!(
            descendants(window.upcast_ref())
                .iter()
                .filter(|widget| widget.has_css_class("workspace-entry"))
                .count(),
            3,
            "header button creates a workspace"
        );
        assert!(settings.grab_focus());
        assert!(std::process::Command::new("xdotool")
            .args(["key", "--clearmodifiers", "space"])
            .status()
            .unwrap()
            .success());
        pump();
        editor().destroy();
        pump();

        let toggled = Rc::new(std::cell::Cell::new(0));
        let desired = Rc::new(std::cell::Cell::new(true));
        prefs::present(
            &window,
            prefs::PreferencesContext {
                general: None,
                installations_changed: Rc::new(|| {}),
                on_closed: Rc::new(|| {}),
                storage_status: gtk::StringList::new(&[""]),
                bindings: Rc::new(RefCell::new(Bindings::defaults())),
                plugin_inventory: Rc::new({
                    let desired = desired.clone();
                    move || {
                        vec![crate::plugin::host::Overview::fixture(
                            "test-plugin",
                            crate::plugin::host::PluginState::Running,
                            desired.get(),
                        )]
                    }
                }),
                plugin_details: Rc::new(|_| None),
                save_plugin_settings: Rc::new(|_, _, _| Err("no settings in this fixture".into())),
                plugin_configuration: Rc::new(|_| crate::plugin::host::Configuration::NotApplied),
                restart_plugin: Rc::new(|_, _, _| {}),
                package_action: Rc::new(|_, _, _, _| {}),
                retained_settings: Rc::new(|| Ok(Vec::new())),
                delete_retained_settings: Rc::new(|_| {
                    Err("no retained settings in this fixture".into())
                }),
                enable_plugin: Rc::new({
                    let desired = desired.clone();
                    move |_, _| desired.set(true)
                }),
                disable_plugin: Rc::new({
                    let toggled = toggled.clone();
                    let desired = desired.clone();
                    move |_| {
                        desired.set(false);
                        toggled.set(toggled.get() + 1);
                    }
                }),
                allow_reduced_protection: Rc::new(|_, _| Err("no kernel in this fixture".into())),
                bindings_changed: Rc::new(|| {}),
                terminal: crate::prefs::terminal::test_context(),
            },
        );
        pump();
        let prefs = editor();
        let plugin_row = descendants(prefs.upcast_ref())
            .into_iter()
            .filter_map(|node| node.downcast::<adw::ActionRow>().ok())
            .find(|row| row.title() == "test-plugin")
            .expect("identity-scoped test plugin row");
        let switch = descendants(plugin_row.upcast_ref())
            .into_iter()
            .find_map(|node| node.downcast::<gtk::Switch>().ok())
            .expect("plugin switch");
        let page = switch
            .ancestor(adw::PreferencesPage::static_type())
            .unwrap()
            .downcast::<adw::PreferencesPage>()
            .unwrap();
        prefs.set_visible_page(&page);
        pump();
        let row = switch
            .ancestor(adw::ActionRow::static_type())
            .unwrap()
            .downcast::<adw::ActionRow>()
            .unwrap();
        for scheme in [adw::ColorScheme::ForceLight, adw::ColorScheme::ForceDark] {
            adw::StyleManager::default().set_color_scheme(scheme);
            pump();
            assert_eq!(switch.valign(), gtk::Align::Center);
            assert!(
                switch.height() > 0 && switch.height() < row.height(),
                "switch={} row={}",
                switch.height(),
                row.height()
            );
            let rect = switch.compute_bounds(&row).unwrap();
            assert!((rect.y() + rect.height() / 2.0 - row.height() as f32 / 2.0).abs() <= 1.0);
            eprintln!(
                "preferences geometry: switch={}x{} row_height={}",
                switch.width(),
                switch.height(),
                row.height()
            );
        }
        assert!(
            switch.is_focusable(),
            "the plugin enable switch remains reachable by keyboard"
        );
        assert!(switch.grab_focus());
        pump();
        let ids = std::process::Command::new("xdotool")
            .args([
                "search",
                "--onlyvisible",
                "--pid",
                &std::process::id().to_string(),
                "--name",
                "Preferences",
            ])
            .output()
            .unwrap();
        let text = String::from_utf8(ids.stdout).unwrap();
        let id = text.lines().last().expect("test preferences X11 window");
        assert!(std::process::Command::new("xdotool")
            .args(["windowfocus", "--sync", id])
            .status()
            .unwrap()
            .success());
        assert!(std::process::Command::new("xdotool")
            .args(["key", "space"])
            .status()
            .unwrap()
            .success());
        pump();
        assert!(!switch.is_active(), "Space toggles the focused switch");
        assert_eq!(
            toggled.get(),
            1,
            "keyboard activation reaches the disable callback"
        );
        prefs.destroy();
        window.destroy();
        app.quit();
    }
    #[test]
    fn a_pane_is_found_in_the_tree_by_path() {
        let tree = Node::single_pane(PaneId(1))
            .split_pane(PaneId(1), Orientation::Vertical, PaneId(2))
            .unwrap()
            .split_pane(PaneId(2), Orientation::Horizontal, PaneId(3))
            .unwrap();
        assert_eq!(find_pane_path(&tree, PaneId(1)), Some(vec![0]));
        assert_eq!(find_pane_path(&tree, PaneId(2)), Some(vec![1, 0]));
        assert_eq!(find_pane_path(&tree, PaneId(3)), Some(vec![1, 1]));
        assert_eq!(find_pane_path(&tree, PaneId(99)), None);
    }

    fn side_by_side() -> Node {
        Node::single_pane(PaneId(1))
            .split_pane(PaneId(1), Orientation::Vertical, PaneId(2))
            .unwrap()
    }

    #[test]
    fn each_axis_selects_the_nearest_divider_of_its_orientation() {
        // Pane 2 sits in a stacked split that is itself the right side of a
        // side-by-side split: Down selects the inner divider, Left the outer
        // one. Both sides of a divider select it.
        let tree = side_by_side()
            .split_pane(PaneId(2), Orientation::Horizontal, PaneId(3))
            .unwrap();
        assert_eq!(
            divider_path_for_pane(&tree, PaneId(1), Orientation::Vertical),
            Some(vec![])
        );
        assert_eq!(
            divider_path_for_pane(&tree, PaneId(2), Orientation::Vertical),
            Some(vec![])
        );
        assert_eq!(
            divider_path_for_pane(&tree, PaneId(2), Orientation::Horizontal),
            Some(vec![1])
        );
        assert_eq!(
            divider_path_for_pane(&tree, PaneId(3), Orientation::Horizontal),
            Some(vec![1])
        );
        assert_eq!(
            divider_path_for_pane(&tree, PaneId(3), Orientation::Vertical),
            Some(vec![])
        );
    }

    #[test]
    fn an_axis_with_no_divider_has_no_resize_path() {
        let tree = side_by_side();
        assert_eq!(
            divider_path_for_pane(&tree, PaneId(1), Orientation::Horizontal),
            None
        );
        assert_eq!(
            divider_path_for_pane(&tree, PaneId(42), Orientation::Vertical),
            None
        );
        assert_eq!(
            divider_path_for_pane(
                &Node::single_pane(PaneId(1)),
                PaneId(1),
                Orientation::Vertical
            ),
            None
        );
    }

    #[test]
    fn a_keyboard_step_stops_at_the_one_cell_floor() {
        // A 400px split with 9px cells: the floor is one cell, so shrinking
        // from the floor cannot move the divider further.
        let step = ((400.0 * RESIZE_STEP).round() as i32).max(1);
        assert_eq!(
            crate::size::snap_position(9 - step, 9, 400, 0, 400, 0, 0),
            9
        );
        assert!(crate::size::snap_position(9 + step, 9, 400, 0, 400, 0, 0) > 9);
    }

    #[test]
    fn the_resize_hint_shows_cells_only_when_known() {
        assert_eq!(resize_hint_text(62, Some((96, 34))), "62% · 96×34");
        assert_eq!(resize_hint_text(62, None), "62%");
        // A zero cell count from a degenerate allocation is never shown.
        assert_eq!(resize_hint_text(100, Some((0, 0))), "100% · 1×1");
    }

    #[test]
    fn split_cell_metrics_fall_back_to_the_trailing_leaf() {
        let tree = side_by_side();
        let cell = CellSize {
            width: 9,
            height: 18,
        };
        // Only the trailing pane has reported metrics; the split uses them.
        let resolved = split_cell_size_with(&tree, &[], |id| (id == PaneId(2)).then_some(cell));
        assert_eq!(resolved, Some(cell));
        // The leading pane wins when both are known.
        let resolved = split_cell_size_with(&tree, &[], |_| Some(cell));
        assert_eq!(resolved, Some(cell));
        // No metrics anywhere means no grid.
        assert_eq!(split_cell_size_with(&tree, &[], |_| None), None);
    }

    #[test]
    fn a_divider_offset_follows_its_axis_and_text_direction() {
        assert_eq!(divider_offset(true, false, 10.0, 99.0), 10.0);
        assert_eq!(divider_offset(true, true, 10.0, 99.0), -10.0);
        assert_eq!(divider_offset(false, false, 99.0, 10.0), 10.0);
        // A vertical divider is unaffected by the horizontal text direction.
        assert_eq!(divider_offset(false, true, 99.0, 10.0), 10.0);
    }

    #[test]
    fn scopes_without_an_argument_are_parsed() {
        // These carry no colon, which a naive split rejects.
        assert_eq!(parse_scope("app_header"), Some(Scope::AppHeader));
        assert_eq!(parse_scope("app_footer"), Some(Scope::AppFooter));
        assert_eq!(
            parse_scope("workspace_header"),
            Some(Scope::WorkspaceHeader)
        );
    }

    #[test]
    fn pane_scopes_carry_their_pane_id() {
        assert_eq!(
            parse_scope("pane_header:7"),
            Some(Scope::PaneHeader(PaneId(7)))
        );
        assert_eq!(
            parse_scope("pane_footer:2"),
            Some(Scope::PaneFooter(PaneId(2)))
        );
    }

    #[test]
    fn unknown_or_malformed_scopes_are_refused() {
        assert_eq!(parse_scope("main_window"), None);
        assert_eq!(parse_scope("pane_header:not-a-number"), None);
        assert_eq!(parse_scope("pane_header:"), None);
        assert_eq!(parse_scope(""), None);
    }

    #[test]
    fn summary_scopes_carry_a_workspace_index() {
        assert_eq!(parse_summary_scope("workspace_summary:0"), Some(0));
        assert_eq!(parse_summary_scope("workspace_summary:12"), Some(12));
        assert_eq!(parse_summary_scope("workspace_summary:x"), None);
        assert_eq!(parse_summary_scope("app_header"), None);
    }

    #[test]
    fn slice_ratio_marks_a_live_tree_correctly() {
        // Guards the invariant that ratios stay inside the open interval the
        // session reader accepts.
        let tree = Node::single_pane(PaneId(1))
            .split_pane(PaneId(1), Orientation::Vertical, PaneId(2))
            .unwrap();
        let ratio = tree.ratio_at(&[]).unwrap();
        assert!(ratio > 0.0 && ratio < 1.0);
    }
    /// The pending-drop half must be visible above the terminal for all four
    /// edges. The edge decision is shared with stacked panes; this exercises the
    /// side-by-side target that used to hide the left and right halves.
    #[test]
    #[ignore = "requires an isolated graphical session"]
    fn drop_indication_covers_a_half_above_the_terminal() {
        use super::*;

        fn pump() {
            let deadline = std::time::Instant::now() + Duration::from_millis(400);
            while std::time::Instant::now() < deadline {
                while glib::MainContext::default().pending() {
                    glib::MainContext::default().iteration(false);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        fn descendants(widget: &gtk::Widget) -> Vec<gtk::Widget> {
            let mut widgets = vec![widget.clone()];
            let mut child = widget.first_child();
            while let Some(node) = child {
                widgets.extend(descendants(&node));
                child = node.next_sibling();
            }
            widgets
        }
        fn frames(window: &gtk::Window) -> Vec<gtk::Widget> {
            descendants(window.upcast_ref())
                .into_iter()
                .filter(|widget| widget.has_css_class("pane-frame"))
                .collect()
        }
        fn shade(frame: &gtk::Widget) -> gtk::Widget {
            descendants(frame)
                .into_iter()
                .find(|widget| widget.has_css_class("pane-drop-shade"))
                .expect("the pane has a drop shade")
        }
        fn xdo(args: &[&str]) {
            let output = std::process::Command::new("xdotool")
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{args:?}: {output:?}");
        }

        let config = std::env::var_os("XDG_CONFIG_HOME").unwrap();
        crate::test_isolation::assert_below_check_root(std::path::Path::new(&config));
        let app = adw::Application::builder()
            .application_id("com.github.among-terminal.drop-indication-test")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gio::Cancellable>).unwrap();
        let ctx = build_with_writer(&app, None, crate::session::Writer::new).unwrap();
        pump();
        let window = app.active_window().unwrap();
        window.set_default_size(1400, 1000);
        pump();
        window
            .activate_action(
                &format!("win.{}", shortcuts::action_name(Action::SplitPane)),
                None,
            )
            .unwrap();
        pump();

        let frames = frames(&window);
        assert_eq!(frames.len(), 2, "the workspace has two panes");
        let target = PaneId(2);
        let shade = shade(&frames[1]);
        assert!(!shade.is_visible(), "the shade starts hidden");
        let source = descendants(&frames[0])
            .into_iter()
            .find(|widget| widget.has_css_class("pane-header"))
            .expect("the source pane has a header");
        let from = source.compute_bounds(&window).unwrap();
        let to = frames[1].compute_bounds(&window).unwrap();
        let (sx, sy) = window.surface_transform();
        let start_x = (f64::from(from.x() + from.width() / 2.0) + sx).round() as i32;
        let start_y = (f64::from(from.y() + from.height() / 2.0) + sy).round() as i32;
        let id = {
            let output = std::process::Command::new("xdotool")
                .args([
                    "search",
                    "--onlyvisible",
                    "--pid",
                    &std::process::id().to_string(),
                    "--name",
                    &window.title().unwrap(),
                ])
                .output()
                .unwrap();
            assert!(output.status.success());
            String::from_utf8(output.stdout)
                .unwrap()
                .lines()
                .last()
                .unwrap()
                .to_string()
        };
        xdo(&["windowactivate", "--sync", &id]);
        xdo(&[
            "mousemove",
            "--window",
            &id,
            &start_x.to_string(),
            &start_y.to_string(),
        ]);
        xdo(&["mousedown", "1"]);
        // Cross the drag threshold and enter the target over several motions:
        // one jump is not enough for the native drag to become a drop target.
        let first_x = (f64::from(to.x() + to.width() * 0.15) + sx).round() as i32;
        let first_y = (f64::from(to.y() + to.height() * 0.5) + sy).round() as i32;
        for step in 1..=8 {
            let x = start_x + (first_x - start_x) * step / 8;
            let y = start_y + (first_y - start_y) * step / 8;
            xdo(&["mousemove", "--window", &id, &x.to_string(), &y.to_string()]);
            std::thread::sleep(Duration::from_millis(50));
            pump();
        }
        std::thread::sleep(Duration::from_millis(200));
        pump();

        for (name, fx, fy) in [
            ("left", 0.15, 0.5),
            ("right", 0.85, 0.5),
            ("top", 0.5, 0.15),
            ("bottom", 0.5, 0.85),
        ] {
            let x = (f64::from(to.x() + to.width() * fx) + sx).round() as i32;
            let y = (f64::from(to.y() + to.height() * fy) + sy).round() as i32;
            xdo(&["mousemove", "--window", &id, &x.to_string(), &y.to_string()]);
            pump();
            // A native drag may need a motion inside the target before the
            // drop target reports its enter; nudge and retry rather than
            // depending on one exact event.
            let mut indication = None;
            for _ in 0..10 {
                indication = ctx
                    .state
                    .borrow()
                    .pane(target)
                    .and_then(|pane| pane.drop_indication());
                if indication == Some(name) {
                    break;
                }
                xdo(&[
                    "mousemove",
                    "--window",
                    &id,
                    &(x + 1).to_string(),
                    &y.to_string(),
                ]);
                pump();
                std::thread::sleep(Duration::from_millis(50));
                xdo(&["mousemove", "--window", &id, &x.to_string(), &y.to_string()]);
                pump();
            }
            assert_eq!(indication, Some(name), "the {name} half is indicated");
            assert!(
                ctx.state
                    .borrow()
                    .pane(PaneId(1))
                    .and_then(|pane| pane.drop_indication())
                    .is_none(),
                "the source pane shows no indication"
            );
            assert!(shade.is_visible(), "the {name} shade is visible");
            let bounds = shade.compute_bounds(&frames[1]).unwrap();
            assert!(
                (bounds.width() - to.width()).abs() <= 3.0
                    && (bounds.height() - to.height()).abs() <= 3.0,
                "the {name} shade covers the whole pane: {bounds:?} vs {to:?}"
            );
            let root = std::env::var_os("AMONG_CHECK_ROOT")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(std::env::temp_dir);
            let screenshot = root.join(format!("drop-indication-{name}.png"));
            // Let the new shade class reach the frame before capturing it;
            // otherwise the image still shows the previous half.
            std::thread::sleep(Duration::from_millis(200));
            pump();
            let status = std::process::Command::new("import")
                .args(["-window", &id])
                .arg(&screenshot)
                .status()
                .unwrap();
            assert!(
                status.success(),
                "the {name} indication screenshot was captured"
            );
            println!(
                "PASS {name} indication screenshot: {}",
                screenshot.display()
            );
        }

        xdo(&["mouseup", "1"]);
        pump();
        assert!(
            ctx.state
                .borrow()
                .pane(target)
                .and_then(|pane| pane.drop_indication())
                .is_none(),
            "the indication clears after the drag"
        );
        assert!(!shade.is_visible(), "the shade is hidden after the drag");
        println!("PASS the drop indication covers all four halves above the terminal and clears on release");
    }
}
