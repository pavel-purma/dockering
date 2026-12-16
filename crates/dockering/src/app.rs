//! GPUI bootstrap (spec 10 §7 steps 2–4): assets, `gpui_kit::init`, globals, theme, keymap,
//! menus, the main window with `AppShell`, single-instance focus requests, and shutdown.

use dk_hub::config::WindowBounds as SavedBounds;
use dk_hub::single_instance::InstanceGuard;
use dk_hub::{Config, HubHandle, UiState};
use futures::StreamExt;
use gpui_kit::component::TitleBar;
use gpui_kit::{
    App, AppContext, Bounds, Entity, Point, QuitMode, Size, Window, WindowBounds, WindowOptions, px,
};

use crate::keymap;
use crate::shell::AppShell;
use crate::shell::menus;
use crate::state::{self, AppState, Ticker};
use crate::strings as s;
use crate::theme;

/// Everything `main` prepared before GPUI starts.
pub struct Boot {
    pub hub: HubHandle,
    pub config: Config,
    pub ui_state: UiState,
    pub instance: Option<InstanceGuard>,
    pub demo: bool,
}

/// Linux `app_id` / Wayland (SHL-023) and the Windows AppUserModelID (REL-023).
pub const APP_ID: &str = "dev.dockering.Dockering";

/// App-level setup shared by `run` and view tests: globals, theme, keymap, ticker.
pub fn init(hub: HubHandle, config: Config, demo: bool, cx: &mut App) {
    let general = config.general.clone();
    state::install(hub, config, demo, cx);
    theme::apply(general.theme, general.ui_scale, None, cx);
    keymap::install(cx);
    Ticker::install(cx);
}

pub fn window_options(saved: Option<SavedBounds>, cx: &App) -> WindowOptions {
    let default = Bounds::centered(None, Size::new(px(1280.), px(800.)), cx);
    let bounds = saved
        .filter(|b| b.width >= 400. && b.height >= 300. && b.x.is_finite() && b.y.is_finite())
        .filter(|b| on_some_display(b, cx))
        .map(|b| {
            let r = Bounds::new(
                Point::new(px(b.x), px(b.y)),
                Size::new(px(b.width), px(b.height)),
            );
            if b.maximized {
                WindowBounds::Maximized(r)
            } else {
                WindowBounds::Windowed(r)
            }
        })
        .unwrap_or(WindowBounds::Windowed(default));
    let mut titlebar = TitleBar::title_bar_options();
    titlebar.title = Some(s::APP_NAME.into());
    WindowOptions {
        window_bounds: Some(bounds),
        titlebar: Some(titlebar),
        app_owns_titlebar_drag: true,
        app_id: Some(APP_ID.to_owned()),
        window_min_size: Some(Size::new(px(720.), px(480.))),
        ..TitleBar::window_options()
    }
}

pub fn save_window_bounds(window: &Window, cx: &App) {
    let wb = window.window_bounds();
    let (b, maximized) = match wb {
        WindowBounds::Windowed(b) => (b, false),
        WindowBounds::Maximized(b) | WindowBounds::Fullscreen(b) => (b, true),
    };
    let saved = SavedBounds {
        x: b.origin.x.as_f32(),
        y: b.origin.y.as_f32(),
        width: b.size.width.as_f32(),
        height: b.size.height.as_f32(),
        maximized,
    };
    AppState::update_ui_state(cx, move |s| s.window = Some(saved));
}

/// SHL-011: restored bounds must overlap a connected display by at least 100×50 px (a
/// window saved on an unplugged monitor opens centered instead). No displays known (tests,
/// headless): accept.
fn on_some_display(b: &SavedBounds, cx: &App) -> bool {
    let displays = cx.displays();
    if displays.is_empty() {
        return true;
    }
    displays.iter().any(|d| {
        let r = d.bounds();
        let (x0, y0) = (r.origin.x.as_f32(), r.origin.y.as_f32());
        let (x1, y1) = (x0 + r.size.width.as_f32(), y0 + r.size.height.as_f32());
        let w = (b.x + b.width).min(x1) - b.x.max(x0);
        let h = (b.y + b.height).min(y1) - b.y.max(y0);
        w >= 100. && h >= 50.
    })
}

/// Runs the GPUI application until quit.
pub fn run(boot: Boot) {
    let Boot {
        hub,
        config,
        ui_state,
        mut instance,
        demo,
    } = boot;
    let app = gpui_kit::application()
        .with_assets(crate::assets::AppAssets)
        .with_quit_mode(QuitMode::LastWindowClosed);
    let shutdown_hub = hub.clone();
    app.run(move |cx| {
        // Windows AppUserModelID: matches the installer's Start Menu shortcut so taskbar
        // pinning and grouping line up (REL-023).
        cx.set_app_identity(APP_ID, s::APP_NAME);
        gpui_kit::init(cx);
        init(hub.clone(), config, demo, cx);
        menus::set_app_menus(cx);

        let options = window_options(ui_state.window, cx);
        let opened = gpui_kit::open_window(options, cx, |window, cx| {
            window.set_window_title(s::APP_NAME);
            let shell = cx.new(|cx| AppShell::new(window, cx));
            // Persist bounds on resize/move (debounced by the hub).
            let shell_for_bounds = shell.clone();
            window.observe_window_bounds_for(&shell_for_bounds, cx);
            // SHL-011: the window is gone by the time `on_app_quit` runs when the last window
            // closes, so save the final bounds (maximized state included) on close.
            window.on_window_should_close(cx, |window, cx| {
                save_window_bounds(window, cx);
                true
            });
            shell
        });

        let main_window = std::rc::Rc::new(std::cell::Cell::new(None));
        let main_window_for_open = main_window.clone();
        let focus_requests = instance.as_mut().and_then(|g| g.take_focus_requests());
        cx.spawn(async move |cx| {
            let (window, shell) = match opened.await {
                Ok(v) => v,
                Err(err) => {
                    tracing::error!(%err, "failed to open the main window");
                    cx.update(|cx| cx.quit());
                    return;
                }
            };
            let _ = &shell;
            main_window_for_open.set(Some(window));

            // SHL-022: later launches ask us to focus.
            if let Some(mut rx) = focus_requests {
                while rx.next().await.is_some() {
                    cx.update(|cx| {
                        cx.activate(true);
                        let _ = window.update(cx, |_, window, _| window.activate_window());
                    });
                }
            }
        })
        .detach();

        // Keep the guard alive for the app's lifetime.
        let guard = instance.take();
        let hub_for_quit = shutdown_hub.clone();
        cx.on_app_quit(move |cx| {
            let _ = &guard;
            if let Some(window) = main_window.get() {
                let _ = window.update(cx, |_, window, cx| save_window_bounds(window, cx));
            }
            hub_for_quit.shutdown();
            async {}
        })
        .detach();
    });
}

/// Small helper trait so the bootstrap can observe bounds without leaking subscriptions.
trait ObserveBounds {
    fn observe_window_bounds_for(&mut self, shell: &Entity<AppShell>, cx: &mut App);
}

impl ObserveBounds for Window {
    fn observe_window_bounds_for(&mut self, shell: &Entity<AppShell>, cx: &mut App) {
        shell.update(cx, |_, cx| {
            cx.observe_window_bounds(self, |_, window, cx| save_window_bounds(window, cx))
                .detach();
        });
    }
}
