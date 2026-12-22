//! `AppShell`: the window root view (spec 30 §1). Owns the engine list store, the active
//! `EngineStore`, the navigator history, the current page, focus regions, and the global
//! actions (KBD-017…029).

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;

use dk_core::{EngineError, EngineId, EngineState};
use dk_hub::{ALREADY_APPLYING, ApplyOutcome, OfferStage, ThemeMode, UpdateStatus};
use gpui_kit::component::badge::Badge;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::command::CommandState;
use gpui_kit::component::separator::Separator;
use gpui_kit::component::sidebar::Sidebar;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::status_bar::StatusBar;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme, Icon, IconName, Sizable, Theme, TitleBar, WindowExt, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyView, App, AppContext, ClipboardItem, Context, Entity, FocusHandle, Focusable, IntoElement,
    MouseButton, NavigationDirection, Render, SharedString, Subscription, Task, Window, div, px,
};

use super::engine_views;
use super::menus;
use super::regions::{Region, RegionSlot, Regions};
use super::shortcuts::ShortcutList;
use super::sidebar_nav::{EngineCard, NavItem, NavMenu};
use super::switcher::{Choice, EngineSwitcher as SwitcherView, SwitcherEvent, kind_icon};
use super::{ShellState, palette, update_button};
use crate::actions::*;
use crate::commands::CommandContext;
use crate::keymap::ctx;
use crate::nav::{History, Page, Route, SettingsSection};
use crate::pages;
use crate::pages::containers::ContainersPage;
use crate::state::{
    AppState, Collection, EngineListEvent, EngineListStore, EngineStore, EngineStoreEvent,
    ManualCheck, SetupStore, UpdateStore,
};
use crate::strings as s;
use crate::theme;
use crate::ui::dispatch;
use crate::ui::menu::TrackBounds as _;
use crate::ui::menu::{KeyMenu, MenuAnchor};
use crate::ui::notify;
use crate::ui::page::PageView;
use crate::ui::setup_dialog::{SetupDialog, SetupDialogEvent};
use crate::ui::status_chip::{engine_dot_color, engine_state_label};
use crate::ui::toast::{self, Toast, ToastAction, ToastHost};

/// The mounted page.
pub enum ShellPage {
    Containers(Entity<ContainersPage>),
    ContainerDetail(Entity<pages::container_detail::ContainerDetailPage>),
    Settings(Entity<pages::settings::SettingsPage>),
    Placeholder(Entity<pages::placeholder::PlaceholderPage>),
    /// M6 pages (Images, Volumes, Networks and their details).
    Dyn(crate::ui::page::DynPage),
    /// Nothing to show (no engine / disconnected): the shell renders a state screen.
    None,
}

impl ShellPage {
    fn view(&self) -> Option<AnyView> {
        match self {
            ShellPage::Containers(e) => Some(e.clone().into()),
            ShellPage::ContainerDetail(e) => Some(e.clone().into()),
            ShellPage::Settings(e) => Some(e.clone().into()),
            ShellPage::Placeholder(e) => Some(e.clone().into()),
            ShellPage::Dyn(p) => Some(p.view()),
            ShellPage::None => None,
        }
    }

    pub fn primary_focus(&self, cx: &App) -> Option<FocusHandle> {
        match self {
            ShellPage::Containers(e) => Some(e.read(cx).primary_focus(cx)),
            ShellPage::ContainerDetail(e) => Some(e.read(cx).primary_focus(cx)),
            ShellPage::Settings(e) => Some(e.read(cx).primary_focus(cx)),
            ShellPage::Placeholder(e) => Some(e.read(cx).primary_focus(cx)),
            ShellPage::Dyn(p) => Some(p.primary_focus(cx)),
            ShellPage::None => None,
        }
    }

    /// The `EngineStore` a list page was built on.
    fn store_id(&self, cx: &App) -> Option<gpui_kit::EntityId> {
        match self {
            ShellPage::Containers(e) => Some(e.read(cx).store_entity().entity_id()),
            ShellPage::Dyn(p) => p.store_id(),
            _ => None,
        }
    }

    /// A list page leaving the screen (SHL-014).
    fn suspend(&self, cx: &mut App) {
        match self {
            ShellPage::Containers(e) => e.update(cx, |p, cx| p.suspend(cx)),
            ShellPage::Dyn(p) => p.suspend(cx),
            _ => {}
        }
    }

    /// A parked list page shown again (SHL-014).
    fn resume(&self, cx: &mut App) {
        match self {
            ShellPage::Containers(e) => e.update(cx, |p, cx| p.resume(cx)),
            ShellPage::Dyn(p) => p.resume(cx),
            _ => {}
        }
    }
}

/// One sidebar entry: the main pages, or on Settings routes *Back* plus the sections
/// (SET-080); always last, the engine card in the footer (ENG-165).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarEntry {
    Page(Page),
    Back(Route),
    Section(SettingsSection),
    Engine,
}

/// Which overlay is open (for the Escape chain, KBD-006).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overlay {
    None,
    Switcher,
    Palette,
    Shortcuts,
}

pub struct AppShell {
    engines: Entity<EngineListStore>,
    store: Option<Entity<EngineStore>>,
    history: History,
    /// The last non-Settings route: where Settings' *Back* item returns (SET-080).
    app_route: Route,
    page: ShellPage,
    /// Which list page `page` is, if it is one (SHL-014).
    page_list: Option<Page>,
    /// List pages that left the screen, kept with their view state (SHL-014).
    parked: HashMap<Page, ShellPage>,
    sidebar_collapsed: bool,
    regions: Regions,
    root_focus: FocusHandle,
    title_focus: FocusHandle,
    sidebar_focus: FocusHandle,
    content_focus: FocusHandle,
    /// Focus target of the stopped-engine page's start button (ENG-141).
    start_focus: FocusHandle,
    /// The prompt of the engine whose start is in flight, so the page stays up as *Starting…*.
    starting: Option<(EngineId, dk_core::StartPrompt)>,
    /// The last engine the user started, kept until it connects: a failed start offers *Start*
    /// again (ENG-147).
    last_start: Option<(EngineId, dk_core::StartPrompt)>,
    /// Setup offers (ENG-150); fetched when the landing page or palette needs them.
    setup: Entity<SetupStore>,
    /// The open *Set up* dialog (one at a time, ENG-154).
    setup_dialog: Option<(Entity<SetupDialog>, Subscription)>,
    /// The first-run / no-engine page was on screen at the last check (initial focus, ENG-159).
    landing_was_shown: bool,
    status_focus: FocusHandle,
    /// The title bar's *Refresh* button: the title region's default without an update offer.
    refresh_focus: FocusHandle,
    overflow_focus: FocusHandle,
    /// The title-bar update button's focus handle (UPD-015); owned here so focus can return to
    /// `title_focus` when the button disappears.
    update_focus: FocusHandle,
    /// Painted bounds of the title-bar overflow button (its menu opens below it).
    overflow_bounds: gpui_kit::Bounds<gpui_kit::Pixels>,
    /// Sidebar roving cursor (index into [`AppShell::sidebar_entries`]).
    sidebar_cursor: usize,
    switcher: Option<Entity<SwitcherView>>,
    palette: Option<Entity<CommandState>>,
    shortcuts: Option<Entity<ShortcutList>>,
    overflow_menu: Option<KeyMenu>,
    /// Invoker to restore after an overlay closes (KBD-007).
    restore_focus: Option<FocusHandle>,
    /// Focus the page's primary control after the next render (navigation, KBD-007).
    focus_page_pending: Rc<Cell<bool>>,
    /// Focus at the previous render (see `ensure_focus_rendered`).
    last_focus: Option<FocusHandle>,
    action_task: Option<Task<()>>,
    /// *Restart to update* (UPD-007); separate so a container action can't cancel the quit.
    update_task: Option<Task<()>>,
    store_subs: Vec<Subscription>,
    /// The window's toast stack (SHL-003), drawn over the content region.
    toasts: Entity<ToastHost>,
    _subs: Vec<Subscription>,
}

