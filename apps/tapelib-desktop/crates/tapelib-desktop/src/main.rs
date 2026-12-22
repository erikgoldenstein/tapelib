//! `tapelib-desktop`: native GPUI 0.3 desktop workbench for tapelib.

mod app;
mod scrub;
mod selectable_text;
mod text_input;
mod theme;
mod views;

use std::sync::{Arc, RwLock};

use gpui::{App, AppContext as _, Bounds, QuitMode, WindowBounds, WindowOptions, px, size};
use tapelib_workbench::DesktopConfig;

use crate::app::TapelibApp;

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,tapelib_desktop=info,tapelib_workbench=info".into()),
        )
        .init();

    let cfg = Arc::new(RwLock::new(DesktopConfig::load()));
    let (bridge_handle, bridge_error) = match tapelib_workbench::bridge::start(cfg.clone()) {
        Ok(h) => (Some(h), None),
        Err(e) => {
            tracing::warn!("NLE bridge could not start: {e}");
            (None, Some(e.to_string()))
        }
    };

    // Keep the bridge handle alive in a cell so the window closure can take ownership once.
    let bridge_cell = std::cell::RefCell::new(bridge_handle);
    let err_cell = std::cell::RefCell::new(bridge_error);

    gpui_platform::application()
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(move |cx: &mut App| {
            let bounds = Bounds::centered(None, size(px(1360.0), px(860.0)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            };
            let cfg_clone = cfg.clone();
            let bridge = bridge_cell.borrow_mut().take();
            let b_err = err_cell.borrow_mut().take();

            if let Err(e) = cx.open_window(options, move |_window, cx| {
                cx.new(|cx| TapelibApp::new(cfg_clone, bridge, b_err, cx))
            }) {
                tracing::error!("Failed to open GPUI window: {e}");
                cx.quit();
            }
        });
}
