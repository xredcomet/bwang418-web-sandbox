#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod capture;
mod config;
mod detector;
mod hotkeys;
mod input;
mod state;
mod ui;

use crate::audio::{AudioEvent, spawn_audio_thread};
use crate::config::UserConfig;
use crate::detector::spawn_detector_thread;
use crate::hotkeys::spawn_hotkey_thread;
use crate::state::AppState;
use crate::ui::{DodgerApp, WINDOW_HEIGHT_COLLAPSED, WINDOW_WIDTH, WorkerHandles};
use eframe::egui;
use std::sync::Arc;
use std::sync::mpsc;

#[cfg(windows)]
fn init_dpi_awareness() {
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

#[cfg(not(windows))]
fn init_dpi_awareness() {}

fn main() -> eframe::Result {
    // Enforce PerMonitorV2 DPI awareness before any window creation so Win32 client coords
    // match DXGI physical desktop surfaces on 125% / 150% / 200% DPI monitors.
    init_dpi_awareness();

    let config = UserConfig::load();
    let state = Arc::new(AppState::from_config(&config));
    let (audio_tx, audio_rx) = mpsc::sync_channel::<AudioEvent>(16);

    // Spawn background threads (Threads 4, 2, and 3)
    let audio_thread = spawn_audio_thread(Arc::clone(&state), audio_rx);
    let hotkey_handle = spawn_hotkey_thread(Arc::clone(&state), audio_tx.clone());
    let detector_thread = spawn_detector_thread(Arc::clone(&state), audio_tx.clone());

    let workers = WorkerHandles {
        hotkey_handle: Some(hotkey_handle),
        detector_thread: Some(detector_thread),
        audio_thread: Some(audio_thread),
    };

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("FFX Lightning Dodger")
            .with_inner_size([WINDOW_WIDTH, WINDOW_HEIGHT_COLLAPSED])
            .with_min_inner_size([WINDOW_WIDTH, WINDOW_HEIGHT_COLLAPSED])
            .with_resizable(false)
            .with_maximize_button(false),
        ..Default::default()
    };

    eframe::run_native(
        "FFX Lightning Dodger",
        native_options,
        Box::new(move |cc| {
            Ok(Box::new(DodgerApp::new(
                cc, state, audio_tx, config, workers,
            )))
        }),
    )
}