impl AppShell {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let hub = AppState::hub(cx);
        let engines = cx.new(|cx| EngineListStore::new(hub, cx));
        let setup = SetupStore::global(cx).expect("setup store installed");
        let ui = AppState::ui_state(cx);
        // SET-001: the configured start page decides where the app opens (`last_route` is
        // still recorded in state.json, spec 10 §6).
        let start = match AppState::config(cx).general.start_page {
            dk_hub::config::StartPage::Images => Route::Images,
            dk_hub::config::StartPage::Volumes => Route::Volumes,
            _ => Route::Containers,
        };
        let root_focus = cx.focus_handle();
        let title_focus = cx.focus_handle();
        let sidebar_focus = cx.focus_handle().tab_stop(true);
        let content_focus = cx.focus_handle();
        let start_focus = cx.focus_handle();
        let status_focus = cx.focus_handle().tab_stop(true);
        let refresh_focus = cx.focus_handle().tab_stop(true);
        let overflow_focus = cx.focus_handle().tab_stop(true);
        let update_focus = cx.focus_handle().tab_stop(true);
        let regions = Regions::new(vec![
            RegionSlot {
                region: Region::TitleBar,
                container: title_focus.clone(),
                default: refresh_focus.clone(),
                last: None,
            },
            RegionSlot {
                region: Region::Sidebar,
                container: sidebar_focus.clone(),
                default: sidebar_focus.clone(),
                last: None,
            },
            RegionSlot {
                region: Region::Content,
                container: content_focus.clone(),
                default: content_focus.clone(),
                last: None,
            },
            RegionSlot {
                region: Region::StatusBar,
                container: status_focus.clone(),
                default: status_focus.clone(),
                last: None,
            },
        ]);
        let subs = vec![
            cx.subscribe_in(&engines, window, Self::on_engine_list_event),
            cx.observe_in(&engines, window, |this, _, window, cx| {
                this.sync_engine_state(window, cx);
                this.sync_landing(window, cx);
                cx.notify();
            }),
            cx.observe(&setup, |_, _, cx| cx.notify()),
            cx.observe_window_appearance(window, |_, window, cx| {
                let cfg = AppState::config(cx).general.clone();
                if cfg.theme == ThemeMode::System {
                    theme::apply(cfg.theme, cfg.ui_scale, Some(window), cx);
                }
            }),
            // M9: settings apply live (sidebar pages, Networks route).
            cx.observe_global_in::<AppState>(window, |this, window, cx| {
                this.on_config_changed(window, cx)
            }),
            cx.on_focus_in(&root_focus, window, |this, window, cx| {
                this.regions.remember(window, cx);
            }),
            // The focused element vanished (page swap, row removed): never leave focus nowhere
            // (KBD-007).
            cx.on_focus_lost(window, |this, window, cx| {
                if this.overlay() == Overlay::None && !window.has_active_dialog(cx) {
                    this.focus_page(window, cx);
                }
            }),
        ];
        let mut this = Self {
            engines,
            store: None,
            app_route: start.clone(),
            history: History::new(start),
            page: ShellPage::None,
            page_list: None,
            parked: HashMap::new(),
            sidebar_collapsed: ui.sidebar_collapsed,
            regions,
            root_focus,
            title_focus,
            sidebar_focus,
            content_focus,
            start_focus,
            starting: None,
            last_start: None,
            setup,
            setup_dialog: None,
            landing_was_shown: false,
            status_focus,
            refresh_focus,
            overflow_focus,
            update_focus,
            overflow_bounds: Default::default(),
            sidebar_cursor: 0,
            switcher: None,
            palette: None,
            shortcuts: None,
            overflow_menu: None,
            restore_focus: None,
            focus_page_pending: Rc::new(Cell::new(true)),
            last_focus: None,
            action_task: None,
            update_task: None,
            store_subs: Vec::new(),
            toasts: toast::install(cx),
            _subs: subs,
        };
        if let Some(updates) = UpdateStore::global(cx) {
            this._subs
                .push(cx.observe_in(&updates, window, Self::on_update_status));
        }
        // UPD-008: first launch after an update.
        if AppState::hub(cx).take_previous_version().is_some() {
            window.defer(cx, |_, cx| {
                let version = dk_hub::app_version();
                let url = s::release_notes_url(version);
                let note = Toast::info(s::upd_updated(version)).action(
                    ToastAction::new("upd-whats-new", s::UPD_WHATS_NEW, move |_, cx| {
                        cx.open_url(&url)
                    })
                    .ghost(),
                );
                toast::push(note, cx);
            });
        }
        let active = this.engines.read(cx).active_id().cloned();
        this.set_engine(active, window, cx);
        this
    }

    // ── updates (UPD-007, UPD-008, KBD-076) ────────────────────────────────────────────

    /// The store changed: once per version, announce an actionable offer (UPD-008); the title
    /// bar and the status bar re-render from the new snapshot (UPD-015).
    fn on_update_status(
        &mut self,
        updates: Entity<UpdateStore>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let notice = updates
            .read(cx)
            .actionable_offer()
            .and_then(update_button::notice_for);
        // `mark_update_notified` answers `true` once per version and persists the answer (only this
        // one UI thread calls it): a restart, an offline start or a restored offer of an announced
        // version gets the button and no second toast.
        if let Some(notice) = notice
            && AppState::hub(cx).mark_update_notified(&notice.version)
        {
            update_button::push_notice(&notice, &self.root_focus, window, cx);
        }
        // The button vanished under focus (applied, withdrawn, expired): back to the title bar.
        if self.update_focus.contains_focused(window, cx) && self.update_button(cx).is_none() {
            window.focus(&self.title_focus, cx);
        }
        cx.notify();
    }

    fn on_check_for_updates(
        &mut self,
        _: &CheckForUpdates,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(updates) = UpdateStore::global(cx) {
            updates.update(cx, |u, cx| u.check_now(cx));
        }
    }

    /// *Restart to update* (UPD-007, UPD-011, KBD-076): a *Ready* offer starts the install, an
    /// *Installed, restart* one only retries starting the new process. A second request while
    /// one runs, here or in the hub, is ignored silently.
    fn on_restart_to_update(
        &mut self,
        _: &RestartToUpdate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(updates) = UpdateStore::global(cx) else {
            return;
        };
        let (restartable, applying) = {
            let store = updates.read(cx);
            (
                store.restartable_version().is_some(),
                store
                    .actionable_offer()
                    .is_some_and(|o| o.stage == OfferStage::Applying),
            )
        };
        if self.update_task.is_some() || applying {
            return;
        }
        if !restartable {
            notify::info(window, cx, s::UPD_NOTHING_READY);
            return;
        }
        let call = updates.read(cx).apply();
        self.update_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = call.await;
            // A failed update means the shell is gone: treat it as a cancel.
            this.update_in(cx, |this, window, cx| {
                // Free the slot first: after a failure the user can retry.
                this.update_task = None;
                match result {
                    // The installer waits for us to exit (AppMutex), then relaunches
                    // Dockering; on Linux the new process was started.
                    Ok(ApplyOutcome::Restarting) => {
                        crate::app::save_window_bounds(window, cx);
                        cx.quit();
                    }
                    // Installed, but the new process didn't start: the app keeps running.
                    Ok(ApplyOutcome::InstalledRestartManually) => {
                        notify::info(window, cx, s::UPD_INSTALLED_RESTART_MANUALLY);
                    }
                    // A second click while one runs is ignored silently (UPD-011).
                    Err(EngineError::Protocol(m)) if m == ALREADY_APPLYING => {}
                    Err(e) => notify::engine_error(window, cx, s::UPD_APPLY_FAILED, &e),
                }
                cx.notify();
            })
            .ok();
        }));
        // The button turns busy at once, before the hub's snapshot says *Applying* (SHL-001).
        cx.notify();
    }

    fn on_view_release_notes(
        &mut self,
        _: &ViewReleaseNotes,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let url = UpdateStore::global(cx)
            .and_then(|u| u.read(cx).notes_url().map(str::to_owned))
            .unwrap_or_else(|| s::release_notes_url(dk_hub::app_version()));
        cx.open_url(&url);
    }

    /// The title-bar update button for the retained offer, if there is one to show (UPD-015).
    pub(crate) fn update_button(&self, cx: &App) -> Option<update_button::ButtonSpec> {
        let store = UpdateStore::global(cx)?;
        let store = store.read(cx);
        update_button::button_for(store.actionable_offer()?, self.update_task.is_some())
    }

    /// Right-hand status-bar item (UPD-008): only the transient items, a download's progress
    /// and, during a manual check, *Checking…* or its error. The offer's own sign is the
    /// title-bar button (UPD-015). No focus ring (KBD-003).
    fn render_update_item(&self, cx: &App) -> Option<gpui_kit::AnyElement> {
        let store = UpdateStore::global(cx)?;
        let store = store.read(cx);
        let manual_running = matches!(store.manual(), Some(ManualCheck::Running));
        if let UpdateStatus::Downloading { done, total, .. } = store.status() {
            let percent = if *total == 0 { 0 } else { done * 100 / total };
            return Some(
                h_flex()
                    .gap_1()
                    .items_center()
                    .child(Spinner::new().xsmall())
                    .child(div().text_xs().child(s::upd_downloading(percent)))
                    .into_any_element(),
            );
        }
        // The retained offer is not shown here: its sign is the title-bar button (UPD-015).
        Some(match store.status() {
            UpdateStatus::Checking if manual_running => div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(s::UPD_CHECKING)
                .into_any_element(),
            UpdateStatus::Error { message } if store.manual().is_some() => {
                Button::new("status-update-error")
                    .xsmall()
                    .ghost()
                    .icon(IconName::TriangleAlert)
                    .label(s::UPD_CHECK_FAILED.trim_end_matches(':').to_owned())
                    .tooltip(message.clone())
                    .on_click(dispatch::on_click(
                        &self.status_focus,
                        Box::new(CheckForUpdates),
                    ))
                    .into_any_element()
            }
            _ => return None,
        })
    }

    // ── accessors (tests) ──────────────────────────────────────────────────────────────

    /// Whether the status bar currently shows an update item (UPD-008).
    pub fn has_update_item(&self, cx: &App) -> bool {
        self.render_update_item(cx).is_some()
    }

    /// The title region's focus handle (UPD-015: focus returns here when the update button
    /// disappears under it).
    pub fn title_focus(&self) -> &FocusHandle {
        &self.title_focus
    }
    /// The title-bar update button's focus handle (UPD-015).
    pub fn update_focus(&self) -> &FocusHandle {
        &self.update_focus
    }
    /// The title-bar *Refresh* button's focus handle (KBD-005).
    pub fn refresh_focus(&self) -> &FocusHandle {
        &self.refresh_focus
    }
    pub fn status_focus(&self) -> &FocusHandle {
        &self.status_focus
    }

    pub fn route(&self) -> &Route {
        self.history.current()
    }
    pub fn store(&self) -> Option<&Entity<EngineStore>> {
        self.store.as_ref()
    }
    pub fn engines(&self) -> &Entity<EngineListStore> {
        &self.engines
    }
    pub fn page(&self) -> &ShellPage {
        &self.page
    }
    pub fn containers_page(&self) -> Option<&Entity<ContainersPage>> {
        match &self.page {
            ShellPage::Containers(p) => Some(p),
            _ => None,
        }
    }
    /// How many list pages are parked (SHL-014, tests).
    pub fn parked_pages(&self) -> usize {
        self.parked.len()
    }
    pub fn overlay(&self) -> Overlay {
        if self.switcher.is_some() {
            Overlay::Switcher
        } else if self.palette.is_some() {
            Overlay::Palette
        } else if self.shortcuts.is_some() {
            Overlay::Shortcuts
        } else {
            Overlay::None
        }
    }
    pub fn shortcuts(&self) -> Option<&Entity<ShortcutList>> {
        self.shortcuts.as_ref()
    }
    pub fn palette_state(&self) -> Option<&Entity<CommandState>> {
        self.palette.as_ref()
    }
    pub fn sidebar_collapsed(&self) -> bool {
        self.sidebar_collapsed
    }
    /// Pages listed in the sidebar (SET-001 hides Networks).
    pub fn sidebar_pages(&self, cx: &App) -> Vec<Page> {
        self.visible_pages(cx)
    }
    /// What the sidebar lists for the current route (SET-080), then the engine card (ENG-165).
    pub fn sidebar_entries(&self, cx: &App) -> Vec<SidebarEntry> {
        let mut entries: Vec<SidebarEntry> =
            if matches!(self.history.current(), Route::Settings { .. }) {
                std::iter::once(SidebarEntry::Back(self.app_route.clone()))
                    .chain(
                        SettingsSection::ALL
                            .iter()
                            .map(|s| SidebarEntry::Section(*s)),
                    )
                    .collect()
            } else {
                self.visible_pages(cx)
                    .into_iter()
                    .map(SidebarEntry::Page)
                    .collect()
            };
        entries.push(SidebarEntry::Engine);
        entries
    }
    pub fn sidebar_cursor(&self) -> usize {
        self.sidebar_cursor
    }
    pub fn start_focus(&self) -> &FocusHandle {
        &self.start_focus
    }
    pub fn sidebar_focus(&self) -> &FocusHandle {
        &self.sidebar_focus
    }
    pub fn region_container(&self, r: Region) -> Option<&FocusHandle> {
        self.regions.container(r)
    }
    pub fn current_region(&self, window: &Window, cx: &App) -> Option<Region> {
        self.regions.current(window, cx)
    }

    // ── engines ────────────────────────────────────────────────────────────────────────

    fn active_status(&self, cx: &App) -> Option<dk_core::EngineStatus> {
        self.engines.read(cx).active().cloned()
    }

    fn sync_engine_state(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = self.active_status(cx).map(|s| s.state);
        let was = cx
            .try_global::<ShellState>()
            .and_then(|s| s.engine_state.clone());
        if was != state {
            cx.set_global(ShellState {
                engine_state: state.clone(),
            });
            let connected = matches!(state, Some(EngineState::Connected | EngineState::Degraded));
            if !connected {
                // No stale ids after a disconnect, wherever the user is (SHL-013, SHL-014).
                self.parked.clear();
            }
            if let Some(store) = &self.store {
                store.update(cx, |s, cx| s.set_connected(connected, cx));
            }
            // Pages appear/disappear with connection state (SHL-013).
            if !matches!(state, Some(EngineState::Connecting)) {
                self.starting = None;
            }
            if state.as_ref().is_some_and(|s| s.is_usable()) {
                self.last_start = None;
            }
            let had_page = !matches!(self.page, ShellPage::None);
            self.mount_page(window, cx);
            if self.start_page_shown(cx) {
                let elsewhere = window.focused(cx).is_some_and(|f| {
                    !self.content_focus.contains(&f, window) && f != self.root_focus
                });
                if !elsewhere {
                    self.focus_page_pending.set(true);
                }
            }
            if !had_page && !matches!(self.page, ShellPage::None) {
                // The page just appeared (first connect, reconnect): give it focus unless the
                // user is elsewhere (KBD-007).
                let elsewhere = window.focused(cx).is_some_and(|f| {
                    !self.content_focus.contains(&f, window) && f != self.root_focus
                });
                if !elsewhere {
                    self.focus_page_pending.set(true);
                }
            }
        }
    }

    /// The first-run / no-engine page appearing takes initial focus unless the user is elsewhere
    /// (ENG-159).
    fn sync_landing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let shown = self.landing_shown(cx);
        if shown && !self.landing_was_shown {
            let elsewhere = window
                .focused(cx)
                .is_some_and(|f| !self.content_focus.contains(&f, window) && f != self.root_focus);
            if !elsewhere {
                self.focus_page_pending.set(true);
            }
        }
        self.landing_was_shown = shown;
    }

    /// The first-run or no-active-engine page is what the content region shows (ENG-158).
    fn landing_shown(&self, cx: &App) -> bool {
        let list = self.engines.read(cx);
        list.loaded()
            && list.active().is_none()
            && !matches!(self.history.current(), Route::Settings { .. })
    }

    /// The *Set up* dialog, while open (tests).
    pub fn setup_dialog(&self) -> Option<&Entity<SetupDialog>> {
        self.setup_dialog.as_ref().map(|(d, _)| d)
    }

    fn on_engine_list_event(
        &mut self,
        _: &Entity<EngineListStore>,
        event: &EngineListEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            EngineListEvent::ActiveChanged(id) => {
                let id = id.clone();
                self.set_engine(id, window, cx);
            }
            EngineListEvent::Reconnected(id) => {
                if let Some(store) = &self.store
                    && store.read(cx).engine_id() == id
                {
                    store.update(cx, |s, cx| s.reconnected(cx));
                }
            }
            EngineListEvent::CapabilitiesChanged(id) | EngineListEvent::InfoChanged(id) => {
                if let Some(store) = &self.store
                    && store.read(cx).engine_id() == id
                    && let Some(info) = self.engines.read(cx).get(id).and_then(|s| s.info.clone())
                {
                    store.update(cx, |s, cx| s.apply_info(info, cx));
                }
            }
        }
    }

    /// Engine switch (ENG-102, spec 10 §4.3): drop the old store (cancels its tasks), create
    /// a new one, keep list routes, map details to their parent list.
    fn set_engine(&mut self, id: Option<EngineId>, window: &mut Window, cx: &mut Context<Self>) {
        if self.store.as_ref().map(|s| s.read(cx).engine_id()) == id.as_ref() {
            return;
        }
        let had_engine = self.store.is_some();
        if self.last_start.as_ref().map(|(i, _)| i) != id.as_ref() {
            self.last_start = None;
        }
        self.store = None;
        self.store_subs.clear();
        // A list page belongs to its engine: none outlives a switch (SHL-014).
        self.parked.clear();
        self.page_list = None;
        if had_engine {
            self.history.engine_switched();
            self.app_route = self.app_route.for_engine_switch();
        }
        if let Some(id) = id {
            let hub = AppState::hub(cx);
            let interval = AppState::config(cx).containers.polling_interval_s;
            let store = cx.new(|cx| EngineStore::new(hub, id, interval, cx));
            self.store_subs = vec![
                cx.observe(&store, |_, _, cx| cx.notify()),
                cx.subscribe_in(&store, window, Self::on_store_event),
            ];
            self.store = Some(store);
        }
        cx.set_global(ShellState {
            engine_state: self.active_status(cx).map(|s| s.state),
        });
        // TRM-008: terminal sessions don't survive an engine switch.
        let keep = self.store.as_ref().map(|s| s.read(cx).engine_id().clone());
        crate::state::TerminalRegistry::close_other_engines(keep.as_ref(), cx);
        self.mount_page(window, cx);
        self.focus_page_pending.set(true);
        cx.notify();
    }

    fn on_switch_engine(&mut self, a: &SwitchEngine, window: &mut Window, cx: &mut Context<Self>) {
        let id = EngineId::new(a.id.to_string());
        self.close_overlays(window, cx);
        // Switch the window within one frame (ENG-102); data loads async.
        self.engines
            .update(cx, |e, cx| e.mark_switching(id.clone(), cx));
        let hub = AppState::hub(cx);
        let call = hub.set_active(&id);
        self.action_task = Some(cx.spawn_in(window, async move |_, cx| {
            if let Err(err) = call.await {
                cx.update(|window, cx| notify::engine_error(window, cx, s::SWITCH_ENGINE, &err))
                    .ok();
            }
        }));
    }

    fn hub_call(
        &mut self,
        title: &'static str,
        call: dk_hub::HubCall<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.action_task = Some(cx.spawn_in(window, async move |_, cx| {
            if let Err(err) = call.await {
                cx.update(|window, cx| notify::engine_error(window, cx, title, &err))
                    .ok();
            }
        }));
    }

    fn on_retry(&mut self, _: &RetryEngine, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.engines.read(cx).active_id().cloned() else {
            return;
        };
        let call = AppState::hub(cx).retry(&id);
        self.hub_call(s::RETRY, call, window, cx);
    }

    fn on_start_engine(&mut self, _: &StartEngine, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .engines
            .read(cx)
            .active()
            .is_some_and(|s| matches!(s.state, EngineState::Connecting))
        {
            return;
        }
        let Some(id) = self.engines.read(cx).active_id().cloned() else {
            return;
        };
        self.begin_start(id, window, cx);
    }

    /// ENG-158: a listed `Stopped` engine becomes the active one and is started, like
    /// `StartEngine` on its own page.
    fn on_start_listed(
        &mut self,
        a: &StartListedEngine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = EngineId::new(a.id.to_string());
        if self.starting.is_some() || self.engines.read(cx).get(&id).is_none() {
            return;
        }
        // The shell switches within one frame (ENG-102); the hub activates before it starts.
        self.engines
            .update(cx, |e, cx| e.mark_switching(id.clone(), cx));
        let activate = AppState::hub(cx).set_active(&id);
        let prompt = self.start_prompt_for(&id, cx);
        if let Some(p) = prompt {
            self.starting = Some((id.clone(), p.clone()));
            self.last_start = Some((id.clone(), p));
        }
        let call = AppState::hub(cx).start_engine(&id);
        self.action_task = Some(cx.spawn_in(window, async move |_, cx| {
            let result = match activate.await {
                Ok(()) => call.await,
                Err(e) => Err(e),
            };
            if let Err(err) = result {
                cx.update(|window, cx| {
                    notify::engine_error(window, cx, s::START_AND_CONNECT, &err)
                })
                .ok();
            }
        }));
        cx.notify();
    }

    /// The prompt to show while `id` starts: its own while `Stopped`, else the last one used.
    fn start_prompt_for(&self, id: &EngineId, cx: &App) -> Option<dk_core::StartPrompt> {
        self.engines
            .read(cx)
            .get(id)
            .and_then(|s| s.start_prompt.clone())
            .or_else(|| {
                self.last_start
                    .as_ref()
                    .filter(|(i, _)| i == id)
                    .map(|(_, p)| p.clone())
            })
    }

    fn begin_start(&mut self, id: EngineId, window: &mut Window, cx: &mut Context<Self>) {
        if self.starting.is_some() {
            return;
        }
        if let Some(p) = self.start_prompt_for(&id, cx) {
            self.starting = Some((id.clone(), p.clone()));
            self.last_start = Some((id.clone(), p));
        }
        let call = AppState::hub(cx).start_engine(&id);
        self.hub_call(s::START_AND_CONNECT, call, window, cx);
    }

    // ── set up (ENG-150…154, 162) ──────────────────────────────────────────────────────

    /// *Set up Docker in WSL…*: opens the consent dialog for the offer (the first one when
    /// none is named). Nothing starts before *Set up* inside it (ENG-151).
    fn on_set_up_engine(&mut self, a: &SetUpEngine, window: &mut Window, cx: &mut Context<Self>) {
        if self.setup_dialog.is_some() {
            return;
        }
        let Some(offer) = self.setup.read(cx).offer(&a.offer).cloned() else {
            return;
        };
        let dialog = SetupDialog::open(offer, window, cx);
        let sub = cx.subscribe_in(
            &dialog,
            window,
            |this, _, e: &SetupDialogEvent, window, cx| match e {
                SetupDialogEvent::Closed => {
                    this.setup_dialog = None;
                    // Focus returned to the invoker; if that vanished, to the page (KBD-002).
                    this.focus_page_pending.set(true);
                    window.refresh();
                    cx.notify();
                }
            },
        );
        self.setup_dialog = Some((dialog, sub));
    }

    fn on_set_active_default(
        &mut self,
        _: &SetActiveEngineDefault,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(status) = self.engines.read(cx).active().cloned() else {
            return;
        };
        if !crate::state::can_be_default(&status) {
            notify::info(
                window,
                cx,
                s::default_engine_unavailable(&status.config.name),
            );
            return;
        }
        AppState::pin_default(cx, &status);
        notify::success(window, cx, s::default_engine_set(&status.config.name));
    }

    fn on_rescan(&mut self, _: &Rescan, window: &mut Window, cx: &mut Context<Self>) {
        let call = AppState::hub(cx).rescan();
        let setup = self.setup.clone();
        self.action_task = Some(cx.spawn_in(window, async move |_, cx| {
            let result = call.await;
            cx.update(|window, cx| {
                if let Err(err) = result {
                    notify::engine_error(window, cx, s::RESCAN, &err);
                }
                setup.update(cx, |st, cx| st.refresh(cx));
            })
            .ok();
        }));
    }

    // ── navigation ─────────────────────────────────────────────────────────────────────

    /// Navigate to `route` (push). Focus moves to the new page's primary control (KBD-007).
    pub fn navigate(&mut self, route: Route, window: &mut Window, cx: &mut Context<Self>) {
        self.close_overlays(window, cx);
        if self.history.push(route) {
            self.after_route_change(window, cx);
        } else {
            self.focus_page(window, cx);
        }
    }

    fn after_route_change(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(state) = self.history.current().to_state() {
            AppState::update_ui_state(cx, move |s| s.last_route = Some(state));
        }
        self.mount_page(window, cx);
        self.focus_page_pending.set(true);
        cx.notify();
    }

    fn connected(&self, cx: &App) -> bool {
        self.active_status(cx).is_some_and(|s| s.state.is_usable())
    }

    /// (Re)creates the page view for the current route. A list page that leaves the screen is
    /// parked and comes back as it was left (SHL-014).
    fn mount_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let route = self.history.current().clone();
        let needs_engine = !matches!(route, Route::Settings { .. });
        if needs_engine {
            self.app_route = route.clone();
        }
        self.sidebar_cursor = self.active_entry(cx);
        if needs_engine && (self.store.is_none() || !self.connected(cx)) {
            // No stale ids after a disconnect (SHL-013): parked lists go too.
            self.parked.clear();
            self.page_list = None;
            self.page = ShellPage::None;
            return;
        }
        let store_id = self.store.as_ref().map(|s| s.entity_id());
        let target = route.list_page();
        let same_list =
            target.is_some() && self.page_list == target && self.page.store_id(cx) == store_id;
        if !same_list {
            if let Some(leaving) = self.page_list.take() {
                let page = std::mem::replace(&mut self.page, ShellPage::None);
                if page.store_id(cx) == store_id {
                    page.suspend(cx);
                    self.parked.insert(leaving, page);
                }
            }
            let restored = target
                .and_then(|p| self.parked.remove(&p))
                .filter(|page| page.store_id(cx) == store_id);
            match restored {
                Some(page) => {
                    page.resume(cx);
                    self.page = page;
                }
                None => self.page = self.build_page(&route, window, cx),
            }
            self.page_list = target.filter(|_| !matches!(self.page, ShellPage::None));
        }
        if let Some(h) = self.page.primary_focus(cx) {
            self.regions.set_default(Region::Content, h);
        }
    }

    /// The page for `route`, reusing the current page when it can take the route in place.
    fn build_page(&self, route: &Route, window: &mut Window, cx: &mut Context<Self>) -> ShellPage {
        // Keep the same page entity when the route didn't change kind (tab switches etc.).
        match (route, &self.page) {
            // Same store: keep the page (search, selection, scroll survive reconnects).
            (Route::Containers, ShellPage::Containers(p))
                if self
                    .store
                    .as_ref()
                    .is_some_and(|s| p.read(cx).store_entity().entity_id() == s.entity_id()) =>
            {
                ShellPage::Containers(p.clone())
            }
            (Route::Containers, _) => match &self.store {
                Some(store) => {
                    let store = store.clone();
                    ShellPage::Containers(cx.new(|cx| ContainersPage::new(store, window, cx)))
                }
                None => ShellPage::None,
            },
            // Same container on the same store: keep the page and its tab state, switch the
            // tab in place (CDT-002/081).
            (Route::ContainerDetail { id, tab }, ShellPage::ContainerDetail(p))
                if p.read(cx).container_id() == id
                    && p.read(cx).store_id() == self.store.as_ref().map(|s| s.entity_id()) =>
            {
                let tab = *tab;
                p.update(cx, |p, cx| p.set_tab(tab, window, cx));
                ShellPage::ContainerDetail(p.clone())
            }
            (Route::ContainerDetail { id, tab }, _) => ShellPage::ContainerDetail(
                pages::container_detail::new(id.clone(), *tab, self.store.clone(), window, cx),
            ),
            // M6: resource pages (keep the same entity when it accepts the route, e.g. a tab).
            (
                Route::Images
                | Route::Volumes
                | Route::Networks
                | Route::ImageDetail { .. }
                | Route::VolumeDetail { .. }
                | Route::NetworkDetail { .. },
                current,
            ) => match (&self.store, current) {
                (Some(store), current) => {
                    let keep = match current {
                        ShellPage::Dyn(p) if p.store_id() == Some(store.entity_id()) => {
                            p.accept_route(route, window, cx).then(|| p.clone())
                        }
                        _ => None,
                    };
                    ShellPage::Dyn(match keep {
                        Some(p) => p,
                        None => pages::mount_resource_page(route, store.clone(), window, cx),
                    })
                }
                (None, _) => ShellPage::None,
            },
            // M9: one Settings entity across sections (route = section; back/forward).
            (Route::Settings { section }, ShellPage::Settings(p)) => {
                let section = *section;
                p.update(cx, |p, cx| p.set_section(section, cx));
                ShellPage::Settings(p.clone())
            }
            (Route::Settings { section }, _) => ShellPage::Settings(pages::settings::new(
                *section,
                self.engines.clone(),
                window,
                cx,
            )),
        }
    }

    /// The sidebar entry of the current route.
    fn active_entry(&self, cx: &App) -> usize {
        let route = self.history.current();
        self.sidebar_entries(cx)
            .iter()
            .position(|e| match (e, route) {
                (SidebarEntry::Section(s), Route::Settings { section }) => s == section,
                (SidebarEntry::Page(p), r) => Some(*p) == r.page(),
                _ => false,
            })
            .unwrap_or(0)
    }

    /// Where focus goes after a navigation (KBD-007): the page's primary control, or on
    /// Settings the sidebar's section nav (SET-080, KBD-024).
    fn primary_focus(&self, cx: &App) -> Option<FocusHandle> {
        if matches!(self.history.current(), Route::Settings { .. }) {
            return Some(self.sidebar_focus.clone());
        }
        if matches!(self.page, ShellPage::None)
            && (self.start_page_shown(cx) || self.landing_shown(cx))
        {
            return Some(self.start_focus.clone());
        }
        self.page.primary_focus(cx)
    }

    fn start_page_shown(&self, cx: &App) -> bool {
        self.engines
            .read(cx)
            .active()
            .is_some_and(|s| matches!(s.state, EngineState::Stopped) && s.start_prompt.is_some())
    }

    fn on_store_event(
        &mut self,
        store: &Entity<EngineStore>,
        event: &EngineStoreEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let EngineStoreEvent::Changed(col) = event
            && self.page_list.map(page_collection) == Some(*col)
            && store.read(cx).count(*col).is_some()
            && self.overlay() == Overlay::None
            && !window.has_active_dialog(cx)
            && let Some(primary) = self.page.primary_focus(cx)
        {
            // While a list page showed its skeleton or error panel, focus either fell back to
            // `content_focus` or stayed on the unrendered `primary` handle. Once data arrives,
            // give focus to the table before `ensure_focus_rendered` can bounce it back to
            // `content_focus` (KBD-007). Never move focus off a real control (SHL-004).
            let stranded = window.focused(cx).is_some_and(|f| {
                f == self.content_focus || (f == primary && window.context_stack().is_empty())
            });
            if stranded {
                self.focus_page_pending.set(true);
            }
        }
        cx.notify();
    }

    fn focus_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.last_focus = None;
        match self.primary_focus(cx) {
            Some(h) => window.focus(&h, cx),
            None => window.focus(&self.content_focus, cx),
        }
    }

    /// After a render: if focus points at an element that isn't in the frame (e.g. the table
    /// was replaced by an error panel), move it to the content region so keys and actions
    /// still reach the shell and page (KBD-007: no focus loss).
    fn ensure_focus_rendered(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(f) = window.focused(cx) else {
            return;
        };
        // If focus fell back to `content_focus` while the page's primary control was absent
        // (skeleton / error panel) and that control is now in the frame, restore it (KBD-007).
        if f == self.content_focus
            && self.overlay() == Overlay::None
            && !window.has_active_dialog(cx)
            && let Some(primary) = self.primary_focus(cx)
            && self.content_focus.contains(&primary, window)
        {
            self.last_focus = Some(primary.clone());
            window.focus(&primary, cx);
            return;
        }
        // Only judge a handle that was already focused when the last frame was drawn; a
        // handle focused since then (a popup or input opening) has no node yet.
        let seen = self.last_focus.replace(f.clone());
        if seen.as_ref() != Some(&f) {
            return;
        }
        // `context_stack` is empty only when the focused handle has no node in the rendered
        // frame (deferred popups and dialogs still have one).
        if window.context_stack().is_empty()
            && self.overlay() == Overlay::None
            && !window.has_active_dialog(cx)
            && self.root_focus.contains(&self.content_focus, window)
            && !self.root_focus.contains(&f, window)
        {
            window.focus(&self.content_focus, cx);
        }
    }

    fn go(&mut self, route: Route, window: &mut Window, cx: &mut Context<Self>) {
        self.navigate(route, window, cx);
    }

    /// Replaces the current route without a history entry (detail tabs, M6).
    pub fn replace_route(&mut self, route: Route, window: &mut Window, cx: &mut Context<Self>) {
        if *self.history.current() == route {
            return;
        }
        self.history.replace(route);
        self.mount_page(window, cx);
        cx.notify();
    }

    fn on_navigate(&mut self, a: &Navigate, window: &mut Window, cx: &mut Context<Self>) {
        self.navigate(a.route.clone(), window, cx);
    }

    fn on_back(&mut self, _: &Back, window: &mut Window, cx: &mut Context<Self>) {
        if self.history.back() {
            self.after_route_change(window, cx);
        }
    }

    fn on_forward(&mut self, _: &Forward, window: &mut Window, cx: &mut Context<Self>) {
        if self.history.forward() {
            self.after_route_change(window, cx);
        }
    }

    fn visible_pages(&self, cx: &App) -> Vec<Page> {
        let show_networks = AppState::config(cx).general.show_networks_page;
        Page::ALL
            .iter()
            .copied()
            .filter(|p| *p != Page::Networks || show_networks)
            .collect()
    }

    // ── global actions ─────────────────────────────────────────────────────────────────

    fn on_toggle_sidebar(&mut self, _: &ToggleSidebar, _: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_collapsed = !self.sidebar_collapsed;
        let v = self.sidebar_collapsed;
        AppState::update_ui_state(cx, move |s| s.sidebar_collapsed = v);
        cx.notify();
    }

    fn on_toggle_theme(&mut self, _: &ToggleTheme, window: &mut Window, cx: &mut Context<Self>) {
        let mode = theme::toggled(cx.theme().is_dark());
        let scale = AppState::config(cx).general.ui_scale;
        AppState::update_config(cx, |c| c.general.theme = mode);
        theme::apply(mode, scale, Some(window), cx);
    }

    fn set_zoom(&mut self, scale: f32, window: &mut Window, cx: &mut Context<Self>) {
        let scale = theme::clamp_scale(scale);
        let mode = AppState::config(cx).general.theme;
        AppState::update_config(cx, |c| c.general.ui_scale = scale);
        theme::apply(mode, scale, Some(window), cx);
    }

    fn on_zoom_in(&mut self, _: &ZoomIn, window: &mut Window, cx: &mut Context<Self>) {
        let s = theme::step_scale(AppState::config(cx).general.ui_scale, theme::SCALE_STEP);
        self.set_zoom(s, window, cx);
    }
    fn on_zoom_out(&mut self, _: &ZoomOut, window: &mut Window, cx: &mut Context<Self>) {
        let s = theme::step_scale(AppState::config(cx).general.ui_scale, -theme::SCALE_STEP);
        self.set_zoom(s, window, cx);
    }
    fn on_zoom_reset(&mut self, _: &ZoomReset, window: &mut Window, cx: &mut Context<Self>) {
        self.set_zoom(1.0, window, cx);
    }

    fn on_refresh(&mut self, _: &Refresh, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(store) = &self.store {
            store.update(cx, |s, cx| {
                s.refresh_all(cx);
                s.fetch_info(cx);
            });
        }
    }

    fn on_focus_search(&mut self, _: &FocusSearch, window: &mut Window, cx: &mut Context<Self>) {
        match &self.page {
            ShellPage::Containers(p) => p.update(cx, |p, cx| p.focus_search(window, cx)),
            ShellPage::Dyn(p) => p.focus_search(window, cx),
            ShellPage::Settings(p) => p.update(cx, |p, cx| p.focus_search(window, cx)),
            ShellPage::ContainerDetail(p) => p.update(cx, |p, cx| p.focus_search(window, cx)),
            _ => self.focus_page(window, cx),
        }
    }

    fn on_next_region(&mut self, _: &NextRegion, window: &mut Window, cx: &mut Context<Self>) {
        self.regions.cycle(true, window, cx);
        cx.notify();
    }

    fn on_prev_region(&mut self, _: &PrevRegion, window: &mut Window, cx: &mut Context<Self>) {
        self.regions.cycle(false, window, cx);
        cx.notify();
    }

    fn on_focus_notifications(
        &mut self,
        _: &FocusNotifications,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // KBD-074: focus the toast stack (its action buttons are Tab-reachable).
        self.toasts
            .update(cx, |toasts, cx| toasts.focus_newest(window, cx));
    }

    fn on_quit(&mut self, _: &Quit, _: &mut Window, cx: &mut Context<Self>) {
        cx.quit();
    }

    fn on_close_window(&mut self, _: &CloseWindow, window: &mut Window, _: &mut Context<Self>) {
        window.remove_window();
    }

    fn on_minimize(&mut self, _: &Minimize, window: &mut Window, _: &mut Context<Self>) {
        window.minimize_window();
    }

    fn on_zoom_window(&mut self, _: &ZoomWindow, window: &mut Window, _: &mut Context<Self>) {
        window.zoom_window();
    }

    fn on_hide(&mut self, _: &Hide, _: &mut Window, cx: &mut Context<Self>) {
        cx.hide();
    }

    fn on_hide_others(&mut self, _: &HideOthers, _: &mut Window, cx: &mut Context<Self>) {
        cx.hide_other_apps();
    }

    fn on_about(&mut self, _: &About, window: &mut Window, cx: &mut Context<Self>) {
        notify::info(
            window,
            cx,
            format!("{} {}", s::APP_NAME, dk_hub::app_version()),
        );
    }

    fn on_open_logs(&mut self, _: &OpenLogsFolder, _: &mut Window, cx: &mut Context<Self>) {
        let dir = AppState::hub(cx).paths().log_dir.clone();
        cx.open_with_system(&dir);
    }

    // ── M9: Settings commands (SET-060, ENG-105, REL-002) ─────────────────────────────

    /// *Add engine…* from anywhere (first-run screen ENG-111, palette, Settings › Engines):
    /// show Settings › Engines, then open the dialog. Focus returns to the Engines section's
    /// *Add engine…* button when it closes (KBD-071).
    fn on_add_engine(
        &mut self,
        _: &crate::actions::settings::AddEngine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = Route::Settings {
            section: SettingsSection::Engines,
        };
        if *self.history.current() != target {
            self.go(target, window, cx);
        }
        self.focus_page_pending.set(false);
        if let ShellPage::Settings(p) = &self.page {
            p.update(cx, |p, cx| p.open_add_engine(window, cx));
        }
    }

    fn on_copy_diagnostics(
        &mut self,
        _: &crate::actions::settings::CopyDiagnostics,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        pages::settings::copy_diagnostics(window, cx);
    }

    fn on_view_licenses(
        &mut self,
        _: &crate::actions::settings::ViewLicenses,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        pages::settings::view_licenses(window, cx);
    }

    /// Settings changed (SET-001…060 apply live): sidebar pages, start page; the containers
    /// page re-reads its defaults on its own.
    fn on_config_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let config = AppState::config(cx);
        let show_networks = config.general.show_networks_page;
        let polling = config.containers.polling_interval_s;
        if !show_networks && self.history.current().page() == Some(Page::Networks) {
            self.go(Route::Containers, window, cx);
        }
        if !show_networks && self.app_route.page() == Some(Page::Networks) {
            self.app_route = Route::Containers;
        }
        if let Some(store) = &self.store {
            store.update(cx, |s, cx| s.set_polling_interval(polling, cx));
        }
        let n = self.sidebar_entries(cx).len();
        self.sidebar_cursor = self.sidebar_cursor.min(n.saturating_sub(1));
        cx.notify();
    }

    fn on_manage_engines(
        &mut self,
        _: &ManageEngines,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.go(
            Route::Settings {
                section: SettingsSection::Engines,
            },
            window,
            cx,
        );
    }

    fn on_copy_text(&mut self, a: &CopyText, window: &mut Window, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(a.text.to_string()));
        notify::info(window, cx, s::COPIED);
    }

    fn on_open_url(&mut self, a: &OpenUrl, _: &mut Window, cx: &mut Context<Self>) {
        cx.open_url(&a.url);
    }

    // ── sidebar ────────────────────────────────────────────────────────────────────────

    /// Moves the roving cursor. On Settings, landing on a section shows it in place (like
    /// tabs: no history entry, SET-080); the main pages wait for `Enter`.
    fn sidebar_set_cursor(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let entries = self.sidebar_entries(cx);
        let Some(last) = entries.len().checked_sub(1) else {
            return;
        };
        self.sidebar_cursor = ix.min(last);
        if let SidebarEntry::Section(section) = entries[self.sidebar_cursor] {
            self.replace_route(Route::Settings { section }, window, cx);
        }
        cx.notify();
    }

    fn sidebar_move(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let ix = (self.sidebar_cursor as isize + delta).max(0) as usize;
        self.sidebar_set_cursor(ix, window, cx);
    }

    fn on_sidebar_prev(
        &mut self,
        _: &crate::actions::sidebar::Prev,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sidebar_move(-1, window, cx);
    }
    fn on_sidebar_next(
        &mut self,
        _: &crate::actions::sidebar::Next,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sidebar_move(1, window, cx);
    }
    fn on_sidebar_first(
        &mut self,
        _: &crate::actions::sidebar::First,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sidebar_set_cursor(0, window, cx);
    }
    fn on_sidebar_last(
        &mut self,
        _: &crate::actions::sidebar::Last,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sidebar_set_cursor(usize::MAX, window, cx);
    }
    /// `Enter` / `Space`: open the page, go *Back*, step into the section's first control, or
    /// open the engine switcher (KBD-021).
    fn on_sidebar_activate(
        &mut self,
        _: &crate::actions::sidebar::Activate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.sidebar_entries(cx).get(self.sidebar_cursor).cloned() {
            Some(SidebarEntry::Page(p)) => self.go(p.route(), window, cx),
            Some(SidebarEntry::Back(route)) => self.go(route, window, cx),
            Some(SidebarEntry::Section(section)) => {
                self.replace_route(Route::Settings { section }, window, cx);
                // The content column follows the sidebar in the Tab order.
                window.focus_next(cx);
            }
            Some(SidebarEntry::Engine) => window.dispatch_action(Box::new(EngineSwitcher), cx),
            None => {}
        }
    }

    // ── overlays ───────────────────────────────────────────────────────────────────────

    fn remember_invoker(&mut self, window: &Window, cx: &App) {
        if self.overlay() == Overlay::None {
            self.restore_focus = window.focused(cx);
        }
    }

    fn restore_invoker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.restore_focus.take() {
            Some(h) => window.focus(&h, cx),
            None => self.focus_page(window, cx),
        }
    }

    pub fn close_overlays(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let had = self.overlay() != Overlay::None;
        if had && window.has_active_dialog(cx) {
            window.close_dialog(cx);
        }
        self.switcher = None;
        self.palette = None;
        self.shortcuts = None;
        if had {
            self.restore_invoker(window, cx);
        }
        cx.notify();
        had
    }

    fn on_engine_switcher(
        &mut self,
        _: &EngineSwitcher,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.switcher.is_some() {
            self.close_overlays(window, cx);
            return;
        }
        self.close_overlays(window, cx);
        self.remember_invoker(window, cx);
        let list = self.engines.clone();
        let view = cx.new(|cx| SwitcherView::new(list, window, cx));
        let sub = cx.subscribe_in(
            &view,
            window,
            |this, _, e: &SwitcherEvent, window, cx| match e {
                SwitcherEvent::Chosen(Choice::Switch(id)) => {
                    let id = id.clone();
                    this.on_switch_engine(&SwitchEngine { id }, window, cx)
                }
                SwitcherEvent::Chosen(Choice::StartAndConnect(id)) => {
                    let id = EngineId::new(id.to_string());
                    this.close_overlays(window, cx);
                    let hub = AppState::hub(cx);
                    let call = hub.start_engine(&id);
                    this.hub_call(s::START_AND_CONNECT, call, window, cx);
                }
                SwitcherEvent::Chosen(Choice::None) => {}
                SwitcherEvent::Dismissed => {
                    this.close_overlays(window, cx);
                }
            },
        );
        self.store_subs.push(sub);
        view.update(cx, |v, cx| v.focus_filter(window, cx));
        self.switcher = Some(view);
        cx.notify();
    }

    fn on_command_palette(
        &mut self,
        _: &CommandPalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.palette.is_some() {
            self.close_overlays(window, cx);
            return;
        }
        self.close_overlays(window, cx);
        self.remember_invoker(window, cx);
        self.setup.update(cx, |s, cx| s.ensure(cx));
        let state = cx.new(|cx| CommandState::new(window, cx));
        state.update(cx, |s, cx| s.focus(window, cx));
        self.palette = Some(state);
        cx.notify();
    }

    fn on_shortcuts(&mut self, _: &ShortcutReference, window: &mut Window, cx: &mut Context<Self>) {
        if self.shortcuts.is_some() {
            self.close_overlays(window, cx);
            return;
        }
        self.close_overlays(window, cx);
        self.remember_invoker(window, cx);
        let list = cx.new(|cx| ShortcutList::new(window, cx));
        list.update(cx, |l, cx| l.focus_filter(window, cx));
        self.shortcuts = Some(list);
        cx.notify();
    }

    fn on_run_command(
        &mut self,
        a: &palette::RunCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_overlays(window, cx);
        let action = a.action.0.boxed_clone();
        // Dispatch from the restored focus on the next effect cycle (window.dispatch_action
        // defers and resolves the focused element then).
        window.dispatch_action(action, cx);
    }

    fn on_palette_dismiss(
        &mut self,
        _: &crate::actions::palette::Dismiss,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_overlays(window, cx);
    }

    fn on_focus_menu_bar(&mut self, _: &FocusMenuBar, window: &mut Window, cx: &mut Context<Self>) {
        if cfg!(target_os = "macos") {
            return;
        }
        if self.overflow_focus.is_focused(window) {
            self.open_overflow(window, cx);
        } else {
            window.focus(&self.overflow_focus, cx);
        }
    }

    fn open_overflow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let restore = self.overflow_focus.clone();
        let fallback = gpui_kit::point(window.viewport_size().width - px(260.), px(36.));
        let pos = MenuAnchor::below_or(self.overflow_bounds, fallback);
        self.overflow_menu = Some(KeyMenu::open(
            pos,
            restore,
            window,
            cx,
            |menu, _, _| menus::overflow_menu(menu),
            |this: &mut Self, _| this.overflow_menu = None,
        ));
        cx.notify();
    }

    /// The Escape chain (KBD-006): popup/menu → dialog → (search clear, handled by the input)
    /// → multi-selection (handled by the list) → return focus to the page's primary list.
    fn on_escape_root(
        &mut self,
        _: &gpui_kit::base::actions::Cancel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.overflow_menu.take().is_some() {
            cx.notify();
            return;
        }
        if self.close_overlays(window, cx) {
            return;
        }
        // Clear a focused, non-empty page search.
        if let ShellPage::Containers(p) = &self.page {
            let cleared = p.update(cx, |p, cx| p.clear_search_if_focused(window, cx));
            if cleared {
                return;
            }
        }
        if let ShellPage::Dyn(p) = &self.page
            && p.clear_search_if_focused(window, cx)
        {
            return;
        }
        if let ShellPage::ContainerDetail(p) = &self.page
            && p.update(cx, |p, cx| p.clear_search_if_focused(window, cx))
        {
            return;
        }
        // Return focus to the primary list if focus is elsewhere in content.
        if let Some(h) = self.primary_focus(cx)
            && !h.is_focused(window)
        {
            window.focus(&h, cx);
        }
    }

    fn on_list_escape(&mut self, _: &list::Escape, window: &mut Window, cx: &mut Context<Self>) {
        // Reaches the shell only when the list had no selection to clear.
        self.on_escape_root(&gpui_kit::base::actions::Cancel, window, cx);
    }

    // ── rendering ──────────────────────────────────────────────────────────────────────

    fn render_title_bar(&mut self, cx: &mut Context<Self>) -> gpui_kit::AnyElement {
        let update_button = self.update_button(cx);
        // KBD-005: the region's default is its first button.
        let first = if update_button.is_some() {
            self.update_focus.clone()
        } else {
            self.refresh_focus.clone()
        };
        self.regions.set_default(Region::TitleBar, first);
        // The GPUI Kit `TitleBar` marks the whole bar as a window drag area. On Windows a
        // drag area under the pointer answers `WM_NCHITTEST` with `HTCAPTION`, which turns
        // the click into a window drag and never reaches our controls. Every interactive
        // element in the bar therefore `occlude()`s the drag area beneath it; the empty
        // space between them still moves the window.
        TitleBar::new()
            .child(
                h_flex()
                    .id("title-region")
                    .track_focus(&self.title_focus)
                    .key_context(ctx::TOOLBAR)
                    .w_full()
                    .pr_2()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child(s::APP_NAME),
                    )
                    .child(div().flex_1())
                    .child(
                        h_flex()
                            .id("title-actions")
                            .debug_selector(|| "title-actions".into())
                            .occlude()
                            .gap_2()
                            .items_center()
                            // UPD-015: the first button of the group, left of *Refresh*, the same
                            // on every OS; present only while the retained offer says so.
                            .when_some(update_button, |this, spec| {
                                this.child(update_button::render_button(
                                    &spec,
                                    &self.update_focus,
                                    &self.title_focus,
                                    cx,
                                ))
                            })
                            .child({
                                let origin = self.title_focus.clone();
                                crate::ui::widgets::focus_wrap(
                                    "title-refresh-wrap",
                                    &self.refresh_focus,
                                    Button::new("title-refresh")
                                        .ghost()
                                        .small()
                                        .icon(IconName::RefreshCw)
                                        .debug_selector(|| "title-refresh".into())
                                        .tooltip_with_action(s::REFRESH, &Refresh, None)
                                        .on_click(dispatch::on_click(
                                            &self.title_focus,
                                            Box::new(Refresh),
                                        )),
                                    move |_, window, cx| {
                                        dispatch::dispatch_from(&origin, &Refresh, window, cx)
                                    },
                                    cx,
                                )
                            })
                            .child(
                                Button::new("title-theme")
                                    .ghost()
                                    .small()
                                    .icon(if cx.theme().is_dark() {
                                        IconName::Sun
                                    } else {
                                        IconName::Moon
                                    })
                                    .tooltip_with_action(s::TOGGLE_THEME, &ToggleTheme, None)
                                    .on_click(dispatch::on_click(
                                        &self.title_focus,
                                        Box::new(ToggleTheme),
                                    )),
                            )
                            .child(
                                Button::new("title-settings")
                                    .ghost()
                                    .small()
                                    .icon(IconName::Settings)
                                    .tooltip_with_action(s::OPEN_SETTINGS, &OpenSettings, None)
                                    .on_click(dispatch::on_click(
                                        &self.title_focus,
                                        Box::new(OpenSettings),
                                    )),
                            )
                            .when(!cfg!(target_os = "macos"), |this| {
                                // SHL-021: Alt focuses the overflow menu button on Windows/Linux.
                                this.child(
                                    crate::ui::widgets::focus_wrap(
                                        "title-overflow-wrap",
                                        &self.overflow_focus,
                                        Button::new("title-overflow")
                                            .ghost()
                                            .small()
                                            .icon(IconName::Menu)
                                            .tooltip(s::MORE_COMMANDS)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.open_overflow(window, cx)
                                            })),
                                        {
                                            let this = cx.entity().downgrade();
                                            move |_, window, cx| {
                                                this.update(cx, |s, cx| {
                                                    s.open_overflow(window, cx)
                                                })
                                                .ok();
                                            }
                                        },
                                        cx,
                                    )
                                    .on_bounds({
                                        let this = cx.entity().downgrade();
                                        move |b, _, cx| {
                                            this.update(cx, |s, _| s.overflow_bounds = b).ok();
                                        }
                                    }),
                                )
                            }),
                    ),
            )
            .into_any_element()
    }

    fn render_sidebar(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let route = self.history.current().clone();
        // The cursor item is tinted while the sidebar has keyboard focus. Keyboard only: a
        // click on a settings section focuses the sidebar (SET-080) without showing a cursor.
        let focused = self.sidebar_focus.is_focused(window) && window.last_input_was_keyboard();
        let cursor = self.sidebar_cursor;
        let counts = self.store.as_ref().map(|s| {
            let s = s.read(cx);
            [
                s.count(Collection::Containers),
                s.count(Collection::Images),
                s.count(Collection::Volumes),
                s.count(Collection::Networks),
            ]
        });
        let entries = self.sidebar_entries(cx);
        let engine_cursor = focused && entries.get(cursor) == Some(&SidebarEntry::Engine);
        let items: Vec<NavItem> = entries
            .into_iter()
            .enumerate()
            .filter_map(|(ix, entry)| {
                let cursor = focused && ix == cursor;
                Some(match entry {
                    SidebarEntry::Page(p) => {
                        let count = counts.and_then(|c| {
                            c[match p {
                                Page::Containers => 0,
                                Page::Images => 1,
                                Page::Volumes => 2,
                                Page::Networks => 3,
                            }]
                        });
                        let icon = match p {
                            Page::Containers => IconName::Inspector,
                            Page::Images => IconName::GalleryVerticalEnd,
                            Page::Volumes => IconName::HardDrive,
                            Page::Networks => IconName::Network,
                        };
                        NavItem {
                            label: p.label().into(),
                            route: p.route(),
                            icon: Icon::new(icon),
                            count,
                            active: Some(p) == route.page(),
                            cursor,
                        }
                    }
                    SidebarEntry::Back(target) => NavItem {
                        label: s::back_to(target.page().unwrap_or(Page::Containers).label()).into(),
                        route: target,
                        icon: Icon::new(IconName::ArrowLeft),
                        count: None,
                        active: false,
                        cursor,
                    },
                    SidebarEntry::Section(section) => NavItem {
                        label: section.label().into(),
                        route: Route::Settings { section },
                        icon: Icon::new(section.icon()),
                        count: None,
                        active: route == Route::Settings { section },
                        cursor,
                    },
                    SidebarEntry::Engine => return None,
                })
            })
            .collect();
        // Settings: *Back* on its own, then the sections under a heading.
        let menu = if matches!(route, Route::Settings { .. }) {
            let mut items = items;
            let sections = items.split_off(1);
            NavMenu::new(items).group(s::PAGE_SETTINGS, sections)
        } else {
            NavMenu::new(items)
        };
        let card = self.engine_card(engine_cursor, cx);
        div()
            .id("sidebar-region")
            .key_context(ctx::SIDEBAR)
            .track_focus(&self.sidebar_focus)
            .h_full()
            .on_action(cx.listener(Self::on_sidebar_prev))
            .on_action(cx.listener(Self::on_sidebar_next))
            .on_action(cx.listener(Self::on_sidebar_first))
            .on_action(cx.listener(Self::on_sidebar_last))
            .on_action(cx.listener(Self::on_sidebar_activate))
            .child(
                Sidebar::new("sidebar")
                    .collapsed(self.sidebar_collapsed)
                    .w(px(220.))
                    .child(menu)
                    .footer(card),
            )
            .into_any_element()
    }

    /// The sidebar footer's active-engine card (ENG-165).
    fn engine_card(&self, cursor: bool, cx: &App) -> gpui_kit::AnyElement {
        let status = self.active_status(cx);
        EngineCard {
            name: status
                .as_ref()
                .map(|s| s.config.name.clone().into())
                .unwrap_or_else(|| s::NO_ENGINE.into()),
            icon: kind_icon(status.as_ref().and_then(|s| s.config.endpoint.kind())),
            dot: status
                .as_ref()
                .map(|s| engine_dot_color(&s.state, cx))
                .unwrap_or(cx.theme().muted_foreground),
            state: status
                .as_ref()
                .map(|s| engine_state_label(&s.state))
                .unwrap_or(""),
            insecure: status
                .as_ref()
                .is_some_and(|s| s.config.endpoint.is_insecure_tcp()),
            cursor,
            collapsed: self.sidebar_collapsed,
        }
        .render(&self.sidebar_focus, cx)
    }

    fn render_status_bar(&mut self, cx: &mut Context<Self>) -> gpui_kit::AnyElement {
        let status = self.active_status(cx);
        let info = self
            .store
            .as_ref()
            .and_then(|s| s.read(cx).info().cloned())
            .or_else(|| status.as_ref().and_then(|s| s.info.clone()));
        let state = status.as_ref().map(|s| s.state.clone());
        let engine = info.as_ref().map(s::StatusBarEngine::of);
        let foreground = cx.theme().foreground;
        let hover_bg = cx.theme().secondary_hover;
        let name: SharedString = status
            .as_ref()
            .map(|s| s.config.name.clone().into())
            .unwrap_or_else(|| s::NO_ENGINE.into());
        let kind = status.as_ref().and_then(|s| s.config.endpoint.kind());
        // The expanded sidebar's engine card already shows the name and state (ENG-108).
        let show_name = self.sidebar_collapsed;
        let state = state.filter(|_| show_name);
        let divider = || Separator::vertical().h(px(12.));
        let content = h_flex()
            .debug_selector(|| "status-left".into())
            .min_w_0()
            .gap_2()
            .items_center()
            .when(show_name, |this| {
                this.child(
                    h_flex()
                        .debug_selector(|| "status-engine-name".into())
                        .gap_1p5()
                        .items_center()
                        .min_w_0()
                        .text_color(foreground)
                        .child(Icon::new(kind_icon(kind)).xsmall())
                        .child(
                            div()
                                .max_w(px(200.))
                                .truncate()
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .child(name),
                        ),
                )
            })
            .when_some(state.as_ref(), |this, st| {
                this.child(
                    h_flex()
                        .debug_selector(|| "status-state".into())
                        .child(engine_state_label(st)),
                )
            })
            .when_some(engine, |this, e| {
                this.when(state.is_some(), |this| this.child(divider()))
                    .child(
                        h_flex()
                            .debug_selector(|| "status-engine".into())
                            .gap_1p5()
                            .items_center()
                            .child(
                                div()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(foreground)
                                    .child(e.label),
                            )
                            .child(e.facts),
                    )
                    .when_some(e.transport, |this, t| {
                        this.child(divider()).child(
                            div()
                                .debug_selector(|| "status-transport".into())
                                .child(Tag::secondary().small().child(t)),
                        )
                    })
            });
        // ENG-166: the whole left section is one button that opens the switcher.
        let left = h_flex()
            .id("status-engine-button")
            .debug_selector(|| "status-engine-button".into())
            .role(gpui_kit::Role::Button)
            .aria_label(SharedString::from(s::SWITCH_ENGINE))
            .min_w_0()
            .px_1()
            .rounded(cx.theme().radius)
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .tooltip(|window, cx| {
                gpui_kit::component::tooltip::Tooltip::new(s::SWITCH_ENGINE)
                    .action(&EngineSwitcher, None)
                    .build(window, cx)
            })
            // A click leaves focus where it was, like the sidebar items.
            .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
            .on_click(dispatch::on_click(
                &self.status_focus,
                Box::new(EngineSwitcher),
            ))
            // An invisible line of text keeps the bar's height before there are any details.
            .child(div().w_0().overflow_hidden().invisible().child("x"))
            .child(content);
        let resources = info.as_ref().map(|i| {
            s::status_bar_resources(i.cpus, i.mem_total.map(dk_core::format::format_size))
        });
        let update = self.render_update_item(cx);
        let right = (resources.is_some() || update.is_some()).then(|| {
            h_flex()
                .gap_3()
                .items_center()
                .when_some(resources, |this, r| this.child(r))
                .when_some(update, |this, u| this.child(u))
        });
        div()
            .id("status-region")
            .debug_selector(|| "status-bar".into())
            .track_focus(&self.status_focus)
            .on_key_down(cx.listener(|this, e: &gpui_kit::KeyDownEvent, window, cx| {
                if matches!(e.keystroke.key.as_str(), "enter" | "space")
                    && !e.keystroke.modifiers.modified()
                    && this.status_focus.is_focused(window)
                {
                    cx.stop_propagation();
                    window.dispatch_action(Box::new(EngineSwitcher), cx);
                }
            }))
            .child(
                StatusBar::new()
                    .left(left)
                    .when_some(right, |this, r| this.right(r)),
            )
            .into_any_element()
    }

    /// What the first-run and no-engine pages list (ENG-158).
    fn landing(&self, cx: &App) -> (Vec<engine_views::StartRow>, Vec<dk_core::SetupOffer>) {
        let starts = self
            .engines
            .read(cx)
            .engines()
            .iter()
            .filter(|e| e.config.enabled && !e.config.hidden)
            .filter(|e| matches!(e.state, EngineState::Stopped))
            .filter_map(|e| {
                Some(engine_views::StartRow {
                    id: e.id().clone(),
                    name: e.config.name.clone(),
                    prompt: e.start_prompt.clone()?,
                })
            })
            .collect();
        (starts, self.setup.read(cx).offers().to_vec())
    }

    fn render_content(&mut self, cx: &mut Context<Self>) -> gpui_kit::AnyElement {
        if self.landing_shown(cx) {
            self.setup.update(cx, |s, cx| s.ensure(cx));
        }
        let (starts, offers) = self.landing(cx);
        let landing = engine_views::Landing {
            starts: &starts,
            offers: &offers,
        };
        let list = self.engines.read(cx);
        if !list.loaded() {
            return crate::ui::skeleton_rows(8, 5);
        }
        let route = self.history.current().clone();
        if let Route::Settings { .. } = route
            && let Some(v) = self.page.view()
        {
            return v.into_any_element();
        }
        if list.is_empty() {
            return engine_views::first_run(&landing, &self.start_focus, &self.content_focus, cx);
        }
        let Some(status) = list.active().cloned() else {
            if list.none_usable() {
                return engine_views::first_run(
                    &landing,
                    &self.start_focus,
                    &self.content_focus,
                    cx,
                );
            }
            return engine_views::no_active_engine(
                &landing,
                &self.start_focus,
                &self.content_focus,
                cx,
            );
        };
        match &status.state {
            EngineState::Connected | EngineState::Degraded => {
                let degraded = matches!(status.state, EngineState::Degraded);
                v_flex()
                    .size_full()
                    .when(degraded, |this| this.child(engine_views::degraded_banner()))
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .children(self.page.view().map(|v| v.into_any_element())),
                    )
                    .into_any_element()
            }
            EngineState::Connecting => match &self.starting {
                Some((id, prompt)) if id == status.id() => engine_views::start_page(
                    prompt,
                    true,
                    &self.content_focus,
                    &self.start_focus,
                    cx,
                ),
                _ => crate::ui::skeleton_rows(8, 5),
            },
            _ => {
                let restart = self
                    .last_start
                    .as_ref()
                    .filter(|(id, _)| id == status.id())
                    .map(|(_, p)| p);
                engine_views::disconnected_page(
                    &status,
                    restart,
                    &self.content_focus,
                    &self.start_focus,
                    cx,
                )
            }
        }
    }

    fn render_overlay(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        let cap = overlay_cap(window);
        let panel = move |child: gpui_kit::AnyElement, width: f32, cx: &App| {
            gpui_kit::deferred(
                div()
                    .id("overlay-backdrop")
                    .absolute()
                    .inset_0()
                    .flex()
                    .justify_center()
                    .pt(px(OVERLAY_TOP))
                    .bg(cx.theme().overlay)
                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                        window.dispatch_action(Box::new(crate::actions::palette::Dismiss), cx)
                    })
                    .child(
                        div()
                            .id("overlay-panel")
                            .debug_selector(|| "overlay-panel".into())
                            .key_context(ctx::PALETTE)
                            .occlude()
                            .self_start()
                            .w(px(width))
                            .max_h(cap)
                            .p_3()
                            .rounded(cx.theme().radius_lg)
                            .bg(cx.theme().popover)
                            .border_1()
                            .border_color(cx.theme().border)
                            .shadow_lg()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .child(div().debug_selector(|| "overlay-body".into()).child(child)),
                    ),
            )
            .with_priority(2)
            .into_any_element()
        };
        if let Some(sw) = &self.switcher {
            let chrome = px(PANEL_PADDING_H) * rem_scale(window) + px(2.);
            sw.update(cx, |v, _| v.set_height(cap - chrome));
            return Some(panel(sw.clone().into_any_element(), 560., cx));
        }
        if let Some(state) = &self.palette {
            let ctx = CommandContext {
                has_engine: self.store.is_some() && self.connected(cx),
                on_containers: matches!(self.page, ShellPage::Containers(_)),
                page: self.history.current().page(),
                on_detail: self.history.current().is_detail(),
                update_ready: UpdateStore::global(cx)
                    .is_some_and(|u| u.read(cx).restartable_version().is_some()),
                has_setup_offer: !self.setup.read(cx).offers().is_empty(),
            };
            let shell = cx.entity().downgrade();
            let list_cap = cap - px(PALETTE_CHROME_H) * rem_scale(window);
            let el = palette::element(state, ctx, self.store.as_ref(), list_cap, cx)
                // The item's action was dispatched; close (and restore focus unless the
                // action moved it, e.g. navigation).
                .on_confirm(move |_, window, cx| {
                    // Navigation entries ("Go to …") already ran; close if still open.
                    shell
                        .update(cx, |this, cx| {
                            if this.palette.is_some() {
                                this.close_overlays(window, cx);
                            }
                        })
                        .ok();
                })
                .into_any_element();
            return Some(panel(el, 560., cx));
        }
        if let Some(list) = &self.shortcuts {
            let chrome = px(SHORTCUTS_CHROME_H) * rem_scale(window);
            list.update(cx, |l, _| l.set_max_h(cap - chrome));
            let el = v_flex()
                .gap_2()
                .child(
                    div()
                        .text_lg()
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .child(s::SHORTCUTS_TITLE),
                )
                .child(list.clone())
                .into_any_element();
            return Some(panel(el, 560., cx));
        }
        None
    }
}

/// Distance of the overlay panels from the window top.
const OVERLAY_TOP: f32 = 64.;
/// Tallest the overlay panels get; the engine switcher is always this tall (ENG-101).
const OVERLAY_MAX_H: f32 = 560.;
/// What the palette's panel spends outside its list: padding, border, search field.
const PALETTE_CHROME_H: f32 = 64.;
/// What the shortcut panel spends outside its list: padding, border, title, filter, gaps.
const SHORTCUTS_CHROME_H: f32 = 136.;
/// The overlay panel's vertical padding (its 1 px borders are added unscaled).
const PANEL_PADDING_H: f32 = 24.;

/// The chrome heights above are measured at GPUI's default 16 px rem; the panel padding and
/// text are rem-based, so they grow with the UI zoom.
fn rem_scale(window: &Window) -> f32 {
    window.rem_size().as_f32() / 16.0
}

/// The panel height cap: [`OVERLAY_MAX_H`], less in a short window so nothing is clipped.
fn overlay_cap(window: &Window) -> gpui_kit::Pixels {
    (window.viewport_size().height - px(OVERLAY_TOP + 16.))
        .min(px(OVERLAY_MAX_H))
        .max(px(200.))
}

impl Focusable for AppShell {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.root_focus.clone()
    }
}

impl Render for AppShell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.focus_page_pending.replace(false)
            && self.overlay() == Overlay::None
            && !window.has_active_dialog(cx)
        {
            // Focus the new page's primary control (KBD-007). Handles are valid before their
            // element renders; the key dispatch path is resolved on the next frame.
            self.focus_page(window, cx);
        } else {
            self.ensure_focus_rendered(window, cx);
        }
        let title = self.render_title_bar(cx);
        let sidebar = self.render_sidebar(window, cx);
        let content = self.render_content(cx);
        let status = self.render_status_bar(cx);
        let overlay = self.render_overlay(window, cx);
        // Palette confirm closes the palette (the item action was already dispatched).
        if let Some(state) = self.palette.clone()
            && !state.focus_handle(cx).contains_focused(window, cx)
            && !self.root_focus.contains_focused(window, cx)
        {
            let _ = state;
        }
        v_flex()
            .id("app-shell")
            .key_context(ctx::WORKSPACE)
            .track_focus(&self.root_focus)
            .size_full()
            .bg(cx.theme().background)
            .on_action(cx.listener(Self::on_navigate))
            // M6: detail tab switches replace the route (no history entry).
            .on_action(
                cx.listener(|this, a: &crate::actions::res::ReplaceRoute, w, cx| {
                    this.replace_route(a.route.clone(), w, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &GoContainers, w, cx| this.go(Route::Containers, w, cx)),
            )
            .on_action(cx.listener(|this, _: &GoImages, w, cx| this.go(Route::Images, w, cx)))
            .on_action(cx.listener(|this, _: &GoVolumes, w, cx| this.go(Route::Volumes, w, cx)))
            .on_action(cx.listener(|this, _: &GoNetworks, w, cx| {
                if AppState::config(cx).general.show_networks_page {
                    this.go(Route::Networks, w, cx)
                }
            }))
            .on_action(cx.listener(|this, _: &OpenSettings, w, cx| {
                this.go(
                    Route::Settings {
                        section: SettingsSection::General,
                    },
                    w,
                    cx,
                )
            }))
            .on_action(cx.listener(Self::on_back))
            .on_action(cx.listener(Self::on_forward))
            .on_action(cx.listener(|this, _: &detail::ParentList, w, cx| {
                // KBD-042: from a container detail, the list's cursor lands on its row.
                let from = match this.history.current() {
                    Route::ContainerDetail { id, .. } => Some(id.clone()),
                    _ => None,
                };
                let parent = this.history.current().parent_list();
                this.go(parent, w, cx);
                if let (Some(id), Some(page)) = (from, this.containers_page().cloned()) {
                    page.update(cx, |p, cx| p.reveal_row(&id, w, cx));
                }
            }))
            .on_action(cx.listener(Self::on_toggle_sidebar))
            .on_action(cx.listener(Self::on_toggle_theme))
            .on_action(cx.listener(Self::on_zoom_in))
            .on_action(cx.listener(Self::on_zoom_out))
            .on_action(cx.listener(Self::on_zoom_reset))
            .on_action(cx.listener(Self::on_refresh))
            .on_action(cx.listener(Self::on_focus_search))
            .on_action(cx.listener(Self::on_next_region))
            .on_action(cx.listener(Self::on_prev_region))
            .on_action(cx.listener(Self::on_focus_notifications))
            .on_action(cx.listener(Self::on_quit))
            .on_action(cx.listener(Self::on_close_window))
            .on_action(cx.listener(Self::on_minimize))
            .on_action(cx.listener(Self::on_zoom_window))
            .on_action(cx.listener(Self::on_hide))
            .on_action(cx.listener(Self::on_hide_others))
            .on_action(cx.listener(Self::on_about))
            .on_action(cx.listener(Self::on_open_logs))
            .on_action(cx.listener(Self::on_check_for_updates))
            .on_action(cx.listener(Self::on_restart_to_update))
            .on_action(cx.listener(Self::on_view_release_notes))
            .on_action(cx.listener(Self::on_manage_engines))
            .on_action(cx.listener(Self::on_add_engine))
            .on_action(cx.listener(Self::on_copy_diagnostics))
            .on_action(cx.listener(Self::on_view_licenses))
            .on_action(cx.listener(Self::on_copy_text))
            .on_action(cx.listener(Self::on_open_url))
            .on_action(cx.listener(Self::on_switch_engine))
            .on_action(cx.listener(Self::on_retry))
            .on_action(cx.listener(Self::on_start_engine))
            .on_action(cx.listener(Self::on_start_listed))
            .on_action(cx.listener(Self::on_set_up_engine))
            .on_action(cx.listener(Self::on_rescan))
            .on_action(cx.listener(Self::on_set_active_default))
            .on_action(cx.listener(Self::on_engine_switcher))
            .on_action(cx.listener(Self::on_command_palette))
            .on_action(cx.listener(Self::on_shortcuts))
            .on_action(cx.listener(Self::on_palette_dismiss))
            .on_action(cx.listener(Self::on_run_command))
            .on_action(cx.listener(Self::on_focus_menu_bar))
            .on_action(cx.listener(Self::on_escape_root))
            .on_action(cx.listener(Self::on_list_escape))
            .on_action(cx.listener(|_, _: &list::GroupBy, _, _| {}))
            .on_action(cx.listener(|_, _: &list::SortMenu, _, _| {}))
            .on_action(cx.listener(|_, _: &list::FocusFilter, _, _| {}))
            // Mouse back/forward buttons (spec 30 §2).
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Back),
                cx.listener(|this, _, w, cx| this.on_back(&Back, w, cx)),
            )
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Forward),
                cx.listener(|this, _, w, cx| this.on_forward(&Forward, w, cx)),
            )
            .child(title)
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(sidebar)
                    .child(
                        div()
                            .id("content-region")
                            .track_focus(&self.content_focus)
                            // A click on a page's empty chrome (header background, padding)
                            // would focus this region, which sits above the page's action
                            // handlers: header controls (filters, group-by, selection actions)
                            // don't take focus, so their actions would dispatch past the page.
                            // Focus the page instead, also when focus is already stranded here.
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, window, cx| {
                                    let stranded = window.focused(cx).is_none_or(|f| {
                                        f == this.content_focus || f == this.root_focus
                                    });
                                    if window.default_prevented() && !stranded {
                                        return;
                                    }
                                    if let Some(h) = this.page.primary_focus(cx) {
                                        window.prevent_default();
                                        window.focus(&h, cx);
                                    }
                                }),
                            )
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .child(content),
                    )
                    .child(self.toasts.clone()),
            )
            .child(status)
            .children(overlay)
            .when_some(self.overflow_menu.as_ref(), |this, m| {
                this.child(m.render())
            })
    }
}

fn page_collection(page: Page) -> Collection {
    match page {
        Page::Containers => Collection::Containers,
        Page::Images => Collection::Images,
        Page::Volumes => Collection::Volumes,
        Page::Networks => Collection::Networks,
    }
}

/// Keeps the `Theme` import used on platforms where the compiler can't see it.
#[allow(dead_code)]
fn _theme(cx: &App) -> bool {
    Theme::global(cx).is_dark()
}

#[allow(dead_code)]
fn _badge() -> Badge {
    Badge::new()
}
